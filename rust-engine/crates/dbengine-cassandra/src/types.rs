//! CQL column types and their Arrow representation.
//!
//! The reply names every column's type, so there is nothing to guess and nothing to describe
//! afterwards. A `frozen<>` wrapper changes nothing a reader sees.
//!
//! | CQL                                 | Arrow                | note                                       |
//! |-------------------------------------|----------------------|--------------------------------------------|
//! | `boolean`                           | Boolean              |                                            |
//! | `tinyint`, `smallint`, `int`, `bigint` | Int8 .. Int64     |                                            |
//! | `counter`                           | Int64                | label `counter (read-only)`                |
//! | `float`, `double`                   | Float32, Float64     | `NaN`, `Infinity` are numbers              |
//! | `decimal`, `varint`                 | Utf8                 | exact digits, any size: never through `f64`, editable |
//! | `text`, `varchar`, `ascii`          | Utf8                 |                                            |
//! | `uuid`, `timeuuid`, `inet`          | Utf8                 | editable                                   |
//! | `blob`                              | Binary               |                                            |
//! | `date`                              | Date32               | the same range: 2^31 days either side of 1970 |
//! | `time`                              | Time64(ns)           |                                            |
//! | `timestamp`                         | Timestamp(ms)        | the UTC wall time, label `timestamp (utc)` |
//! | `duration`                          | Utf8                 | label `duration (read-only)`               |
//! | `list`, `set`, `map`, `tuple`, UDTs, `vector` | Utf8       | JSON text, label `<type> (read-only)`      |
//!
//! `decimal` carries its own scale per value, which no Arrow decimal column can: it is the exact
//! text (`12.50`, `1E+3`). A collection is JSON-like text: a `map`'s keys are JSON strings (a
//! non-text key is written as its own JSON text inside one), a `blob` inside is `"0x..."`, a
//! `timestamp` `"2024-02-29T23:59:59.123Z"`, a `NaN` the string `"NaN"`. What the grid shows
//! cannot be written back from text for the read-only types, so the label says so and the app
//! keeps the column read-only (see `literal`).

use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Date32Builder, Float32Builder, Float64Builder, Int16Builder, Int32Builder,
    Int64Builder, Int8Builder, StringBuilder, Time64NanosecondBuilder, TimestampMillisecondBuilder,
};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use engine_driver_kit::api::PageColumn;
use scylla::cluster::metadata::{CollectionType, ColumnType, NativeType};
use scylla::value::{CqlValue, Row};
use std::fmt::Write;
use std::sync::Arc;

/// A CQL type as `system_schema` or a result's metadata names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ty {
    Ascii,
    Text,
    Boolean,
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    Counter,
    Float,
    Double,
    Decimal,
    Varint,
    Blob,
    Uuid,
    Timeuuid,
    Inet,
    Date,
    Time,
    Timestamp,
    Duration,
    /// A collection, tuple, user-defined type or vector, with the type as CQL writes it.
    Other(String),
}

impl Ty {
    /// The type of a `system_schema.columns.type` value.
    pub(crate) fn parse(cql: &str) -> Ty {
        let lower = cql.trim().to_ascii_lowercase();
        match lower.as_str() {
            "ascii" => Ty::Ascii,
            "text" | "varchar" => Ty::Text,
            "boolean" => Ty::Boolean,
            "tinyint" => Ty::TinyInt,
            "smallint" => Ty::SmallInt,
            "int" => Ty::Int,
            "bigint" => Ty::BigInt,
            "counter" => Ty::Counter,
            "float" => Ty::Float,
            "double" => Ty::Double,
            "decimal" => Ty::Decimal,
            "varint" => Ty::Varint,
            "blob" => Ty::Blob,
            "uuid" => Ty::Uuid,
            "timeuuid" => Ty::Timeuuid,
            "inet" => Ty::Inet,
            "date" => Ty::Date,
            "time" => Ty::Time,
            "timestamp" => Ty::Timestamp,
            "duration" => Ty::Duration,
            _ => Ty::Other(cql.trim().to_owned()),
        }
    }

    /// The type of a result column.
    pub(crate) fn of(column: &ColumnType<'_>) -> Ty {
        match column {
            ColumnType::Native(native) => match native {
                NativeType::Ascii => Ty::Ascii,
                NativeType::Text => Ty::Text,
                NativeType::Boolean => Ty::Boolean,
                NativeType::TinyInt => Ty::TinyInt,
                NativeType::SmallInt => Ty::SmallInt,
                NativeType::Int => Ty::Int,
                NativeType::BigInt => Ty::BigInt,
                NativeType::Counter => Ty::Counter,
                NativeType::Float => Ty::Float,
                NativeType::Double => Ty::Double,
                NativeType::Decimal => Ty::Decimal,
                NativeType::Varint => Ty::Varint,
                NativeType::Blob => Ty::Blob,
                NativeType::Uuid => Ty::Uuid,
                NativeType::Timeuuid => Ty::Timeuuid,
                NativeType::Inet => Ty::Inet,
                NativeType::Date => Ty::Date,
                NativeType::Time => Ty::Time,
                NativeType::Timestamp => Ty::Timestamp,
                NativeType::Duration => Ty::Duration,
                _ => Ty::Other("unknown".into()),
            },
            other => Ty::Other(column_type_name(other)),
        }
    }

    /// The type as CQL writes it.
    pub(crate) fn name(&self) -> &str {
        match self {
            Ty::Ascii => "ascii",
            Ty::Text => "text",
            Ty::Boolean => "boolean",
            Ty::TinyInt => "tinyint",
            Ty::SmallInt => "smallint",
            Ty::Int => "int",
            Ty::BigInt => "bigint",
            Ty::Counter => "counter",
            Ty::Float => "float",
            Ty::Double => "double",
            Ty::Decimal => "decimal",
            Ty::Varint => "varint",
            Ty::Blob => "blob",
            Ty::Uuid => "uuid",
            Ty::Timeuuid => "timeuuid",
            Ty::Inet => "inet",
            Ty::Date => "date",
            Ty::Time => "time",
            Ty::Timestamp => "timestamp",
            Ty::Duration => "duration",
            Ty::Other(text) => text,
        }
    }

    /// The column label: the CQL type, plus what the app must know.
    pub(crate) fn label(&self) -> String {
        match self {
            Ty::Timestamp => "timestamp (utc)".into(),
            _ if !self.is_editable() => format!("{} (read-only)", self.name()),
            _ => self.name().to_owned(),
        }
    }

    /// Whether a value of this type can be written back from the text the grid shows.
    pub(crate) fn is_editable(&self) -> bool {
        !matches!(self, Ty::Counter | Ty::Duration | Ty::Other(_))
    }

    pub(crate) fn arrow(&self) -> DataType {
        match self {
            Ty::Boolean => DataType::Boolean,
            Ty::TinyInt => DataType::Int8,
            Ty::SmallInt => DataType::Int16,
            Ty::Int => DataType::Int32,
            Ty::BigInt | Ty::Counter => DataType::Int64,
            Ty::Float => DataType::Float32,
            Ty::Double => DataType::Float64,
            Ty::Blob => DataType::Binary,
            Ty::Date => DataType::Date32,
            Ty::Time => DataType::Time64(TimeUnit::Nanosecond),
            Ty::Timestamp => DataType::Timestamp(TimeUnit::Millisecond, None),
            _ => DataType::Utf8,
        }
    }
}

/// `list<int>`, `frozen<map<text, address>>`, `tuple<int, text>`, `vector<float, 3>`.
fn column_type_name(column: &ColumnType<'_>) -> String {
    let wrap = |frozen: &bool, inner: String| if *frozen { format!("frozen<{inner}>") } else { inner };
    match column {
        ColumnType::Native(_) => Ty::of(column).name().to_owned(),
        ColumnType::Collection { frozen, typ } => wrap(
            frozen,
            match typ {
                CollectionType::List(item) => format!("list<{}>", column_type_name(item)),
                CollectionType::Set(item) => format!("set<{}>", column_type_name(item)),
                CollectionType::Map(key, value) => {
                    format!("map<{}, {}>", column_type_name(key), column_type_name(value))
                }
                _ => "collection".into(),
            },
        ),
        ColumnType::Vector { typ, dimensions } => format!("vector<{}, {dimensions}>", column_type_name(typ)),
        ColumnType::UserDefinedType { frozen, definition } => wrap(frozen, definition.name.to_string()),
        ColumnType::Tuple(items) => format!(
            "tuple<{}>",
            items.iter().map(column_type_name).collect::<Vec<_>>().join(", ")
        ),
        _ => "unknown".into(),
    }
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

/// The `(year, month, day)` of a day count since 1970-01-01.
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

pub(crate) fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// `YYYY-MM-DD` (a year past four digits or below zero keeps its sign and digits).
pub(crate) fn date_text(days: i64) -> String {
    let (year, month, day) = civil_from_days(days);
    if (0..=9999).contains(&year) {
        format!("{year:04}-{month:02}-{day:02}")
    } else {
        format!("{year}-{month:02}-{day:02}")
    }
}

/// `HH:MM:SS` and the fraction's digits, without the zeros that end it.
pub(crate) fn time_text(nanos: i64) -> String {
    let nanos = nanos.rem_euclid(86_400_000_000_000);
    let (seconds, fraction) = (nanos / 1_000_000_000, nanos % 1_000_000_000);
    let mut text = format!("{:02}:{:02}:{:02}", seconds / 3600, seconds % 3600 / 60, seconds % 60);
    if fraction != 0 {
        let digits = format!("{fraction:09}");
        text.push('.');
        text.push_str(digits.trim_end_matches('0'));
    }
    text
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` for a millisecond count since the epoch.
pub(crate) fn timestamp_text(millis: i64) -> String {
    let days = millis.div_euclid(86_400_000);
    let of_day = millis.rem_euclid(86_400_000);
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        date_text(days),
        of_day / 3_600_000,
        of_day % 3_600_000 / 60_000,
        of_day % 60_000 / 1000,
        of_day % 1000
    )
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2 + 2);
    out.push_str("0x");
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn uuid_text(bytes: &[u8; 16]) -> String {
    let mut out = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A two's complement big-endian integer as decimal digits (an exact `varint`, any size).
pub(crate) fn varint_text(bytes: &[u8]) -> String {
    let Some(first) = bytes.first() else {
        return "0".into();
    };
    let negative = first & 0x80 != 0;
    // The magnitude, big-endian bytes.
    let mut magnitude: Vec<u8> = bytes.to_vec();
    if negative {
        for byte in &mut magnitude {
            *byte = !*byte;
        }
        for byte in magnitude.iter_mut().rev() {
            let (next, carry) = byte.overflowing_add(1);
            *byte = next;
            if !carry {
                break;
            }
        }
    }
    // Base 10^9 limbs, least significant last: divide the bytes by 10^9 until none are left.
    let mut limbs: Vec<u32> = Vec::new();
    let mut digits = magnitude;
    while digits.iter().any(|byte| *byte != 0) {
        let mut rest = 0_u64;
        for byte in &mut digits {
            let value = (rest << 8) | u64::from(*byte);
            *byte = (value / 1_000_000_000) as u8;
            rest = value % 1_000_000_000;
        }
        limbs.push(rest as u32);
    }
    let Some((top, lower)) = limbs.split_last() else {
        return "0".into();
    };
    let mut text = String::new();
    if negative {
        text.push('-');
    }
    let _ = write!(text, "{top}");
    for limb in lower.iter().rev() {
        let _ = write!(text, "{limb:09}");
    }
    text
}

/// A `decimal`: the unscaled integer's bytes and the scale, as exact text (`12.50`, `1E+3`).
pub(crate) fn decimal_text(unscaled: &[u8], scale: i32) -> String {
    let integer = varint_text(unscaled);
    let (sign, digits) = match integer.strip_prefix('-') {
        Some(digits) => ("-", digits),
        None => ("", integer.as_str()),
    };
    match scale {
        0 => integer,
        scale if scale < 0 => {
            if digits == "0" {
                "0".to_owned()
            } else {
                format!("{sign}{digits}E+{}", -i64::from(scale))
            }
        }
        scale => {
            let scale = scale as usize;
            let padded = format!("{digits:0>width$}", width = scale + 1);
            let (whole, fraction) = padded.split_at(padded.len() - scale);
            format!("{sign}{whole}.{fraction}")
        }
    }
}

/// A `duration` as CQL writes one (`1y2mo3d4h5m6s7ms8us9ns`, `-` once in front when negative).
pub(crate) fn duration_text(months: i32, days: i32, nanoseconds: i64) -> String {
    let negative = months < 0 || days < 0 || nanoseconds < 0;
    let (months, days, nanos) = (
        i64::from(months).abs(),
        i64::from(days).abs(),
        i128::from(nanoseconds).abs(),
    );
    let mut text = String::new();
    if negative {
        text.push('-');
    }
    let mut unit = |amount: i128, suffix: &str| {
        if amount != 0 {
            let _ = write!(text, "{amount}{suffix}");
        }
    };
    unit(i128::from(months / 12), "y");
    unit(i128::from(months % 12), "mo");
    unit(i128::from(days), "d");
    unit(nanos / 3_600_000_000_000, "h");
    unit(nanos % 3_600_000_000_000 / 60_000_000_000, "m");
    unit(nanos % 60_000_000_000 / 1_000_000_000, "s");
    unit(nanos % 1_000_000_000 / 1_000_000, "ms");
    unit(nanos % 1_000_000 / 1000, "us");
    unit(nanos % 1000, "ns");
    if text.is_empty() || text == "-" {
        text = "0s".into();
    }
    text
}

fn push_json_string(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

fn push_float(out: &mut String, text: String, finite: bool) {
    if finite {
        out.push_str(&text);
    } else {
        push_json_string(out, &text);
    }
}

fn json_key(key: &CqlValue) -> String {
    let mut text = String::new();
    write_json(&mut text, key);
    if text.starts_with('"') {
        text
    } else {
        let mut quoted = String::new();
        push_json_string(&mut quoted, &text);
        quoted
    }
}

/// The JSON-like text of any value (see the module docs).
pub(crate) fn write_json(out: &mut String, value: &CqlValue) {
    match value {
        CqlValue::Ascii(text) | CqlValue::Text(text) => push_json_string(out, text),
        CqlValue::Boolean(flag) => out.push_str(if *flag { "true" } else { "false" }),
        CqlValue::TinyInt(number) => {
            let _ = write!(out, "{number}");
        }
        CqlValue::SmallInt(number) => {
            let _ = write!(out, "{number}");
        }
        CqlValue::Int(number) => {
            let _ = write!(out, "{number}");
        }
        CqlValue::BigInt(number) => {
            let _ = write!(out, "{number}");
        }
        CqlValue::Counter(counter) => {
            let _ = write!(out, "{}", counter.0);
        }
        CqlValue::Float(number) => push_float(out, number.to_string(), number.is_finite()),
        CqlValue::Double(number) => push_float(out, number.to_string(), number.is_finite()),
        CqlValue::Decimal(decimal) => {
            let (bytes, scale) = decimal.as_signed_be_bytes_slice_and_exponent();
            out.push_str(&decimal_text(bytes, scale));
        }
        CqlValue::Varint(varint) => out.push_str(&varint_text(varint.as_signed_bytes_be_slice())),
        CqlValue::Blob(bytes) => push_json_string(out, &hex(bytes)),
        CqlValue::Uuid(uuid) => push_json_string(out, &uuid_text(uuid.as_bytes())),
        CqlValue::Timeuuid(uuid) => push_json_string(out, &uuid_text(uuid.as_bytes())),
        CqlValue::Inet(address) => push_json_string(out, &address.to_string()),
        CqlValue::Date(date) => push_json_string(out, &date_text(i64::from(date.0) - (1 << 31))),
        CqlValue::Time(time) => push_json_string(out, &time_text(time.0)),
        CqlValue::Timestamp(timestamp) => push_json_string(out, &timestamp_text(timestamp.0)),
        CqlValue::Duration(duration) => push_json_string(
            out,
            &duration_text(duration.months, duration.days, duration.nanoseconds),
        ),
        CqlValue::List(items) | CqlValue::Set(items) | CqlValue::Vector(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json(out, item);
            }
            out.push(']');
        }
        CqlValue::Map(entries) => {
            out.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&json_key(key));
                out.push(':');
                write_json(out, item);
            }
            out.push('}');
        }
        CqlValue::UserDefinedType { fields, .. } => {
            out.push('{');
            for (index, (name, item)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                push_json_string(out, name);
                out.push(':');
                match item {
                    Some(item) => write_json(out, item),
                    None => out.push_str("null"),
                }
            }
            out.push('}');
        }
        CqlValue::Tuple(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                match item {
                    Some(item) => write_json(out, item),
                    None => out.push_str("null"),
                }
            }
            out.push(']');
        }
        _ => out.push_str("null"),
    }
}

// ---------------------------------------------------------------------------------------
// Rows to Arrow.
// ---------------------------------------------------------------------------------------

/// A result column as the reply names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnInfo {
    pub name: String,
    pub ty: Ty,
}

enum Builder {
    Bool(BooleanBuilder),
    I8(Int8Builder),
    I16(Int16Builder),
    I32(Int32Builder),
    I64(Int64Builder),
    F32(Float32Builder),
    F64(Float64Builder),
    Text(StringBuilder),
    Binary(BinaryBuilder),
    Date(Date32Builder),
    Time(Time64NanosecondBuilder),
    Timestamp(TimestampMillisecondBuilder),
}

impl Builder {
    fn new(ty: &Ty, rows: usize) -> Self {
        match ty.arrow() {
            DataType::Boolean => Self::Bool(BooleanBuilder::with_capacity(rows)),
            DataType::Int8 => Self::I8(Int8Builder::with_capacity(rows)),
            DataType::Int16 => Self::I16(Int16Builder::with_capacity(rows)),
            DataType::Int32 => Self::I32(Int32Builder::with_capacity(rows)),
            DataType::Int64 => Self::I64(Int64Builder::with_capacity(rows)),
            DataType::Float32 => Self::F32(Float32Builder::with_capacity(rows)),
            DataType::Float64 => Self::F64(Float64Builder::with_capacity(rows)),
            DataType::Binary => Self::Binary(BinaryBuilder::with_capacity(rows, rows * 16)),
            DataType::Date32 => Self::Date(Date32Builder::with_capacity(rows)),
            DataType::Time64(_) => Self::Time(Time64NanosecondBuilder::with_capacity(rows)),
            DataType::Timestamp(..) => Self::Timestamp(TimestampMillisecondBuilder::with_capacity(rows)),
            _ => Self::Text(StringBuilder::with_capacity(rows, rows * 16)),
        }
    }

    fn push(&mut self, value: Option<&CqlValue>) {
        let Some(value) = value else {
            return self.push_null();
        };
        match (&mut *self, value) {
            (Self::Bool(builder), CqlValue::Boolean(flag)) => builder.append_value(*flag),
            (Self::I8(builder), CqlValue::TinyInt(number)) => builder.append_value(*number),
            (Self::I16(builder), CqlValue::SmallInt(number)) => builder.append_value(*number),
            (Self::I32(builder), CqlValue::Int(number)) => builder.append_value(*number),
            (Self::I64(builder), CqlValue::BigInt(number)) => builder.append_value(*number),
            (Self::I64(builder), CqlValue::Counter(counter)) => builder.append_value(counter.0),
            (Self::F32(builder), CqlValue::Float(number)) => builder.append_value(*number),
            (Self::F64(builder), CqlValue::Double(number)) => builder.append_value(*number),
            (Self::Binary(builder), CqlValue::Blob(bytes)) => builder.append_value(bytes),
            (Self::Date(builder), CqlValue::Date(date)) => {
                builder.append_value((i64::from(date.0) - (1 << 31)) as i32);
            }
            (Self::Time(builder), CqlValue::Time(time)) => builder.append_value(time.0),
            (Self::Timestamp(builder), CqlValue::Timestamp(timestamp)) => builder.append_value(timestamp.0),
            (Self::Text(builder), value) => match value {
                CqlValue::Ascii(text) | CqlValue::Text(text) => builder.append_value(text),
                CqlValue::Empty => builder.append_null(),
                CqlValue::Decimal(decimal) => {
                    let (bytes, scale) = decimal.as_signed_be_bytes_slice_and_exponent();
                    builder.append_value(decimal_text(bytes, scale));
                }
                CqlValue::Varint(varint) => builder.append_value(varint_text(varint.as_signed_bytes_be_slice())),
                CqlValue::Uuid(uuid) => builder.append_value(uuid_text(uuid.as_bytes())),
                CqlValue::Timeuuid(uuid) => builder.append_value(uuid_text(uuid.as_bytes())),
                CqlValue::Inet(address) => builder.append_value(address.to_string()),
                CqlValue::Duration(duration) => {
                    builder.append_value(duration_text(duration.months, duration.days, duration.nanoseconds));
                }
                other => {
                    let mut text = String::new();
                    write_json(&mut text, other);
                    builder.append_value(text);
                }
            },
            // An empty value (a legacy of the storage format) or a value the metadata did not announce.
            _ => self.push_null(),
        }
    }

    fn push_null(&mut self) {
        match self {
            Self::Bool(builder) => builder.append_null(),
            Self::I8(builder) => builder.append_null(),
            Self::I16(builder) => builder.append_null(),
            Self::I32(builder) => builder.append_null(),
            Self::I64(builder) => builder.append_null(),
            Self::F32(builder) => builder.append_null(),
            Self::F64(builder) => builder.append_null(),
            Self::Text(builder) => builder.append_null(),
            Self::Binary(builder) => builder.append_null(),
            Self::Date(builder) => builder.append_null(),
            Self::Time(builder) => builder.append_null(),
            Self::Timestamp(builder) => builder.append_null(),
        }
    }

    fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Bool(builder) => Arc::new(builder.finish()),
            Self::I8(builder) => Arc::new(builder.finish()),
            Self::I16(builder) => Arc::new(builder.finish()),
            Self::I32(builder) => Arc::new(builder.finish()),
            Self::I64(builder) => Arc::new(builder.finish()),
            Self::F32(builder) => Arc::new(builder.finish()),
            Self::F64(builder) => Arc::new(builder.finish()),
            Self::Text(builder) => Arc::new(builder.finish()),
            Self::Binary(builder) => Arc::new(builder.finish()),
            Self::Date(builder) => Arc::new(builder.finish()),
            Self::Time(builder) => Arc::new(builder.finish()),
            Self::Timestamp(builder) => Arc::new(builder.finish()),
        }
    }
}

/// Collects rows into one Arrow batch.
pub(crate) struct Decoder {
    columns: Vec<ColumnInfo>,
    builders: Vec<Builder>,
    rows: usize,
}

impl Decoder {
    pub(crate) fn new(columns: Vec<ColumnInfo>, capacity: usize) -> Self {
        let builders = columns.iter().map(|column| Builder::new(&column.ty, capacity)).collect();
        Self {
            columns,
            builders,
            rows: 0,
        }
    }

    pub(crate) fn push(&mut self, row: &Row) {
        for (builder, value) in self.builders.iter_mut().zip(&row.columns) {
            builder.push(value.as_ref());
        }
        self.rows += 1;
    }

    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    /// The page's batch and its column descriptors.
    pub(crate) fn finish(mut self) -> Result<(RecordBatch, Vec<PageColumn>), String> {
        let schema = Schema::new(
            self.columns
                .iter()
                .map(|column| Field::new(&column.name, column.ty.arrow(), true))
                .collect::<Vec<_>>(),
        );
        let arrays: Vec<ArrayRef> = self.builders.iter_mut().map(Builder::finish).collect();
        let batch = engine_driver_kit::batch_with_row_count(Arc::new(schema), arrays, self.rows)
            .map_err(|error| error.message)?;
        let columns = self
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| PageColumn {
                id: index.to_string(),
                name: column.name.clone(),
                data_type: column.ty.label(),
                nullable: true,
            })
            .collect();
        Ok((batch, columns))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::cast::AsArray;
    use scylla::value::{CqlDate, CqlDecimal, CqlDuration, CqlTime, CqlTimestamp, CqlVarint};

    #[test]
    fn a_type_is_read_from_system_schema_and_labelled() {
        assert_eq!(Ty::parse("int"), Ty::Int);
        assert_eq!(Ty::parse("VARCHAR"), Ty::Text);
        assert_eq!(Ty::parse("timeuuid"), Ty::Timeuuid);
        assert_eq!(Ty::parse("frozen<list<int>>"), Ty::Other("frozen<list<int>>".into()));
        assert_eq!(Ty::parse("bigint").label(), "bigint");
        assert_eq!(Ty::parse("timestamp").label(), "timestamp (utc)");
        assert_eq!(Ty::parse("counter").label(), "counter (read-only)");
        assert_eq!(Ty::parse("duration").label(), "duration (read-only)");
        assert_eq!(Ty::parse("map<text, int>").label(), "map<text, int> (read-only)");
        assert_eq!(Ty::parse("varint").arrow(), DataType::Utf8);
        assert_eq!(Ty::parse("decimal").arrow(), DataType::Utf8);
        assert_eq!(Ty::parse("date").arrow(), DataType::Date32);
        assert_eq!(Ty::parse("time").arrow(), DataType::Time64(TimeUnit::Nanosecond));
        assert_eq!(Ty::parse("timestamp").arrow(), DataType::Timestamp(TimeUnit::Millisecond, None));
        for editable in ["ascii", "text", "boolean", "tinyint", "int", "float", "decimal", "varint", "blob", "uuid", "inet", "date", "time", "timestamp"] {
            assert!(Ty::parse(editable).is_editable(), "{editable}");
        }
        for read_only in ["counter", "duration", "list<int>", "set<text>", "tuple<int, text>", "vector<float, 3>", "address"] {
            assert!(!Ty::parse(read_only).is_editable(), "{read_only}");
        }
    }

    #[test]
    fn calendar_text_round_trips_through_the_day_count() {
        for (year, month, day) in [(1970, 1, 1), (2024, 2, 29), (1969, 12, 31), (1, 1, 1), (9999, 12, 31), (-1, 1, 1), (2262, 4, 12)] {
            let days = days_from_civil(year, month, day);
            assert_eq!(civil_from_days(days), (year, month, day));
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(date_text(19_782), "2024-02-29");
        assert_eq!(date_text(-719_162), "0001-01-01");
        assert_eq!(time_text(0), "00:00:00");
        assert_eq!(time_text(86_399_999_999_999), "23:59:59.999999999");
        assert_eq!(time_text(45_296_120_000_000), "12:34:56.12");
        assert_eq!(timestamp_text(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(timestamp_text(1_709_251_199_123), "2024-02-29T23:59:59.123Z");
        assert_eq!(timestamp_text(-1), "1969-12-31T23:59:59.999Z");
    }

    #[test]
    fn a_varint_is_exact_whatever_its_size() {
        assert_eq!(varint_text(&[]), "0");
        assert_eq!(varint_text(&[0x00]), "0");
        assert_eq!(varint_text(&[0x7f]), "127");
        assert_eq!(varint_text(&[0x00, 0x80]), "128");
        assert_eq!(varint_text(&[0xff]), "-1");
        assert_eq!(varint_text(&[0x80]), "-128");
        assert_eq!(varint_text(&[0xff, 0x7f]), "-129");
        // 2^64 = 18446744073709551616; -2^64 and 2^127 - 1 and 10^40.
        assert_eq!(varint_text(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0]), "18446744073709551616");
        assert_eq!(varint_text(&[0xff, 0, 0, 0, 0, 0, 0, 0, 0]), "-18446744073709551616");
        let mut max = vec![0x7f];
        max.extend([0xff; 15]);
        assert_eq!(varint_text(&max), "170141183460469231731687303715884105727");
        // 10^40 = 0x1D6329F1C35CA4BFABB9F5610000000000
        let ten_to_40 = [0x1d, 0x63, 0x29, 0xf1, 0xc3, 0x5c, 0xa4, 0xbf, 0xab, 0xb9, 0xf5, 0x61, 0, 0, 0, 0, 0];
        assert_eq!(varint_text(&ten_to_40), "10000000000000000000000000000000000000000");
    }

    #[test]
    fn a_decimal_keeps_every_digit_and_its_scale() {
        assert_eq!(decimal_text(&[0x04, 0xd2], 2), "12.34");
        assert_eq!(decimal_text(&[0x05], 3), "0.005");
        assert_eq!(decimal_text(&[0xfb], 3), "-0.005");
        assert_eq!(decimal_text(&[0x00], 2), "0.00");
        assert_eq!(decimal_text(&[0x7b], 0), "123");
        assert_eq!(decimal_text(&[0x01], -3), "1E+3");
        assert_eq!(decimal_text(&[0xff], -3), "-1E+3");
        assert_eq!(decimal_text(&[0x00], -3), "0");
        // 2^100 = 0x10 followed by twelve zero bytes: past any f64 or i128 digit count of precision.
        let mut big = vec![0x10];
        big.extend([0; 12]);
        let mut value = CqlValue::Decimal(CqlDecimal::from_signed_be_bytes_and_exponent(big, 5));
        let mut text = String::new();
        write_json(&mut text, &value);
        assert_eq!(text, "12676506002282294014967032.05376");
        value = CqlValue::Varint(CqlVarint::from_signed_bytes_be(vec![0xff, 0x7f]));
        let mut text = String::new();
        write_json(&mut text, &value);
        assert_eq!(text, "-129");
    }

    #[test]
    fn a_duration_is_written_as_cql_reads_it() {
        assert_eq!(duration_text(0, 0, 0), "0s");
        assert_eq!(duration_text(14, 3, 3_723_000_000_000), "1y2mo3d1h2m3s");
        assert_eq!(duration_text(0, 0, 1_500_000), "1ms500us");
        assert_eq!(duration_text(-1, -2, -3), "-1mo2d3ns");
        assert_eq!(duration_text(0, 0, 90_000_000_000), "1m30s");
    }

    #[test]
    fn collections_are_json_like_text() {
        let mut text = String::new();
        let value = CqlValue::Map(vec![
            (CqlValue::Text("a\"b".into()), CqlValue::List(vec![CqlValue::Int(1), CqlValue::Int(2)])),
            (CqlValue::Text("c".into()), CqlValue::List(vec![])),
        ]);
        write_json(&mut text, &value);
        assert_eq!(text, "{\"a\\\"b\":[1,2],\"c\":[]}");
        let mut text = String::new();
        write_json(
            &mut text,
            &CqlValue::Map(vec![(CqlValue::Int(7), CqlValue::Blob(vec![0xde, 0xad]))]),
        );
        assert_eq!(text, "{\"7\":\"0xdead\"}");
        let mut text = String::new();
        write_json(
            &mut text,
            &CqlValue::UserDefinedType {
                keyspace: "ks".into(),
                name: "address".into(),
                fields: vec![
                    ("street".into(), Some(CqlValue::Text("Main".into()))),
                    ("zip".into(), None),
                    ("seen".into(), Some(CqlValue::Timestamp(CqlTimestamp(1_709_251_199_123)))),
                ],
            },
        );
        assert_eq!(text, "{\"street\":\"Main\",\"zip\":null,\"seen\":\"2024-02-29T23:59:59.123Z\"}");
        let mut text = String::new();
        write_json(
            &mut text,
            &CqlValue::Tuple(vec![Some(CqlValue::Double(f64::NAN)), None, Some(CqlValue::Float(1.5)), Some(CqlValue::Double(f64::NEG_INFINITY))]),
        );
        assert_eq!(text, "[\"NaN\",null,1.5,\"-inf\"]");
    }

    #[test]
    fn rows_become_typed_columns() {
        let columns = vec![
            ColumnInfo { name: "b".into(), ty: Ty::Boolean },
            ColumnInfo { name: "i".into(), ty: Ty::Int },
            ColumnInfo { name: "big".into(), ty: Ty::BigInt },
            ColumnInfo { name: "t".into(), ty: Ty::Text },
            ColumnInfo { name: "d".into(), ty: Ty::Date },
            ColumnInfo { name: "tm".into(), ty: Ty::Time },
            ColumnInfo { name: "ts".into(), ty: Ty::Timestamp },
            ColumnInfo { name: "dec".into(), ty: Ty::Decimal },
            ColumnInfo { name: "blob".into(), ty: Ty::Blob },
            ColumnInfo { name: "dur".into(), ty: Ty::Duration },
        ];
        let mut decoder = Decoder::new(columns, 2);
        decoder.push(&Row {
            columns: vec![
                Some(CqlValue::Boolean(true)),
                Some(CqlValue::Int(-5)),
                Some(CqlValue::BigInt(i64::MAX)),
                Some(CqlValue::Text("h\u{e9}".into())),
                Some(CqlValue::Date(CqlDate((1 << 31) + 19_782))),
                Some(CqlValue::Time(CqlTime(45_296_120_000_000))),
                Some(CqlValue::Timestamp(CqlTimestamp(1_709_251_199_123))),
                Some(CqlValue::Decimal(CqlDecimal::from_signed_be_bytes_and_exponent(vec![0x04, 0xd2], 2))),
                Some(CqlValue::Blob(vec![1, 2])),
                Some(CqlValue::Duration(CqlDuration { months: 1, days: 2, nanoseconds: 3 })),
            ],
        });
        decoder.push(&Row {
            columns: vec![None, None, None, Some(CqlValue::Empty), None, None, None, None, None, None],
        });
        assert_eq!(decoder.rows(), 2);
        let (batch, columns) = decoder.finish().unwrap();
        assert_eq!(batch.num_rows(), 2);
        assert_eq!(columns[6].data_type, "timestamp (utc)");
        assert_eq!(columns[9].data_type, "duration (read-only)");
        assert_eq!(columns[7].data_type, "decimal");
        assert!(batch.column(0).as_boolean().value(0));
        assert_eq!(batch.column(2).as_primitive::<arrow_array::types::Int64Type>().value(0), i64::MAX);
        assert_eq!(batch.column(3).as_string::<i32>().value(0), "h\u{e9}");
        assert!(batch.column(3).is_null(1), "an empty value is not shown as a text");
        assert_eq!(batch.column(4).as_primitive::<arrow_array::types::Date32Type>().value(0), 19_782);
        assert_eq!(batch.column(5).as_primitive::<arrow_array::types::Time64NanosecondType>().value(0), 45_296_120_000_000);
        assert_eq!(batch.column(6).as_primitive::<arrow_array::types::TimestampMillisecondType>().value(0), 1_709_251_199_123);
        assert_eq!(batch.column(7).as_string::<i32>().value(0), "12.34");
        assert_eq!(batch.column(8).as_binary::<i32>().value(0), [1, 2]);
        assert_eq!(batch.column(9).as_string::<i32>().value(0), "1mo2d3ns");
        for column in 0..10 {
            assert!(column == 3 || batch.column(column).is_null(1));
        }
    }

    #[test]
    fn a_result_without_columns_still_makes_a_batch() {
        let decoder = Decoder::new(Vec::new(), 0);
        let (batch, columns) = decoder.finish().unwrap();
        assert_eq!((batch.num_rows(), batch.num_columns(), columns.len()), (0, 0, 0));
    }
}
