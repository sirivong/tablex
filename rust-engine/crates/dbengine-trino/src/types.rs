//! Trino column types and their Arrow representation.
//!
//! The reply names every column's type (`decimal(10,2)`, `timestamp(3) with time zone`),
//! so there is nothing to guess and nothing to describe afterwards. Cells arrive as JSON
//! and are decoded straight into Arrow builders (see [`Decoder`]): no value tree, no
//! allocation per cell.
//!
//! | Trino                              | Arrow                    | note                                   |
//! |------------------------------------|--------------------------|----------------------------------------|
//! | `boolean`                          | Boolean                  |                                        |
//! | `tinyint` .. `bigint`              | Int8 .. Int64            |                                        |
//! | `real`, `double`                   | Float32, Float64         | `NaN`, `Infinity` are numbers          |
//! | `decimal(p, s)`                    | Decimal128(p, s)         | exact: digits, never through `f64`     |
//! | `varchar`, `char`, `json`          | Utf8                     | `char(n)` keeps its padding            |
//! | `varbinary`                        | Binary                   | base64 on the wire                     |
//! | `date`                             | Date32                   |                                        |
//! | `timestamp(p)`, p <= 6 / p <= 9    | Timestamp(us) / (ns)     | no zone: shown as written              |
//! | `timestamp(p) with time zone`      | Timestamp(us / ns)       | the UTC wall time, label `(utc)`       |
//! | `time(p)`                          | Utf8                     | the server's text, editable            |
//! | `uuid`, `ipaddress`                | Utf8                     | editable                               |
//! | everything else                    | Utf8                     | label `<type> (read-only)`             |
//!
//! "Everything else" is `array`, `map`, `row` (their JSON text), `interval ...`,
//! `time with time zone`, `timestamp(p)` beyond nanoseconds, `HyperLogLog`, `Geometry` ...:
//! what is shown cannot be written back from text, so the label says so and the app keeps
//! the column read-only.
//!
//! A zone-aware timestamp is converted to its UTC instant and delivered as a plain Arrow
//! timestamp that holds the UTC wall time: Arrow can only format a time-zone-aware timestamp
//! with a tz database this build does not carry, so the zone is not part of the Arrow type, the
//! label says `(utc)`, and what is written follows the same convention (see `literal`). The
//! source zone is a fixed offset (`+01:00`) or `UTC` for almost every value, because the driver
//! asks the server for a `UTC` session. A value in a named region (`Europe/Vienna`) cannot be
//! converted without a time-zone database this build does not carry: its column then becomes the
//! server's text (`<type> (read-only)`, zone included) for that statement instead (see
//! [`Decoder::push`]); a wrong instant is never shown. So does a `timestamp(7..9)` value outside the
//! years 1677 to 2262, which Arrow's nanoseconds cannot hold.

use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Date32Builder, Decimal128Builder, Float32Builder,
    Float64Builder, Int16Builder, Int32Builder, Int64Builder, Int8Builder, StringBuilder,
    TimestampMicrosecondBuilder, TimestampNanosecondBuilder,
};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use base64::Engine as _;
use serde::de::{self, DeserializeSeed, IgnoredAny, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::fmt;
use std::sync::Arc;

/// A Trino type as the reply prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ty {
    Boolean,
    TinyInt,
    SmallInt,
    Integer,
    BigInt,
    Real,
    Double,
    Decimal { precision: u8, scale: u8 },
    /// `None`: unbounded.
    Varchar(Option<u32>),
    Char(u32),
    Varbinary,
    Json,
    Date,
    Time { precision: u8 },
    TimeTz { precision: u8 },
    Timestamp { precision: u8 },
    TimestampTz { precision: u8 },
    Uuid,
    IpAddress,
    /// Anything the driver shows as the server's text, in lower case.
    Other(String),
}

impl Ty {
    pub(crate) fn parse(raw: &str) -> Ty {
        let lower = raw.trim().to_ascii_lowercase();
        let (body, zoned) = match lower.strip_suffix(" with time zone") {
            Some(body) => (body.trim_end(), true),
            None => (lower.as_str(), false),
        };
        let (base, args) = match body.find('(') {
            Some(open) if body.ends_with(')') => {
                (body[..open].trim_end(), Some(&body[open + 1..body.len() - 1]))
            }
            _ => (body, None),
        };
        let numbers: Option<Vec<u32>> = args.and_then(|args| {
            args.split(',')
                .map(|number| number.trim().parse().ok())
                .collect()
        });
        let precision = |default: u8| match (&numbers, args) {
            (Some(numbers), _) if numbers.len() == 1 => u8::try_from(numbers[0]).ok(),
            (_, None) => Some(default),
            _ => None,
        };
        let parsed = match (base, zoned) {
            ("boolean", false) => Some(Ty::Boolean),
            ("tinyint", false) => Some(Ty::TinyInt),
            ("smallint", false) => Some(Ty::SmallInt),
            ("integer" | "int", false) => Some(Ty::Integer),
            ("bigint", false) => Some(Ty::BigInt),
            ("real", false) => Some(Ty::Real),
            ("double", false) => Some(Ty::Double),
            ("decimal", false) => match (&numbers, args) {
                (Some(numbers), _) if numbers.len() == 2 && (1..=38).contains(&numbers[0]) && numbers[1] <= numbers[0] => {
                    Some(Ty::Decimal {
                        precision: numbers[0] as u8,
                        scale: numbers[1] as u8,
                    })
                }
                (Some(numbers), _) if numbers.len() == 1 && (1..=38).contains(&numbers[0]) => Some(Ty::Decimal {
                    precision: numbers[0] as u8,
                    scale: 0,
                }),
                (_, None) => Some(Ty::Decimal {
                    precision: 38,
                    scale: 0,
                }),
                _ => None,
            },
            ("varchar", false) => match (&numbers, args) {
                (Some(numbers), _) if numbers.len() == 1 => Some(Ty::Varchar(Some(numbers[0]))),
                (_, None) => Some(Ty::Varchar(None)),
                _ => None,
            },
            ("char", false) => match (&numbers, args) {
                (Some(numbers), _) if numbers.len() == 1 => Some(Ty::Char(numbers[0])),
                (_, None) => Some(Ty::Char(1)),
                _ => None,
            },
            ("varbinary", false) => Some(Ty::Varbinary),
            ("json", false) => Some(Ty::Json),
            ("date", false) => Some(Ty::Date),
            ("time", false) => precision(3).map(|precision| Ty::Time { precision }),
            ("time", true) => precision(3).map(|precision| Ty::TimeTz { precision }),
            ("timestamp", false) => precision(3).map(|precision| Ty::Timestamp { precision }),
            ("timestamp", true) => precision(3).map(|precision| Ty::TimestampTz { precision }),
            ("uuid", false) => Some(Ty::Uuid),
            ("ipaddress", false) => Some(Ty::IpAddress),
            _ => None,
        };
        parsed.unwrap_or(Ty::Other(lower))
    }

    /// The type as SQL writes it (a `CAST` target): rebuilt from what was parsed, never the
    /// server's text, so nothing the reply carries reaches a statement.
    pub(crate) fn sql(&self) -> String {
        match self {
            Ty::Boolean => "boolean".into(),
            Ty::TinyInt => "tinyint".into(),
            Ty::SmallInt => "smallint".into(),
            Ty::Integer => "integer".into(),
            Ty::BigInt => "bigint".into(),
            Ty::Real => "real".into(),
            Ty::Double => "double".into(),
            Ty::Decimal { precision, scale } => format!("decimal({precision},{scale})"),
            Ty::Varchar(Some(length)) => format!("varchar({length})"),
            Ty::Varchar(None) => "varchar".into(),
            Ty::Char(length) => format!("char({length})"),
            Ty::Varbinary => "varbinary".into(),
            Ty::Json => "json".into(),
            Ty::Date => "date".into(),
            Ty::Time { precision } => format!("time({precision})"),
            Ty::TimeTz { precision } => format!("time({precision}) with time zone"),
            Ty::Timestamp { precision } => format!("timestamp({precision})"),
            Ty::TimestampTz { precision } => format!("timestamp({precision}) with time zone"),
            Ty::Uuid => "uuid".into(),
            Ty::IpAddress => "ipaddress".into(),
            Ty::Other(text) => text.clone(),
        }
    }

    /// How the column is delivered.
    fn shape(&self) -> Shape {
        match self {
            Ty::Boolean => Shape::Bool,
            Ty::TinyInt => Shape::I8,
            Ty::SmallInt => Shape::I16,
            Ty::Integer => Shape::I32,
            Ty::BigInt => Shape::I64,
            Ty::Real => Shape::F32,
            Ty::Double => Shape::F64,
            Ty::Decimal { precision, scale } => Shape::Decimal {
                precision: *precision,
                scale: *scale,
            },
            Ty::Varbinary => Shape::Binary,
            Ty::Date => Shape::Date,
            Ty::Timestamp { precision } if *precision <= 9 => Shape::Timestamp {
                precision: *precision,
                zoned: false,
            },
            Ty::TimestampTz { precision } if *precision <= 9 => Shape::Timestamp {
                precision: *precision,
                zoned: true,
            },
            Ty::Varchar(_) | Ty::Char(_) | Ty::Json | Ty::Time { .. } | Ty::Uuid | Ty::IpAddress => {
                Shape::Text
            }
            Ty::TimeTz { .. } | Ty::Timestamp { .. } | Ty::TimestampTz { .. } | Ty::Other(_) => {
                Shape::ServerText
            }
        }
    }

    /// The column label: the Trino type, plus what the app must know.
    pub(crate) fn label(&self) -> String {
        match self.shape() {
            Shape::ServerText => format!("{} (read-only)", self.sql()),
            Shape::Timestamp { zoned: true, .. } => format!("{} (utc)", self.sql()),
            _ => self.sql(),
        }
    }

    /// A timestamp column a value of which may turn out not to be an instant this build can
    /// compute: a zone-aware one (a named region) or one in nanoseconds (outside 1677..2262).
    fn may_become_text(&self) -> bool {
        matches!(
            self.shape(),
            Shape::Timestamp { zoned: true, .. } | Shape::Timestamp { precision: 7.., .. }
        )
    }

    /// Whether a value of this type can be written back from the text the grid shows.
    pub(crate) fn is_editable(&self) -> bool {
        self.shape() != Shape::ServerText
    }

    pub(crate) fn arrow(&self) -> DataType {
        match self.shape() {
            Shape::Bool => DataType::Boolean,
            Shape::I8 => DataType::Int8,
            Shape::I16 => DataType::Int16,
            Shape::I32 => DataType::Int32,
            Shape::I64 => DataType::Int64,
            Shape::F32 => DataType::Float32,
            Shape::F64 => DataType::Float64,
            Shape::Decimal { precision, scale } => {
                DataType::Decimal128(precision, i8::try_from(scale).unwrap_or(0))
            }
            Shape::Binary => DataType::Binary,
            Shape::Date => DataType::Date32,
            Shape::Timestamp { precision, .. } => DataType::Timestamp(
                if precision <= 6 {
                    TimeUnit::Microsecond
                } else {
                    TimeUnit::Nanosecond
                },
                None,
            ),
            Shape::Text | Shape::ServerText => DataType::Utf8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Bool,
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
    Decimal { precision: u8, scale: u8 },
    Binary,
    Date,
    Timestamp { precision: u8, zoned: bool },
    Text,
    /// Arrives as JSON of any shape and is kept as text.
    ServerText,
}

/// A result column as the reply names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnInfo {
    pub name: String,
    pub ty: Ty,
}

// ---------------------------------------------------------------------------------------
// Calendar and number text.
// ---------------------------------------------------------------------------------------

/// Days since 1970-01-01 of a proleptic Gregorian date (month `1..=12`).
pub(crate) fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted_month = i64::from((month + 9) % 12);
    let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

fn digits(text: &str) -> Option<u32> {
    (!text.is_empty() && text.len() <= 9 && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// `[+-]YYYY[Y..]-MM-DD` as days since the epoch; `None` when it is not a calendar date.
pub(crate) fn parse_date(text: &str) -> Option<i64> {
    let (negative, unsigned) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let mut parts = unsigned.splitn(3, '-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    if year.len() < 4 || month.len() != 2 || day.len() != 2 {
        return None;
    }
    let year = i64::from(digits(year)?) * if negative { -1 } else { 1 };
    let (month, day) = (digits(month)?, digits(day)?);
    ((1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month))
        .then(|| days_from_civil(year, month, day))
}

/// `HH:MM:SS[.fraction]` as `(seconds of the day, nanoseconds)`; the fraction has at most 9
/// digits (more would not fit a nanosecond).
pub(crate) fn parse_time(text: &str) -> Option<(u32, u32)> {
    let (clock, fraction) = match text.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (text, None),
    };
    let mut parts = clock.splitn(3, ':');
    let (hour, minute, second) = (parts.next()?, parts.next()?, parts.next()?);
    if hour.len() != 2 || minute.len() != 2 || second.len() != 2 {
        return None;
    }
    let (hour, minute, second) = (digits(hour)?, digits(minute)?, digits(second)?);
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let nanos = match fraction {
        None => 0,
        Some(fraction) if fraction.len() <= 9 => {
            digits(fraction)? * 10_u32.pow(9 - fraction.len() as u32)
        }
        Some(_) => return None,
    };
    Some((hour * 3600 + minute * 60 + second, nanos))
}

/// Seconds east of UTC of a zone the driver can resolve offline: `UTC`, `Z`, `GMT`, `UT` or
/// `+HH:MM` / `-HH:MM`.
pub(crate) fn zone_offset(zone: &str) -> Option<i64> {
    if ["UTC", "Z", "GMT", "UT"]
        .iter()
        .any(|name| zone.eq_ignore_ascii_case(name))
    {
        return Some(0);
    }
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours, minutes) = zone[1..].split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let (hours, minutes) = (digits(hours)?, digits(minutes)?);
    (hours <= 18 && minutes <= 59).then(|| sign * i64::from(hours * 3600 + minutes * 60))
}

/// Why a timestamp text was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TimestampError {
    /// A named zone (`Europe/Vienna`) that needs a time-zone database.
    Region { text: String, zone: String },
    Invalid(String),
}

impl fmt::Display for TimestampError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Region { text, zone } => write!(
                f,
                "the value `{text}` is in the zone `{zone}`, which needs a time-zone database to become a UTC instant; \
                 write the column `AT TIME ZONE 'UTC'`"
            ),
            Self::Invalid(reason) => f.write_str(reason),
        }
    }
}

/// A timestamp text (`2020-01-01 12:34:56.789`, with a zone after it when the type has one) as
/// whole seconds since the epoch in UTC and the nanoseconds after them.
pub(crate) fn parse_timestamp(text: &str, zoned: bool) -> Result<(i64, u32), TimestampError> {
    let invalid = |reason: String| TimestampError::Invalid(reason);
    let mut parts = text.splitn(3, ' ');
    let (date, time, zone) = (parts.next(), parts.next(), parts.next());
    let (Some(date), Some(time)) = (date, time) else {
        return Err(invalid(format!("`{text}` is not a timestamp")));
    };
    let days = parse_date(date).ok_or_else(|| invalid(format!("`{text}` is not a timestamp")))?;
    let (seconds, nanos) =
        parse_time(time).ok_or_else(|| invalid(format!("`{text}` is not a timestamp")))?;
    let offset = match (zoned, zone) {
        (false, None) => 0,
        (true, Some(zone)) => zone_offset(zone.trim()).ok_or_else(|| TimestampError::Region {
            text: text.to_owned(),
            zone: zone.trim().to_owned(),
        })?,
        _ => return Err(invalid(format!("`{text}` is not a timestamp of this type"))),
    };
    let total = days
        .checked_mul(86_400)
        .and_then(|days| days.checked_add(i64::from(seconds) - offset))
        .ok_or_else(|| invalid(format!("`{text}` is out of range")))?;
    Ok((total, nanos))
}

/// A decimal text (`-123.45`) as its unscaled value at `scale`. Extra fraction zeros are fine,
/// any other extra digit is an error (nothing is rounded).
pub(crate) fn parse_decimal(text: &str, scale: u8) -> Option<i128> {
    let (negative, unsigned) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (whole, fraction) = match unsigned.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (unsigned, ""),
    };
    if (whole.is_empty() && fraction.is_empty())
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let kept = fraction.len().min(usize::from(scale));
    if fraction[kept..].bytes().any(|b| b != b'0') {
        return None;
    }
    let mut value: i128 = 0;
    for byte in whole.bytes().chain(fraction[..kept].bytes()) {
        value = value.checked_mul(10)?.checked_add(i128::from(byte - b'0'))?;
    }
    for _ in kept..usize::from(scale) {
        value = value.checked_mul(10)?;
    }
    Some(if negative { -value } else { value })
}

// ---------------------------------------------------------------------------------------
// Decoding the `data` of a page into Arrow builders.
// ---------------------------------------------------------------------------------------

enum Col {
    Bool(BooleanBuilder),
    I8(Int8Builder),
    I16(Int16Builder),
    I32(Int32Builder),
    I64(Int64Builder),
    F32(Float32Builder),
    F64(Float64Builder),
    Decimal(Decimal128Builder, u8),
    Binary(BinaryBuilder, Vec<u8>),
    Date(Date32Builder),
    TimestampMicros(TimestampMicrosecondBuilder, bool),
    TimestampNanos(TimestampNanosecondBuilder, bool),
    Text(StringBuilder),
    /// Any JSON: kept as its text; a JSON string is kept without its quotes.
    Server(StringBuilder),
}

impl Col {
    fn new(ty: &Ty) -> Col {
        match ty.shape() {
            Shape::Bool => Col::Bool(BooleanBuilder::new()),
            Shape::I8 => Col::I8(Int8Builder::new()),
            Shape::I16 => Col::I16(Int16Builder::new()),
            Shape::I32 => Col::I32(Int32Builder::new()),
            Shape::I64 => Col::I64(Int64Builder::new()),
            Shape::F32 => Col::F32(Float32Builder::new()),
            Shape::F64 => Col::F64(Float64Builder::new()),
            Shape::Decimal { precision, scale } => Col::Decimal(
                Decimal128Builder::new()
                    .with_precision_and_scale(precision, i8::try_from(scale).unwrap_or(0))
                    .expect("precision 1..=38 and scale <= precision"),
                scale,
            ),
            Shape::Binary => Col::Binary(BinaryBuilder::new(), Vec::new()),
            Shape::Date => Col::Date(Date32Builder::new()),
            Shape::Timestamp { precision, zoned } if precision <= 6 => {
                Col::TimestampMicros(TimestampMicrosecondBuilder::new(), zoned)
            }
            Shape::Timestamp { zoned, .. } => {
                Col::TimestampNanos(TimestampNanosecondBuilder::new(), zoned)
            }
            Shape::Text => Col::Text(StringBuilder::new()),
            Shape::ServerText => Col::Server(StringBuilder::new()),
        }
    }

    fn append_null(&mut self) {
        match self {
            Col::Bool(b) => b.append_null(),
            Col::I8(b) => b.append_null(),
            Col::I16(b) => b.append_null(),
            Col::I32(b) => b.append_null(),
            Col::I64(b) => b.append_null(),
            Col::F32(b) => b.append_null(),
            Col::F64(b) => b.append_null(),
            Col::Decimal(b, _) => b.append_null(),
            Col::Binary(b, _) => b.append_null(),
            Col::Date(b) => b.append_null(),
            Col::TimestampMicros(b, _) => b.append_null(),
            Col::TimestampNanos(b, _) => b.append_null(),
            Col::Text(b) | Col::Server(b) => b.append_null(),
        }
    }

    fn finish(&mut self) -> ArrayRef {
        match self {
            Col::Bool(b) => Arc::new(b.finish()),
            Col::I8(b) => Arc::new(b.finish()),
            Col::I16(b) => Arc::new(b.finish()),
            Col::I32(b) => Arc::new(b.finish()),
            Col::I64(b) => Arc::new(b.finish()),
            Col::F32(b) => Arc::new(b.finish()),
            Col::F64(b) => Arc::new(b.finish()),
            Col::Decimal(b, _) => Arc::new(b.finish()),
            Col::Binary(b, _) => Arc::new(b.finish()),
            Col::Date(b) => Arc::new(b.finish()),
            Col::TimestampMicros(b, _) => Arc::new(b.finish()),
            Col::TimestampNanos(b, _) => Arc::new(b.finish()),
            Col::Text(b) | Col::Server(b) => Arc::new(b.finish()),
        }
    }
}

/// Decodes the cells of one column; `name` is for the messages.
struct Cell<'a> {
    col: &'a mut Col,
    name: &'a str,
    /// Where the column's index is left when a zone cannot be resolved (see [`Decoder::push`]).
    index: usize,
    region: &'a std::cell::Cell<Option<usize>>,
}

fn bad<E: de::Error>(name: &str, what: impl fmt::Display) -> E {
    E::custom(format!("column `{name}`: {what}"))
}

impl<'de> DeserializeSeed<'de> for Cell<'_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        if let Col::Server(builder) = self.col {
            // The cell's own JSON text. `<&RawValue>` borrows it from the page.
            let raw = <&RawValue>::deserialize(deserializer)?.get();
            match raw {
                "null" => builder.append_null(),
                text if text.starts_with('"') => {
                    match serde_json::from_str::<std::borrow::Cow<'_, str>>(text) {
                        Ok(unquoted) => builder.append_value(&unquoted),
                        Err(error) => return Err(de::Error::custom(error)),
                    }
                }
                text => builder.append_value(text),
            }
            return Ok(());
        }
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Cell<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a cell value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.col.append_null();
        Ok(())
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        self.visit_unit()
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<(), E> {
        let Cell { col, name, .. } = self;
        match col {
            Col::Bool(b) => b.append_value(value),
            _ => return Err(bad(name, format_args!("unexpected boolean {value}"))),
        }
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<(), E> {
        let Cell { col, name, .. } = self;
        let out_of_range = || bad::<E>(name, format_args!("{value} does not fit the column"));
        match col {
            Col::I8(b) => b.append_value(i8::try_from(value).map_err(|_| out_of_range())?),
            Col::I16(b) => b.append_value(i16::try_from(value).map_err(|_| out_of_range())?),
            Col::I32(b) => b.append_value(i32::try_from(value).map_err(|_| out_of_range())?),
            Col::I64(b) => b.append_value(value),
            Col::F32(b) => b.append_value(value as f32),
            Col::F64(b) => b.append_value(value as f64),
            _ => return Err(bad(name, format_args!("unexpected number {value}"))),
        }
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<(), E> {
        if let Ok(value) = i64::try_from(value) {
            return self.visit_i64(value);
        }
        let Cell { col, name, .. } = self;
        match col {
            Col::F32(b) => b.append_value(value as f32),
            Col::F64(b) => b.append_value(value as f64),
            _ => return Err(bad(name, format_args!("{value} does not fit the column"))),
        }
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<(), E> {
        let Cell { col, name, .. } = self;
        match col {
            Col::F32(b) => b.append_value(value as f32),
            Col::F64(b) => b.append_value(value),
            _ => return Err(bad(name, format_args!("unexpected number {value}"))),
        }
        Ok(())
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<(), E> {
        let Cell { col, name, index, region } = self;
        match col {
            Col::Text(b) => b.append_value(value),
            Col::F32(b) => {
                b.append_value(special_float(value).ok_or_else(|| bad::<E>(name, "not a number"))? as f32)
            }
            Col::F64(b) => b.append_value(special_float(value).ok_or_else(|| bad::<E>(name, "not a number"))?),
            Col::Decimal(b, scale) => {
                let unscaled = parse_decimal(value, *scale).ok_or_else(|| {
                    bad::<E>(name, format_args!("`{value}` is not a decimal of scale {scale}"))
                })?;
                b.append_value(unscaled);
            }
            Col::Binary(b, buffer) => {
                buffer.clear();
                base64::engine::general_purpose::STANDARD
                    .decode_vec(value, buffer)
                    .map_err(|error| bad::<E>(name, format_args!("invalid base64: {error}")))?;
                b.append_value(&*buffer);
            }
            Col::Date(b) => {
                let days = parse_date(value)
                    .ok_or_else(|| bad::<E>(name, format_args!("`{value}` is not a date")))?;
                b.append_value(
                    i32::try_from(days)
                        .map_err(|_| bad::<E>(name, format_args!("`{value}` is out of range")))?,
                );
            }
            Col::TimestampMicros(b, zoned) => {
                let (seconds, nanos) = parse_timestamp(value, *zoned).map_err(|reason| {
                    if matches!(reason, TimestampError::Region { .. }) {
                        region.set(Some(index));
                    }
                    bad::<E>(name, reason)
                })?;
                let micros = seconds
                    .checked_mul(1_000_000)
                    .and_then(|micros| micros.checked_add(i64::from(nanos / 1000)))
                    .ok_or_else(|| bad::<E>(name, format_args!("`{value}` is out of range")))?;
                b.append_value(micros);
            }
            Col::TimestampNanos(b, zoned) => {
                let (seconds, nanos) = parse_timestamp(value, *zoned).map_err(|reason| {
                    if matches!(reason, TimestampError::Region { .. }) {
                        region.set(Some(index));
                    }
                    bad::<E>(name, reason)
                })?;
                let total = seconds
                    .checked_mul(1_000_000_000)
                    .and_then(|total| total.checked_add(i64::from(nanos)))
                    .ok_or_else(|| {
                        // The column becomes the server's text (see `Decoder::push`).
                        region.set(Some(index));
                        bad::<E>(
                            name,
                            format_args!(
                                "`{value}` is outside the range of nanosecond timestamps (years 1677 to 2262); \
                                 cast the column to timestamp(6)"
                            ),
                        )
                    })?;
                b.append_value(total);
            }
            _ => return Err(bad(name, format_args!("unexpected text `{value}`"))),
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, _: A) -> Result<(), A::Error> {
        Err(bad(self.name, "unexpected array"))
    }

    fn visit_map<A: de::MapAccess<'de>>(self, _: A) -> Result<(), A::Error> {
        Err(bad(self.name, "unexpected object"))
    }
}

/// `NaN`, `Infinity`, `-Infinity` (how the reply writes what JSON cannot), or a number in text.
fn special_float(text: &str) -> Option<f64> {
    match text {
        "NaN" => Some(f64::NAN),
        "Infinity" | "+Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        other => other.parse().ok(),
    }
}

/// How many rows to drop from the start of the result and how many to keep after them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    pub skip: usize,
    pub keep: usize,
}

/// The most raw JSON a statement with a zone-aware timestamp column keeps for a replay.
const RETAIN_LIMIT: usize = 64 * 1024 * 1024;

/// Decodes the pages of one statement into one batch.
pub(crate) struct Decoder {
    columns: Vec<ColumnInfo>,
    cols: Vec<Col>,
    window: Window,
    /// Rows seen so far, skipped ones included.
    seen: usize,
    kept: usize,
    /// The raw `data` of the pages so far, kept only while a zone-aware timestamp column could
    /// still turn out to be in a named region (see [`Decoder::push`]).
    retained: Option<Vec<String>>,
    retained_bytes: usize,
    /// Set by a cell that is in a named region: the column's index.
    region: std::cell::Cell<Option<usize>>,
}

impl Decoder {
    pub(crate) fn new(columns: Vec<ColumnInfo>, window: Window) -> Decoder {
        let cols = columns.iter().map(|column| Col::new(&column.ty)).collect();
        let zoned = columns.iter().any(|column| column.ty.may_become_text());
        Decoder {
            columns,
            cols,
            window,
            seen: 0,
            kept: 0,
            retained: zoned.then(Vec::new),
            retained_bytes: 0,
            region: std::cell::Cell::new(None),
        }
    }

    pub(crate) fn columns(&self) -> &[ColumnInfo] {
        &self.columns
    }

    /// Rows kept so far.
    pub(crate) fn kept(&self) -> usize {
        self.kept
    }

    /// Whether the window is full: nothing after this point is needed.
    pub(crate) fn full(&self) -> bool {
        self.kept >= self.window.keep
    }

    fn decode(&mut self, data: &str) -> Result<(), String> {
        let mut deserializer = serde_json::Deserializer::from_str(data);
        Rows { decoder: self }
            .deserialize(&mut deserializer)
            .and_then(|()| deserializer.end())
            .map_err(|error| format!("cannot read the rows of the reply: {error}"))
    }

    /// Reads one page's `data` (a JSON array of rows).
    ///
    /// A `timestamp with time zone` value in a named region (`Europe/Vienna`), or a
    /// `timestamp(7..9)` value outside the years 1677 to 2262 (Arrow's nanoseconds), has no
    /// instant this build can compute. Its column then becomes the server's text, and the pages read so far
    /// (kept raw while such a column exists, up to [`RETAIN_LIMIT`]) are read again that way, so
    /// the statement succeeds and nothing shown is wrong. Past the limit the statement fails with
    /// the reason instead.
    pub(crate) fn push(&mut self, data: &str) -> Result<(), String> {
        if let Some(pages) = &mut self.retained {
            if self.retained_bytes + data.len() <= RETAIN_LIMIT {
                self.retained_bytes += data.len();
                pages.push(data.to_owned());
            } else {
                self.retained = None;
            }
        }
        let Err(error) = self.decode(data) else {
            return Ok(());
        };
        let (Some(_), Some(_)) = (self.region.get(), &self.retained) else {
            return Err(error);
        };
        // Read everything again, each named-region column as text; another column may follow.
        let pages = self.retained.take().unwrap_or_default();
        loop {
            let Some(index) = self.region.take() else {
                self.retained = Some(pages);
                return Ok(());
            };
            let column = &mut self.columns[index];
            column.ty = Ty::Other(column.ty.sql());
            self.cols = self.columns.iter().map(|column| Col::new(&column.ty)).collect();
            (self.seen, self.kept) = (0, 0);
            for page in &pages {
                if let Err(error) = self.decode(page) {
                    if self.region.get().is_none() {
                        return Err(error);
                    }
                    break;
                }
            }
        }
    }

    pub(crate) fn finish(mut self) -> Result<RecordBatch, String> {
        let fields: Vec<Field> = self
            .columns
            .iter()
            .map(|column| Field::new(&column.name, column.ty.arrow(), true))
            .collect();
        let arrays: Vec<ArrayRef> = self.cols.iter_mut().map(Col::finish).collect();
        let options = arrow_array::RecordBatchOptions::new().with_row_count(Some(self.kept));
        RecordBatch::try_new_with_options(Arc::new(Schema::new(fields)), arrays, &options)
            .map_err(|error| error.to_string())
    }
}

struct Rows<'a> {
    decoder: &'a mut Decoder,
}

impl<'de> DeserializeSeed<'de> for Rows<'_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Rows<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of rows")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut rows: A) -> Result<(), A::Error> {
        let decoder = self.decoder;
        loop {
            let wanted = decoder.seen >= decoder.window.skip && decoder.kept < decoder.window.keep;
            if wanted {
                let Decoder {
                    columns,
                    cols,
                    region,
                    ..
                } = &mut *decoder;
                if rows.next_element_seed(Row { columns, cols, region })?.is_none() {
                    return Ok(());
                }
                decoder.kept += 1;
            } else if rows.next_element::<IgnoredAny>()?.is_none() {
                return Ok(());
            }
            decoder.seen += 1;
        }
    }
}

struct Row<'a> {
    columns: &'a [ColumnInfo],
    cols: &'a mut [Col],
    region: &'a std::cell::Cell<Option<usize>>,
}

impl<'de> DeserializeSeed<'de> for Row<'_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Row<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a row")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut cells: A) -> Result<(), A::Error> {
        let width = self.cols.len();
        for (index, (info, col)) in self.columns.iter().zip(self.cols.iter_mut()).enumerate() {
            let cell = Cell {
                col,
                name: &info.name,
                index,
                region: self.region,
            };
            if cells.next_element_seed(cell)?.is_none() {
                return Err(de::Error::invalid_length(index, &"as many cells as columns"));
            }
        }
        if cells.next_element::<IgnoredAny>()?.is_some() {
            return Err(de::Error::invalid_length(width + 1, &"as many cells as columns"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::cast::AsArray;
    use arrow_array::types::{
        Decimal128Type, Float64Type, Int32Type, TimestampMicrosecondType, TimestampNanosecondType,
    };
    use arrow_array::Array;

    fn column(name: &str, ty: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            ty: Ty::parse(ty),
        }
    }

    fn decode(columns: &[(&str, &str)], pages: &[&str], window: Window) -> Result<RecordBatch, String> {
        let columns = columns.iter().map(|(name, ty)| column(name, ty)).collect();
        let mut decoder = Decoder::new(columns, window);
        for page in pages {
            decoder.push(page)?;
        }
        decoder.finish()
    }

    const ALL: Window = Window { skip: 0, keep: usize::MAX };

    #[test]
    fn type_names_are_parsed_and_written_back_canonically() {
        for (text, ty, sql) in [
            ("boolean", Ty::Boolean, "boolean"),
            ("INTEGER", Ty::Integer, "integer"),
            ("decimal(10,2)", Ty::Decimal { precision: 10, scale: 2 }, "decimal(10,2)"),
            ("decimal(10, 2)", Ty::Decimal { precision: 10, scale: 2 }, "decimal(10,2)"),
            ("varchar", Ty::Varchar(None), "varchar"),
            ("varchar(25)", Ty::Varchar(Some(25)), "varchar(25)"),
            ("char(3)", Ty::Char(3), "char(3)"),
            ("timestamp(3)", Ty::Timestamp { precision: 3 }, "timestamp(3)"),
            ("timestamp", Ty::Timestamp { precision: 3 }, "timestamp(3)"),
            (
                "timestamp(6) with time zone",
                Ty::TimestampTz { precision: 6 },
                "timestamp(6) with time zone",
            ),
            ("time(0)", Ty::Time { precision: 0 }, "time(0)"),
            ("time(3) with time zone", Ty::TimeTz { precision: 3 }, "time(3) with time zone"),
            ("uuid", Ty::Uuid, "uuid"),
            ("ipaddress", Ty::IpAddress, "ipaddress"),
            ("varbinary", Ty::Varbinary, "varbinary"),
        ] {
            let parsed = Ty::parse(text);
            assert_eq!(parsed, ty, "{text}");
            assert_eq!(parsed.sql(), sql, "{text}");
        }
        for text in [
            "array(integer)",
            "map(varchar, array(timestamp(3) with time zone))",
            "row(a integer, b varchar)",
            "interval day to second",
            "HyperLogLog",
            "unknown",
            "decimal(40,2)",
            "decimal(0,0)",
            "decimal(0)",
            "varchar(x)",
        ] {
            assert!(matches!(Ty::parse(text), Ty::Other(_)), "{text}");
        }
    }

    #[test]
    fn labels_say_what_the_app_must_know() {
        assert_eq!(Ty::parse("bigint").label(), "bigint");
        assert_eq!(Ty::parse("timestamp(3)").label(), "timestamp(3)");
        assert_eq!(Ty::parse("timestamp(3) with time zone").label(), "timestamp(3) with time zone (utc)");
        assert_eq!(Ty::parse("array(integer)").label(), "array(integer) (read-only)");
        assert_eq!(Ty::parse("time(3) with time zone").label(), "time(3) with time zone (read-only)");
        assert_eq!(Ty::parse("timestamp(12)").label(), "timestamp(12) (read-only)");
        assert_eq!(Ty::parse("time(3)").label(), "time(3)");
        assert!(Ty::parse("uuid").is_editable() && Ty::parse("json").is_editable());
        assert!(!Ty::parse("row(a integer)").is_editable() && !Ty::parse("interval year to month").is_editable());
    }

    #[test]
    fn arrow_types_follow_the_table() {
        let arrow = |text: &str| Ty::parse(text).arrow();
        assert_eq!(arrow("tinyint"), DataType::Int8);
        assert_eq!(arrow("decimal(20,4)"), DataType::Decimal128(20, 4));
        assert_eq!(arrow("varbinary"), DataType::Binary);
        assert_eq!(arrow("timestamp(6)"), DataType::Timestamp(TimeUnit::Microsecond, None));
        assert_eq!(arrow("timestamp(9)"), DataType::Timestamp(TimeUnit::Nanosecond, None));
        // The zone is not part of the Arrow type: the value is the UTC wall time.
        assert_eq!(arrow("timestamp(3) with time zone"), DataType::Timestamp(TimeUnit::Microsecond, None));
        assert_eq!(arrow("timestamp(12)"), DataType::Utf8);
        assert_eq!(arrow("time(6)"), DataType::Utf8);
        assert_eq!(arrow("map(varchar, integer)"), DataType::Utf8);
    }

    #[test]
    fn dates_and_times_are_read_exactly() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("2020-02-29"), Some(18_321));
        assert_eq!(parse_date("0001-01-01"), Some(-719_162));
        assert_eq!(parse_date("-0001-01-01"), Some(-719_893));
        assert_eq!(parse_date("+10000-01-01"), Some(2_932_897));
        assert_eq!(parse_date("2021-02-29"), None);
        assert_eq!(parse_date("2021-13-01"), None);
        assert_eq!(parse_date("2021-1-01"), None);
        assert_eq!(parse_time("12:34:56"), Some((45_296, 0)));
        assert_eq!(parse_time("12:34:56.789"), Some((45_296, 789_000_000)));
        assert_eq!(parse_time("00:00:00.000000001"), Some((0, 1)));
        assert_eq!(parse_time("24:00:00"), None);
        assert_eq!(parse_time("12:34:56.1234567890"), None);
        assert_eq!(parse_timestamp("1970-01-01 00:00:01.5", false), Ok((1, 500_000_000)));
        assert_eq!(parse_timestamp("1970-01-01 01:00:00 +01:00", true), Ok((0, 0)));
        assert_eq!(parse_timestamp("1970-01-01 00:00:00 UTC", true), Ok((0, 0)));
        assert_eq!(parse_timestamp("1969-12-31 23:59:59.999 -00:00", true), Ok((-1, 999_000_000)));
        let region = parse_timestamp("2020-01-01 00:00:00 Europe/Vienna", true).unwrap_err();
        assert!(matches!(region, TimestampError::Region { .. }));
        let region = region.to_string();
        assert!(region.contains("Europe/Vienna") && region.contains("AT TIME ZONE 'UTC'"), "{region}");
        assert!(parse_timestamp("2020-01-01 00:00:00 UTC", false).is_err());
        assert!(parse_timestamp("2020-01-01 00:00:00", true).is_err());
        assert_eq!(zone_offset("+05:30"), Some(19_800));
        assert_eq!(zone_offset("-08:00"), Some(-28_800));
        assert_eq!(zone_offset("Europe/Vienna"), None);
    }

    #[test]
    fn decimals_are_exact_digits() {
        assert_eq!(parse_decimal("123.45", 2), Some(12_345));
        assert_eq!(parse_decimal("-0.5", 2), Some(-50));
        assert_eq!(parse_decimal("7", 3), Some(7_000));
        assert_eq!(parse_decimal("1.500", 2), Some(150));
        assert_eq!(parse_decimal("1.501", 2), None);
        assert_eq!(parse_decimal("12345678901234567890123456789012345678", 0), Some(12_345_678_901_234_567_890_123_456_789_012_345_678));
        assert_eq!(parse_decimal("", 2), None);
        assert_eq!(parse_decimal("1e5", 2), None);
        assert_eq!(parse_decimal(".5", 1), Some(5));
    }

    #[test]
    fn a_page_decodes_into_typed_columns() {
        let batch = decode(
            &[
                ("flag", "boolean"),
                ("n", "integer"),
                ("big", "bigint"),
                ("d", "double"),
                ("price", "decimal(10,2)"),
                ("name", "varchar"),
                ("blob", "varbinary"),
                ("day", "date"),
                ("at", "timestamp(3)"),
                ("tz", "timestamp(3) with time zone"),
                ("items", "array(integer)"),
                ("shape", "row(a integer, b varchar)"),
                ("span", "interval day to second"),
            ],
            &[
                r#"[[true,7,9007199254740993,1.5,"12.34","héllo","AAEC","2020-02-29","2020-01-01 12:34:56.789","2020-01-01 12:34:56.789 +01:00",[1,2,3],[1,"x"],"1 02:03:04.000"],
                    [null,null,null,"NaN",null,null,null,null,null,null,null,null,null]]"#,
            ],
            ALL,
        )
        .unwrap();
        assert_eq!(batch.num_rows(), 2);
        assert!(batch.column(0).as_boolean().value(0) && batch.column(0).is_null(1));
        assert_eq!(batch.column(1).as_primitive::<Int32Type>().value(0), 7);
        // Past 2^53: exact.
        assert_eq!(batch.column(2).as_primitive::<arrow_array::types::Int64Type>().value(0), 9_007_199_254_740_993);
        assert_eq!(batch.column(3).as_primitive::<Float64Type>().value(0), 1.5);
        assert!(batch.column(3).as_primitive::<Float64Type>().value(1).is_nan());
        assert_eq!(batch.column(4).as_primitive::<Decimal128Type>().value(0), 1234);
        assert_eq!(batch.column(5).as_string::<i32>().value(0), "héllo");
        assert_eq!(batch.column(6).as_binary::<i32>().value(0), [0, 1, 2]);
        assert_eq!(batch.column(7).as_primitive::<arrow_array::types::Date32Type>().value(0), 18_321);
        assert_eq!(
            batch.column(8).as_primitive::<TimestampMicrosecondType>().value(0),
            1_577_882_096_789_000
        );
        // The same wall time one hour east of UTC is an hour earlier as an instant.
        assert_eq!(
            batch.column(9).as_primitive::<TimestampMicrosecondType>().value(0),
            1_577_878_496_789_000
        );
        assert_eq!(batch.schema().field(9).data_type(), &DataType::Timestamp(TimeUnit::Microsecond, None));
        // Composite values keep their JSON text; a JSON string loses its quotes.
        assert_eq!(batch.column(10).as_string::<i32>().value(0), "[1,2,3]");
        assert_eq!(batch.column(11).as_string::<i32>().value(0), r#"[1,"x"]"#);
        assert_eq!(batch.column(12).as_string::<i32>().value(0), "1 02:03:04.000");
        assert!(batch.column(12).is_null(1));
    }

    #[test]
    fn precision_above_microseconds_is_nanoseconds_and_never_wraps() {
        let batch = decode(
            &[("at", "timestamp(9)")],
            &[r#"[["2020-01-01 00:00:00.123456789"]]"#],
            ALL,
        )
        .unwrap();
        assert_eq!(
            batch.column(0).as_primitive::<TimestampNanosecondType>().value(0),
            1_577_836_800_123_456_789
        );
        // A value outside 1677..2262 does not fail the query: its column is the server's text.
        let batch = decode(
            &[("n", "integer"), ("at", "timestamp(9)"), ("tz", "timestamp(7) with time zone")],
            &[
                r#"[[1,"2020-01-01 00:00:00.123456789","2020-01-01 00:00:00.1234567 UTC"]]"#,
                r#"[[2,"0001-01-01 00:00:00.000000001","2020-01-01 00:00:00.1234567 +01:00"],[3,null,null]]"#,
            ],
            ALL,
        )
        .unwrap();
        assert_eq!(batch.num_rows(), 3);
        let text = batch.column(1).as_string::<i32>();
        assert_eq!(text.value(0), "2020-01-01 00:00:00.123456789");
        assert_eq!(text.value(1), "0001-01-01 00:00:00.000000001");
        assert!(text.is_null(2));
        // The other nanosecond column is still an instant.
        assert_eq!(
            batch.column(2).as_primitive::<TimestampNanosecondType>().value(1),
            1_577_833_200_123_456_700
        );
        let columns = [column("at", "timestamp(9)")];
        let mut decoder = Decoder::new(columns.to_vec(), ALL);
        decoder.push(r#"[["0001-01-01 00:00:00.000000001"]]"#).unwrap();
        assert_eq!(Decoder::columns(&decoder)[0].ty.label(), "timestamp(9) (read-only)");
        // Picoseconds do not fit Arrow: the server's text, labelled read-only.
        let batch = decode(&[("at", "timestamp(12)")], &[r#"[["2020-01-01 00:00:00.123456789012"]]"#], ALL).unwrap();
        assert_eq!(batch.column(0).as_string::<i32>().value(0), "2020-01-01 00:00:00.123456789012");
    }

    #[test]
    fn the_window_skips_and_keeps_rows_across_pages() {
        let columns = [("n", "integer")];
        let window = Window { skip: 3, keep: 4 };
        let mut decoder = Decoder::new(columns.iter().map(|(n, t)| column(n, t)).collect(), window);
        decoder.push("[[0],[1]]").unwrap();
        assert_eq!(decoder.kept(), 0);
        decoder.push("[[2],[3],[4]]").unwrap();
        assert_eq!(decoder.kept(), 2);
        assert!(!decoder.full());
        decoder.push("[[5],[6],[7],[8]]").unwrap();
        assert!(decoder.full());
        decoder.push("[[9]]").unwrap();
        let batch = decoder.finish().unwrap();
        let values: Vec<i32> = batch.column(0).as_primitive::<Int32Type>().values().to_vec();
        assert_eq!(values, [3, 4, 5, 6]);
    }

    #[test]
    fn an_empty_result_keeps_its_columns() {
        let batch = decode(&[("a", "integer"), ("b", "varchar")], &["[]"], ALL).unwrap();
        assert_eq!((batch.num_rows(), batch.num_columns()), (0, 2));
        // A statement with no columns at all still yields a batch.
        let batch = decode(&[], &["[]"], ALL).unwrap();
        assert_eq!((batch.num_rows(), batch.num_columns()), (0, 0));
    }

    #[test]
    fn a_named_region_turns_its_column_into_the_servers_text_instead_of_failing() {
        let columns = [("n", "integer"), ("at", "timestamp(3) with time zone"), ("also", "timestamp(3) with time zone")];
        // The region comes on the second page: the first page is read again with the column as text.
        let batch = decode(
            &columns,
            &[
                r#"[[1,"2020-01-01 12:00:00.000 +01:00","2020-01-01 12:00:00.000 UTC"]]"#,
                r#"[[2,"2020-01-01 12:00:00.000 Europe/Vienna","2020-01-01 13:00:00.000 +01:00"],[3,null,null]]"#,
            ],
            ALL,
        )
        .unwrap();
        assert_eq!(batch.num_rows(), 3);
        // The column with a region is text, as the server wrote it, in every row.
        let text = batch.column(1).as_string::<i32>();
        assert_eq!(text.value(0), "2020-01-01 12:00:00.000 +01:00");
        assert_eq!(text.value(1), "2020-01-01 12:00:00.000 Europe/Vienna");
        assert!(text.is_null(2));
        // The other zone-aware column is still an instant.
        let instants = batch.column(2).as_primitive::<TimestampMicrosecondType>();
        assert_eq!(instants.value(0), 1_577_880_000_000_000);
        assert_eq!(instants.value(1), 1_577_880_000_000_000);
        assert_eq!(batch.column(0).as_primitive::<Int32Type>().values().to_vec(), [1, 2, 3]);
        // Two columns in regions: both become text.
        let batch = decode(
            &columns,
            &[r#"[[1,"2020-01-01 12:00:00.000 Europe/Vienna","2020-01-01 12:00:00.000 Asia/Tokyo"]]"#],
            ALL,
        )
        .unwrap();
        assert_eq!(batch.column(2).as_string::<i32>().value(0), "2020-01-01 12:00:00.000 Asia/Tokyo");
        // The window still applies to the replay.
        let mut decoder = Decoder::new(
            columns.iter().map(|(n, t)| column(n, t)).collect(),
            Window { skip: 1, keep: 1 },
        );
        decoder.push(r#"[[1,"2020-01-01 12:00:00.000 UTC","2020-01-01 12:00:00.000 UTC"],[2,"2020-01-01 12:00:00.000 Europe/Vienna","2020-01-01 12:00:00.000 UTC"],[3,null,null]]"#).unwrap();
        let batch = decoder.finish().unwrap();
        assert_eq!(batch.num_rows(), 1);
        assert_eq!(batch.column(0).as_primitive::<Int32Type>().value(0), 2);
        // Skipped rows are never converted: a region in a row nobody sees is no problem.
        let mut decoder = Decoder::new(columns.iter().map(|(n, t)| column(n, t)).collect(), Window { skip: 1, keep: 5 });
        decoder.push(r#"[[1,"2020-01-01 12:00:00.000 Europe/Vienna","2020-01-01 12:00:00.000 UTC"],[2,"2020-01-01 12:00:00.000 UTC","2020-01-01 12:00:00.000 UTC"]]"#).unwrap();
        assert!(decoder.finish().unwrap().column(1).as_primitive_opt::<TimestampMicrosecondType>().is_some());
    }

    #[test]
    fn a_cell_that_does_not_fit_fails_with_the_column_named() {
        for (ty, cell) in [
            ("tinyint", "300"),
            ("integer", "\"x\""),
            ("boolean", "1"),
            ("decimal(5,2)", "\"1.234\""),
            ("date", "\"2020-02-30\""),
            ("varbinary", "\"!!\""),
            ("integer", "[1]"),
            ("varchar", "{}"),
        ] {
            let error = decode(&[("c", ty)], &[&format!("[[{cell}]]")], ALL).unwrap_err();
            assert!(error.contains("`c`"), "{ty} {cell}: {error}");
        }
        // Too few or too many cells in a row.
        assert!(decode(&[("a", "integer"), ("b", "integer")], &["[[1]]"], ALL).is_err());
        assert!(decode(&[("a", "integer")], &["[[1,2]]"], ALL).is_err());
        assert!(decode(&[("a", "integer")], &["{}"], ALL).is_err());
    }

    #[test]
    fn floats_accept_the_special_values_the_reply_spells_out() {
        let batch = decode(
            &[("r", "real"), ("d", "double")],
            &[r#"[["NaN","Infinity"],[1.25,"-Infinity"],[3,4]]"#],
            ALL,
        )
        .unwrap();
        let reals = batch.column(0).as_primitive::<arrow_array::types::Float32Type>();
        assert!(reals.value(0).is_nan() && reals.value(1) == 1.25 && reals.value(2) == 3.0);
        let doubles = batch.column(1).as_primitive::<Float64Type>();
        assert_eq!((doubles.value(0), doubles.value(1), doubles.value(2)), (f64::INFINITY, f64::NEG_INFINITY, 4.0));
    }
}
