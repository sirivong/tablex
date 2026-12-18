//! Column types and their Arrow representation.
//!
//! An SQL reply names every column's type (`keyword`, `long`, `datetime`, ...) and a `_search`
//! reply names none: a column's type is then taken from its values. Cells are JSON values; a
//! page is held as rows (at most one page and its lookahead row) and turned into Arrow columns
//! by [`build`].
//!
//! | server type                                   | Arrow                 | note                          |
//! |-----------------------------------------------|-----------------------|-------------------------------|
//! | `boolean`                                     | Boolean               |                               |
//! | `byte`, `short`, `integer`, `long`            | Int8 .. Int64         |                               |
//! | `unsigned_long`                               | UInt64                |                               |
//! | `float`, `half_float`                         | Float32               |                               |
//! | `double`, `scaled_float`                      | Float64               |                               |
//! | `date`, `datetime`, `date_nanos`, `timestamp` | Timestamp(us / ns)    | the UTC wall time, `(utc)`    |
//! | `binary`                                      | Binary                | base64 on the wire            |
//! | `keyword`, `text`, `ip` and kin               | Utf8                  | editable                      |
//! | everything else                               | Utf8                  | `<type> (read-only)`          |
//!
//! "Everything else" is `geo_point`, `geo_shape`, `object`, `nested`, `struct`, `array`,
//! `flattened`, `time`, intervals ...: their JSON (or the server's) text, which cannot be written
//! back from text, so the label says so and the app keeps the column read-only.
//!
//! A timestamp is always shown as the UTC instant: Elasticsearch stores dates in UTC, and the
//! driver asks for a `UTC` time zone. The unit is microseconds, or nanoseconds when a value has
//! more than six fraction digits (`date_nanos`); a value that does not fit (before 1677 or after
//! 2262 in nanoseconds, or not an ISO date at all) turns its column into the server's text
//! (`<type> (read-only)`) instead of failing or showing a wrong instant.

use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Float32Builder, Float64Builder, Int16Builder, Int32Builder,
    Int64Builder, Int8Builder, StringBuilder, TimestampMicrosecondBuilder,
    TimestampNanosecondBuilder, UInt64Builder,
};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{Field, Schema};
use base64::Engine as _;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Bool,
    I8,
    I16,
    I32,
    I64,
    U64,
    F32,
    F64,
    Timestamp,
    Binary,
    /// Text a user can edit as text (`keyword`, `text`, `ip` ...).
    Text,
    /// Text the app must not offer to edit.
    ServerText,
}

/// A column: its name (a dotted path for a nested field) and its type as the server names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    pub name: String,
    pub ty: String,
    pub kind: Kind,
}

impl Column {
    /// A column of server type `ty` (`keyword`, `long`, `datetime` ...).
    pub(crate) fn new(name: impl Into<String>, ty: &str) -> Self {
        Self {
            name: name.into(),
            ty: ty.to_owned(),
            kind: kind_of(ty),
        }
    }

    /// The label the page carries: the type, plus what the app must know.
    pub(crate) fn label(&self) -> String {
        match self.kind {
            Kind::Timestamp => format!("{} (utc)", self.ty),
            Kind::ServerText => format!("{} (read-only)", self.ty),
            _ => self.ty.clone(),
        }
    }

    fn become_text(&mut self) {
        self.kind = Kind::ServerText;
    }
}

/// The kind of a type name of either server (names are case-insensitive).
pub(crate) fn kind_of(ty: &str) -> Kind {
    match ty.to_ascii_lowercase().as_str() {
        "boolean" | "bool" => Kind::Bool,
        "byte" | "tinyint" => Kind::I8,
        "short" | "smallint" => Kind::I16,
        "integer" | "int" => Kind::I32,
        "long" | "bigint" => Kind::I64,
        "unsigned_long" => Kind::U64,
        "float" | "half_float" => Kind::F32,
        "double" | "scaled_float" => Kind::F64,
        "date" | "datetime" | "date_nanos" | "timestamp" => Kind::Timestamp,
        "binary" => Kind::Binary,
        "keyword" | "text" | "string" | "ip" | "constant_keyword" | "wildcard" | "match_only_text"
        | "version" | "search_as_you_type" => Kind::Text,
        _ => Kind::ServerText,
    }
}

fn fail(column: &Column, what: impl std::fmt::Display) -> String {
    format!("column `{}` ({}): {what}", column.name, column.ty)
}

fn parse_special(text: &str) -> Option<f64> {
    match text {
        "NaN" => Some(f64::NAN),
        "Infinity" | "+Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        _ => None,
    }
}

fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9.0e15).map(|f| f as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok().or_else(|| parse_special(text)),
        _ => None,
    }
}

/// The text a cell shows in a text column: a string as it is, anything else as compact JSON.
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Days from 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

fn digits(text: &str, min: usize, max: usize) -> Option<i64> {
    (text.len() >= min && text.len() <= max && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// An ISO-8601 date or date-time (`T` or a space between them, optional fraction, optional `Z` or
/// offset) as `(seconds since the epoch, nanoseconds)`, in UTC. `None` for anything else.
pub(crate) fn parse_timestamp(value: &str) -> Option<(i64, u32)> {
    let value = value.trim();
    let (date, rest) = match value.find(['T', ' ']) {
        Some(at) => (&value[..at], Some(&value[at + 1..])),
        None => (value, None),
    };
    let mut parts = date.splitn(3, '-');
    let (year, month, day) = (
        digits(parts.next()?, 4, 4)?,
        digits(parts.next()?, 2, 2)?,
        digits(parts.next()?, 2, 2)?,
    );
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let mut seconds = days_from_civil(year, month, day) * 86_400;
    let mut nanos = 0_u32;
    if let Some(rest) = rest {
        // The offset: `Z`, `+hh:mm`, `-hhmm` ...
        let (clock, offset) = match rest.find(['Z', '+', '-']) {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, ""),
        };
        let offset_seconds = match offset {
            "" | "Z" => 0,
            _ => {
                let sign = if offset.starts_with('-') { -1 } else { 1 };
                let body = offset[1..].replace(':', "");
                // Digits only: the slices below are byte offsets, and must not cut a character.
                if !body.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let (hours, minutes) = match body.len() {
                    2 => (digits(&body, 2, 2)?, 0),
                    4 => (digits(&body[..2], 2, 2)?, digits(&body[2..], 2, 2)?),
                    _ => return None,
                };
                if hours > 23 || minutes > 59 {
                    return None;
                }
                sign * (hours * 3600 + minutes * 60)
            }
        };
        let (clock, fraction) = match clock.split_once('.') {
            Some((clock, fraction)) => (clock, Some(fraction)),
            None => (clock, None),
        };
        let mut fields = clock.splitn(3, ':');
        let hour = digits(fields.next()?, 2, 2)?;
        let minute = digits(fields.next()?, 2, 2)?;
        let second = fields.next().map_or(Some(0), |s| digits(s, 2, 2))?;
        if hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        seconds += hour * 3600 + minute * 60 + second - offset_seconds;
        if let Some(fraction) = fraction {
            if fraction.is_empty() || fraction.len() > 9 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            nanos = format!("{fraction:0<9}").parse().ok()?;
        }
    }
    Some((seconds, nanos))
}

/// Nanoseconds since the epoch, when they fit an i64 (until 2262-04-11).
fn epoch_nanos(seconds: i64, nanos: u32) -> Option<i64> {
    seconds.checked_mul(1_000_000_000)?.checked_add(i64::from(nanos))
}

/// The number of fraction digits a timestamp text carries.
fn fraction_digits(value: &str) -> usize {
    let Some((_, after)) = value.split_once('.') else {
        return 0;
    };
    after.bytes().take_while(u8::is_ascii_digit).count()
}

enum Builder {
    Bool(BooleanBuilder),
    I8(Int8Builder),
    I16(Int16Builder),
    I32(Int32Builder),
    I64(Int64Builder),
    U64(UInt64Builder),
    F32(Float32Builder),
    F64(Float64Builder),
    Micros(TimestampMicrosecondBuilder),
    Nanos(TimestampNanosecondBuilder),
    Binary(BinaryBuilder),
    Text(StringBuilder),
}

/// Arrow columns for `rows`. Returns the batch and the columns as they ended up (a timestamp
/// column that does not fit is text now).
pub(crate) fn build(
    mut columns: Vec<Column>,
    rows: &[Vec<Value>],
) -> Result<(RecordBatch, Vec<Column>), String> {
    // A timestamp column's unit and fit are decided over every value.
    let mut nanos = vec![false; columns.len()];
    for (index, column) in columns.iter_mut().enumerate() {
        if column.kind != Kind::Timestamp {
            continue;
        }
        let mut fits = true;
        for row in rows {
            match row.get(index) {
                None | Some(Value::Null) => {}
                Some(Value::String(value)) => match parse_timestamp(value) {
                    Some((seconds, fraction)) => {
                        if fraction_digits(value) > 6 {
                            nanos[index] = true;
                        }
                        let _ = (seconds, fraction);
                    }
                    None => fits = false,
                },
                Some(_) => fits = false,
            }
        }
        if fits && nanos[index] {
            // Nanoseconds since the epoch must fit an i64.
            fits = rows.iter().all(|row| match row.get(index) {
                Some(Value::String(value)) => parse_timestamp(value)
                    .is_some_and(|(seconds, nanos)| epoch_nanos(seconds, nanos).is_some()),
                _ => true,
            });
        }
        if !fits {
            column.become_text();
        }
    }
    let mut builders: Vec<Builder> = columns
        .iter()
        .enumerate()
        .map(|(index, column)| match column.kind {
            Kind::Bool => Builder::Bool(BooleanBuilder::new()),
            Kind::I8 => Builder::I8(Int8Builder::new()),
            Kind::I16 => Builder::I16(Int16Builder::new()),
            Kind::I32 => Builder::I32(Int32Builder::new()),
            Kind::I64 => Builder::I64(Int64Builder::new()),
            Kind::U64 => Builder::U64(UInt64Builder::new()),
            Kind::F32 => Builder::F32(Float32Builder::new()),
            Kind::F64 => Builder::F64(Float64Builder::new()),
            Kind::Timestamp if nanos[index] => Builder::Nanos(TimestampNanosecondBuilder::new()),
            Kind::Timestamp => Builder::Micros(TimestampMicrosecondBuilder::new()),
            Kind::Binary => Builder::Binary(BinaryBuilder::new()),
            Kind::Text | Kind::ServerText => Builder::Text(StringBuilder::new()),
        })
        .collect();
    for row in rows {
        for (index, (builder, column)) in builders.iter_mut().zip(&columns).enumerate() {
            let cell = row.get(index).unwrap_or(&Value::Null);
            push(builder, column, cell)?;
        }
    }
    let arrays: Vec<ArrayRef> = builders.into_iter().map(finish).collect();
    let fields: Vec<Field> = columns
        .iter()
        .zip(&arrays)
        .map(|(column, array)| Field::new(&column.name, array.data_type().clone(), true))
        .collect();
    let batch = engine_driver_kit::batch_with_row_count(Arc::new(Schema::new(fields)), arrays, rows.len())
        .map_err(|error| error.message)?;
    Ok((batch, columns))
}

fn push(builder: &mut Builder, column: &Column, cell: &Value) -> Result<(), String> {
    if cell.is_null() {
        match builder {
            Builder::Bool(b) => b.append_null(),
            Builder::I8(b) => b.append_null(),
            Builder::I16(b) => b.append_null(),
            Builder::I32(b) => b.append_null(),
            Builder::I64(b) => b.append_null(),
            Builder::U64(b) => b.append_null(),
            Builder::F32(b) => b.append_null(),
            Builder::F64(b) => b.append_null(),
            Builder::Micros(b) => b.append_null(),
            Builder::Nanos(b) => b.append_null(),
            Builder::Binary(b) => b.append_null(),
            Builder::Text(b) => b.append_null(),
        }
        return Ok(());
    }
    macro_rules! int {
        ($b:expr, $t:ty) => {{
            let value = integer(cell)
                .and_then(|v| <$t>::try_from(v).ok())
                .ok_or_else(|| fail(column, format!("`{cell}` is not an integer of this size")))?;
            $b.append_value(value);
        }};
    }
    match builder {
        Builder::Bool(b) => match cell {
            Value::Bool(value) => b.append_value(*value),
            Value::String(value) if value.eq_ignore_ascii_case("true") => b.append_value(true),
            Value::String(value) if value.eq_ignore_ascii_case("false") => b.append_value(false),
            _ => return Err(fail(column, format!("`{cell}` is not a boolean"))),
        },
        Builder::I8(b) => int!(b, i8),
        Builder::I16(b) => int!(b, i16),
        Builder::I32(b) => int!(b, i32),
        Builder::I64(b) => int!(b, i64),
        Builder::U64(b) => {
            let value = match cell {
                Value::Number(number) => number.as_u64(),
                Value::String(text) => text.trim().parse().ok(),
                _ => None,
            }
            .ok_or_else(|| fail(column, format!("`{cell}` is not an unsigned integer")))?;
            b.append_value(value);
        }
        Builder::F32(b) => {
            let value = float(cell).ok_or_else(|| fail(column, format!("`{cell}` is not a number")))?;
            b.append_value(value as f32);
        }
        Builder::F64(b) => {
            let value = float(cell).ok_or_else(|| fail(column, format!("`{cell}` is not a number")))?;
            b.append_value(value);
        }
        Builder::Micros(b) => {
            let (seconds, nanos) = timestamp_cell(column, cell)?;
            b.append_value(seconds * 1_000_000 + i64::from(nanos / 1000));
        }
        Builder::Nanos(b) => {
            let (seconds, nanos) = timestamp_cell(column, cell)?;
            b.append_value(
                epoch_nanos(seconds, nanos)
                    .ok_or_else(|| fail(column, "the date does not fit nanoseconds"))?,
            );
        }
        Builder::Binary(b) => {
            let Value::String(encoded) = cell else {
                return Err(fail(column, "a binary value is a base64 string"));
            };
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .map_err(|error| fail(column, format!("not base64: {error}")))?;
            b.append_value(bytes);
        }
        Builder::Text(b) => b.append_value(text(cell)),
    }
    Ok(())
}

fn timestamp_cell(column: &Column, cell: &Value) -> Result<(i64, u32), String> {
    match cell {
        Value::String(value) => parse_timestamp(value)
            .ok_or_else(|| fail(column, format!("`{value}` is not an ISO date"))),
        other => Err(fail(column, format!("`{other}` is not an ISO date"))),
    }
}

fn finish(builder: Builder) -> ArrayRef {
    match builder {
        Builder::Bool(mut b) => Arc::new(b.finish()),
        Builder::I8(mut b) => Arc::new(b.finish()),
        Builder::I16(mut b) => Arc::new(b.finish()),
        Builder::I32(mut b) => Arc::new(b.finish()),
        Builder::I64(mut b) => Arc::new(b.finish()),
        Builder::U64(mut b) => Arc::new(b.finish()),
        Builder::F32(mut b) => Arc::new(b.finish()),
        Builder::F64(mut b) => Arc::new(b.finish()),
        Builder::Micros(mut b) => Arc::new(b.finish()),
        Builder::Nanos(mut b) => Arc::new(b.finish()),
        Builder::Binary(mut b) => Arc::new(b.finish()),
        Builder::Text(mut b) => Arc::new(b.finish()),
    }
}

/// Columns for rows of JSON objects flattened by [`crate::console`]: the type of each column
/// comes from its values (all booleans, all integers, all numbers, all strings; a column that
/// mixes them, or holds arrays or objects, is the values' JSON text and read-only). Integers
/// above `i64::MAX` are `unsigned_long`; mixed with any other number they make a JSON text
/// column, so no digit is rounded.
pub(crate) fn infer(names: &[String], rows: &[Vec<Value>]) -> Vec<Column> {
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let mut seen: Option<&'static str> = None;
            let mut mixed = false;
            for value in rows.iter().filter_map(|row| row.get(index)) {
                let ty = match value {
                    Value::Null => continue,
                    Value::Bool(_) => "boolean",
                    Value::Number(number) if number.is_i64() => "long",
                    // Above i64::MAX a double would lose digits.
                    Value::Number(number) if number.is_u64() => "unsigned_long",
                    Value::Number(_) => "double",
                    Value::String(_) => "keyword",
                    Value::Array(_) | Value::Object(_) => {
                        mixed = true;
                        break;
                    }
                };
                seen = match (seen, ty) {
                    (None, ty) => Some(ty),
                    (Some(a), b) if a == b => Some(a),
                    (Some("long"), "double") | (Some("double"), "long") => Some("double"),
                    _ => {
                        mixed = true;
                        break;
                    }
                };
            }
            match (mixed, seen) {
                (true, _) => Column::new(name.clone(), "json"),
                (false, Some(ty)) => Column::new(name.clone(), ty),
                (false, None) => Column::new(name.clone(), "keyword"),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::cast::AsArray;
    use arrow_array::types::{Int64Type, TimestampMicrosecondType, TimestampNanosecondType};
    use serde_json::json;

    fn one(ty: &str, values: &[Value]) -> (RecordBatch, Vec<Column>) {
        let rows: Vec<Vec<Value>> = values.iter().map(|v| vec![v.clone()]).collect();
        build(vec![Column::new("c", ty)], &rows).unwrap()
    }

    #[test]
    fn type_names_of_both_servers_map_to_kinds() {
        for (ty, kind) in [
            ("keyword", Kind::Text),
            ("TEXT", Kind::Text),
            ("ip", Kind::Text),
            ("long", Kind::I64),
            ("integer", Kind::I32),
            ("short", Kind::I16),
            ("byte", Kind::I8),
            ("unsigned_long", Kind::U64),
            ("half_float", Kind::F32),
            ("scaled_float", Kind::F64),
            ("boolean", Kind::Bool),
            ("datetime", Kind::Timestamp),
            ("timestamp", Kind::Timestamp),
            ("date_nanos", Kind::Timestamp),
            ("binary", Kind::Binary),
            ("geo_point", Kind::ServerText),
            ("object", Kind::ServerText),
            ("nested", Kind::ServerText),
            ("time", Kind::ServerText),
            ("something_new", Kind::ServerText),
        ] {
            assert_eq!(kind_of(ty), kind, "{ty}");
        }
    }

    #[test]
    fn labels_say_what_the_app_must_know() {
        assert_eq!(Column::new("a", "keyword").label(), "keyword");
        assert_eq!(Column::new("a", "datetime").label(), "datetime (utc)");
        assert_eq!(Column::new("a", "geo_point").label(), "geo_point (read-only)");
        assert_eq!(Column::new("a", "object").label(), "object (read-only)");
    }

    #[test]
    fn timestamps_are_read_exactly() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some((0, 0)));
        assert_eq!(parse_timestamp("2020-01-02T03:04:05.123Z"), Some((1_577_934_245, 123_000_000)));
        assert_eq!(parse_timestamp("2020-01-02 03:04:05"), Some((1_577_934_245, 0)));
        assert_eq!(parse_timestamp("2020-01-02T04:04:05+01:00"), Some((1_577_934_245, 0)));
        assert_eq!(parse_timestamp("2020-01-02T02:34:05-0030"), Some((1_577_934_245, 0)));
        assert_eq!(parse_timestamp("2020-01-02"), Some((1_577_923_200, 0)));
        assert_eq!(parse_timestamp("2020-01-02T03:04:05.123456789Z"), Some((1_577_934_245, 123_456_789)));
        assert_eq!(parse_timestamp("1969-12-31T23:59:59Z"), Some((-1, 0)));
        assert_eq!(parse_timestamp("2024-02-29T00:00:00Z").map(|t| t.0), Some(1_709_164_800));
        for bad in [
            "2023-02-29",
            "2020-13-01",
            "2020-01-02T25:00:00Z",
            "yesterday",
            "2020-01-02T03:04:05.Z",
            "2020-01-02T03:04:05+1",
            // A multi-byte character in the offset: no byte slice may cut it.
            "2024-01-31T10:20:30+a\u{e9}1",
            "2024-01-31T10:20:30+\u{e9}\u{e9}",
            "2024-01-31T10:20:30-\u{e9}1:0",
            "2024-01-31T10:20:30+0a",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_page_decodes_into_typed_columns() {
        let columns = vec![
            Column::new("name", "keyword"),
            Column::new("qty", "integer"),
            Column::new("big", "long"),
            Column::new("ok", "boolean"),
            Column::new("ratio", "double"),
            Column::new("shape", "geo_point"),
            Column::new("blob", "binary"),
        ];
        let rows = vec![
            vec![json!("a"), json!(1), json!(9_000_000_000_i64), json!(true), json!(1.5), json!("POINT (2.0 1.0)"), json!("AQID")],
            vec![Value::Null, Value::Null, Value::Null, Value::Null, Value::Null, Value::Null, Value::Null],
            vec![json!(7), json!("5"), json!(3), json!(false), json!(2), json!({"lat": 1}), json!("")],
        ];
        let (batch, columns) = build(columns, &rows).unwrap();
        assert_eq!(batch.num_rows(), 3);
        assert_eq!(batch.column(0).as_string::<i32>().value(2), "7");
        assert_eq!(batch.column(2).as_primitive::<Int64Type>().value(0), 9_000_000_000);
        assert!(batch.column(1).is_null(1));
        assert_eq!(batch.column(5).as_string::<i32>().value(2), r#"{"lat":1}"#);
        assert_eq!(batch.column(6).as_binary::<i32>().value(0), [1, 2, 3]);
        assert_eq!(columns[5].label(), "geo_point (read-only)");
    }

    #[test]
    fn a_timestamp_column_picks_its_unit_and_never_wraps() {
        let (batch, columns) = one("datetime", &[json!("2020-01-02T03:04:05.123Z"), Value::Null]);
        assert_eq!(batch.column(0).as_primitive::<TimestampMicrosecondType>().value(0), 1_577_934_245_123_000);
        assert!(batch.column(0).is_null(1) && columns[0].kind == Kind::Timestamp);
        let (batch, _) = one("date_nanos", &[json!("2020-01-02T03:04:05.123456789Z")]);
        assert_eq!(batch.column(0).as_primitive::<TimestampNanosecondType>().value(0), 1_577_934_245_123_456_789);
        // Nanoseconds do not reach the year 3000: the column is the server's text.
        let (batch, columns) = one("date_nanos", &[json!("3000-01-01T00:00:00.123456789Z")]);
        assert_eq!(batch.column(0).as_string::<i32>().value(0), "3000-01-01T00:00:00.123456789Z");
        assert_eq!(columns[0].label(), "date_nanos (read-only)");
        // A value that is no date does the same instead of failing the page.
        let (batch, columns) = one("datetime", &[json!("2020-01-02T03:04:05Z"), json!("soon")]);
        assert_eq!(batch.column(0).as_string::<i32>().value(1), "soon");
        assert_eq!(columns[0].kind, Kind::ServerText);
    }

    #[test]
    fn nanoseconds_past_the_i64_range_turn_the_column_into_text() {
        // 2262-04-11T23:47:16 is the last whole second an i64 of nanoseconds holds.
        let (batch, columns) = one("date_nanos", &[json!("2262-04-11T23:47:16.854775807Z")]);
        assert_eq!(batch.column(0).as_primitive::<TimestampNanosecondType>().value(0), i64::MAX);
        assert_eq!(columns[0].kind, Kind::Timestamp);
        // The same second with one more nanosecond overflows only in the addition.
        let (batch, columns) = one("date_nanos", &[json!("2262-04-11T23:47:16.854775808Z")]);
        assert_eq!(batch.column(0).as_string::<i32>().value(0), "2262-04-11T23:47:16.854775808Z");
        assert_eq!(columns[0].label(), "date_nanos (read-only)");
        assert_eq!(epoch_nanos(9_223_372_036, 854_775_808), None);
        assert_eq!(epoch_nanos(9_223_372_037, 0), None);
        assert_eq!(epoch_nanos(-1, 0), Some(-1_000_000_000));
    }

    #[test]
    fn a_cell_that_does_not_fit_fails_with_the_column_named() {
        let error = build(vec![Column::new("qty", "byte")], &[vec![json!(300)]]).unwrap_err();
        assert!(error.contains("`qty`") && error.contains("300"), "{error}");
        let error = build(vec![Column::new("ok", "boolean")], &[vec![json!(3)]]).unwrap_err();
        assert!(error.contains("`ok`"), "{error}");
        let error = build(vec![Column::new("b", "binary")], &[vec![json!("!!")]]).unwrap_err();
        assert!(error.contains("base64"), "{error}");
    }

    #[test]
    fn floats_accept_the_special_values_the_reply_spells_out() {
        let (batch, _) = one("double", &[json!("NaN"), json!("-Infinity"), json!(2)]);
        let values = batch.column(0).as_primitive::<arrow_array::types::Float64Type>();
        assert!(values.value(0).is_nan() && values.value(1) == f64::NEG_INFINITY && values.value(2) == 2.0);
    }

    #[test]
    fn an_empty_result_keeps_its_columns() {
        let (batch, columns) = build(vec![Column::new("a", "keyword"), Column::new("b", "long")], &[]).unwrap();
        assert_eq!((batch.num_rows(), batch.num_columns(), columns.len()), (0, 2, 2));
    }

    #[test]
    fn json_columns_are_typed_from_their_values() {
        let names = ["a", "b", "c", "d", "e", "f"].map(String::from).to_vec();
        let rows = vec![
            vec![json!(1), json!(1), json!("x"), json!(true), json!([1]), Value::Null],
            vec![json!(2), json!(1.5), json!(3), json!(false), json!([2]), Value::Null],
        ];
        let columns = infer(&names, &rows);
        let types: Vec<&str> = columns.iter().map(|c| c.ty.as_str()).collect();
        assert_eq!(types, ["long", "double", "json", "boolean", "json", "keyword"]);
    }

    #[test]
    fn a_big_unsigned_integer_keeps_every_digit() {
        let names = ["u", "mixed", "float"].map(String::from).to_vec();
        let rows = vec![
            vec![json!(18_446_744_073_709_551_615_u64), json!(1), json!(18_446_744_073_709_551_615_u64)],
            vec![json!(9_223_372_036_854_775_808_u64), json!(18_446_744_073_709_551_615_u64), json!(1.5)],
        ];
        let columns = infer(&names, &rows);
        let types: Vec<&str> = columns.iter().map(|c| c.ty.as_str()).collect();
        assert_eq!(types, ["unsigned_long", "json", "json"]);
        let (batch, columns) = build(columns, &rows).unwrap();
        assert_eq!(batch.column(0).as_primitive::<arrow_array::types::UInt64Type>().value(0), u64::MAX);
        assert_eq!(batch.column(1).as_string::<i32>().value(1), "18446744073709551615");
        assert_eq!(columns[1].label(), "json (read-only)");
    }
}
