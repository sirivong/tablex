//! The SQL a value becomes when it is written or used as a row key.
//!
//! Trino has no bound parameters in a statement the driver sends (`EXECUTE ... USING` takes
//! literals too), so a value is turned into a **typed literal built from what was validated**:
//! digits of a number, a calendar date, hex of a binary, a `'`-doubled string. Nothing the
//! caller sent is pasted into a statement as it came, and a value the column cannot hold is
//! `mutation.invalid_value` before anything runs (the server would truncate a `varchar(5)`
//! cast, or wrap a number, silently).
//!
//! What the grid shows and what is written agree (see `types`): a date-time is a UTC instant
//! (`2020-01-01T12:34:56.789+00:00`, `... Z`, `... UTC` or `... +01:00` all name one), binary is
//! `0x` + hex, a number is its exact digits. Each literal is cast to the column's own type
//! (`CAST(5 AS tinyint)`), so the written value has exactly that type.
//!
//! Types with no text that round-trips (`array`, `map`, `row`, intervals, `time with time zone`
//! ...) are `mutation.value_not_editable`, whatever the value.

use crate::sql::string_literal;
use crate::types::{parse_date, parse_decimal, parse_time, parse_timestamp, zone_offset, Ty};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::BackendError;
use serde_json::Value;

/// Whether a value is written or addresses a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Write,
    Key,
}

/// The SQL of a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bound {
    pub sql: String,
    /// The value is a floating-point NaN: `col = NaN` is never true, a key says `is_nan(col)`.
    pub nan: bool,
}

fn invalid(column: &str, reason: impl std::fmt::Display) -> BackendError {
    BackendError::with_code(
        codes::MUTATION_INVALID_VALUE,
        format!("column `{column}`: {reason}"),
    )
}

pub(crate) fn not_editable(column: &str, ty: &Ty) -> BackendError {
    BackendError::with_code(
        codes::MUTATION_VALUE_NOT_EDITABLE,
        format!(
            "column `{column}` is {}: its value cannot be written back from the text the grid shows",
            match ty {
                Ty::TimeTz { .. } => "a time with time zone".to_owned(),
                Ty::Other(text) => format!("`{text}`"),
                other => format!("`{}`", other.sql()),
            }
        ),
    )
}

/// The exact text of a number or numeric string.
fn number_text(column: &str, value: &Value) -> Result<String, BackendError> {
    match value {
        Value::Number(number) => Ok(number.to_string()),
        Value::String(text) => Ok(text.trim().to_owned()),
        other => Err(invalid(column, format_args!("expected a number, got {}", kind(other)))),
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "text",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// An integer in `min..=max` from a JSON integer or a string of digits.
fn integer(column: &str, value: &Value, min: i128, max: i128) -> Result<i128, BackendError> {
    let parsed = match value {
        Value::Number(number) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from)),
        Value::String(text) => {
            let text = text.trim();
            let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
            (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| text.parse::<i128>().ok())
                .flatten()
        }
        _ => None,
    };
    match parsed {
        Some(number) if (min..=max).contains(&number) => Ok(number),
        Some(number) => Err(invalid(column, format_args!("{number} is outside {min}..{max}"))),
        None => Err(invalid(column, "expected a whole number")),
    }
}

/// A floating-point value: its text (exact, as Rust prints it) or one of the special values.
enum Float {
    Finite(String),
    Nan,
    Infinity(bool),
}

fn float(column: &str, value: &Value, single: bool) -> Result<Float, BackendError> {
    let text = number_text(column, value)?;
    match text.to_ascii_lowercase().as_str() {
        "nan" => return Ok(Float::Nan),
        "inf" | "+inf" | "infinity" | "+infinity" => return Ok(Float::Infinity(false)),
        "-inf" | "-infinity" => return Ok(Float::Infinity(true)),
        _ => {}
    }
    let shown = if single {
        text.parse::<f32>().ok().filter(|number| number.is_finite()).map(|number| number.to_string())
    } else {
        text.parse::<f64>().ok().filter(|number| number.is_finite()).map(|number| number.to_string())
    };
    shown
        .map(Float::Finite)
        .ok_or_else(|| invalid(column, format_args!("`{text}` is not a finite number")))
}

/// `text` as `Value::String` content: strings as they are, numbers and booleans as their text,
/// arrays and objects as JSON text.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).ok(),
        Value::Null => None,
    }
}

/// `0x` + an even number of hex digits as the digits.
pub(crate) fn hex_digits(text: &str) -> Option<&str> {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    (digits.len() % 2 == 0 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(digits)
}

/// A timestamp text, its date and time in the grid's form and the zone it names (`+00:00` when
/// the type has a zone and the text none).
fn timestamp_parts(
    column: &str,
    text: &str,
    precision: u8,
    zoned: bool,
) -> Result<(String, Option<String>), BackendError> {
    let text = text.trim();
    // Only the separator after the date (`2020-01-01T12:..`) is a `T`: the one of `UTC` is not.
    let normalised = match text.as_bytes().get(10) {
        Some(b'T') => format!("{} {}", &text[..10], &text[11..]),
        _ => text.to_owned(),
    };
    let mut parts = normalised.splitn(2, ' ');
    let (date, rest) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    let clock_length = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_digit() || matches!(byte, b':' | b'.'))
        .count();
    let (clock, zone) = (&rest[..clock_length], rest[clock_length..].trim());
    let shape = "expected YYYY-MM-DD HH:MM:SS[.fraction]";
    if parse_date(date).is_none() {
        return Err(invalid(column, format_args!("`{text}` is not a date and time ({shape})")));
    }
    if parse_time(clock).is_none() {
        return Err(invalid(column, format_args!("`{text}` is not a date and time ({shape})")));
    }
    let fraction = clock.split_once('.').map_or("", |(_, fraction)| fraction);
    // Digits past the column's precision are fine when they are zeros (`.500` in a `timestamp(1)`:
    // the grid shows a value with its server-side padding).
    let extra = fraction.get(usize::from(precision)..).unwrap_or_default();
    if extra.bytes().any(|digit| digit != b'0') || fraction.len() > 9 {
        return Err(invalid(
            column,
            format_args!("`{text}` has more fraction digits than the column keeps ({precision})"),
        ));
    }
    let local = format!("{date} {clock}");
    if !zoned {
        return if zone.is_empty() {
            Ok((local, None))
        } else {
            Err(invalid(column, format_args!("`{text}` has a time zone, the column has none")))
        };
    }
    let offset = if zone.is_empty() {
        Some("+00:00".to_owned())
    } else {
        zone_offset(zone).map(|seconds| {
            let magnitude = seconds.abs();
            format!(
                "{}{:02}:{:02}",
                if seconds < 0 { '-' } else { '+' },
                magnitude / 3600,
                magnitude % 3600 / 60
            )
        })
    };
    let offset = offset.ok_or_else(|| {
        invalid(
            column,
            format_args!("the zone `{zone}` is not UTC, Z or a +HH:MM offset"),
        )
    })?;
    // The calendar check of the instant (a far year must still fit what the server stores).
    parse_timestamp(&format!("{local} {offset}"), true).map_err(|reason| invalid(column, reason))?;
    Ok((local, Some(offset)))
}

fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, length)| {
            group.len() == length && group.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// The unscaled digits of a decimal as text with its decimal point (`12.34`).
fn decimal_text(unscaled: i128, scale: u8) -> String {
    let digits = unscaled.unsigned_abs().to_string();
    let scale = usize::from(scale);
    let padded = format!("{digits:0>width$}", width = scale + 1);
    let (whole, fraction) = padded.split_at(padded.len() - scale);
    let sign = if unscaled < 0 { "-" } else { "" };
    if scale == 0 {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction}")
    }
}

/// The SQL of `value` for column `column` of type `ty`.
pub(crate) fn bind(column: &str, ty: &Ty, value: &Value, role: Role) -> Result<Bound, BackendError> {
    if !ty.is_editable() {
        return Err(not_editable(column, ty));
    }
    if matches!(ty, Ty::Json) && role == Role::Key {
        return Err(BackendError::with_code(
            codes::MUTATION_VALUE_NOT_EDITABLE,
            format!("column `{column}` is json, which Trino cannot compare: it cannot address a row"),
        ));
    }
    let plain = |sql: String| Ok(Bound { sql, nan: false });
    if value.is_null() {
        return plain(format!("CAST(NULL AS {})", ty.sql()));
    }
    let cast = |literal: String| plain(format!("CAST({literal} AS {})", ty.sql()));
    match ty {
        Ty::Boolean => match value {
            Value::Bool(flag) => plain(flag.to_string().to_ascii_uppercase()),
            Value::String(text) if text.eq_ignore_ascii_case("true") => plain("TRUE".into()),
            Value::String(text) if text.eq_ignore_ascii_case("false") => plain("FALSE".into()),
            other => Err(invalid(column, format_args!("expected true or false, got {}", kind(other)))),
        },
        Ty::TinyInt => cast(integer(column, value, i128::from(i8::MIN), i128::from(i8::MAX))?.to_string()),
        Ty::SmallInt => cast(integer(column, value, i128::from(i16::MIN), i128::from(i16::MAX))?.to_string()),
        Ty::Integer => cast(integer(column, value, i128::from(i32::MIN), i128::from(i32::MAX))?.to_string()),
        Ty::BigInt => cast(integer(column, value, i128::from(i64::MIN), i128::from(i64::MAX))?.to_string()),
        Ty::Real | Ty::Double => {
            let single = *ty == Ty::Real;
            match float(column, value, single)? {
                Float::Finite(text) => cast(format!(
                    "{} '{text}'",
                    if single { "REAL" } else { "DOUBLE" }
                )),
                Float::Nan => Ok(Bound {
                    sql: format!("CAST(nan() AS {})", ty.sql()),
                    nan: true,
                }),
                Float::Infinity(negative) => plain(format!(
                    "CAST({}infinity() AS {})",
                    if negative { "-" } else { "" },
                    ty.sql()
                )),
            }
        }
        Ty::Decimal { precision, scale } => {
            let text = number_text(column, value)?;
            // A JSON float carries at most 15 digits the driver can vouch for.
            if matches!(value, Value::Number(number) if !number.is_i64() && !number.is_u64())
                && text.bytes().filter(u8::is_ascii_digit).count() > 15
            {
                return Err(invalid(column, "send a decimal with more than 15 digits as text"));
            }
            let unscaled = parse_decimal(&text, *scale).ok_or_else(|| {
                invalid(column, format_args!("`{text}` is not a decimal with at most {scale} fraction digits"))
            })?;
            if unscaled.unsigned_abs() >= 10_u128.pow(u32::from(*precision)) {
                return Err(invalid(column, format_args!("`{text}` has more than {precision} digits")));
            }
            cast(format!("DECIMAL '{}'", decimal_text(unscaled, *scale)))
        }
        Ty::Varchar(_) | Ty::Char(_) => {
            let text = text_of(value).unwrap_or_default();
            let limit = match ty {
                Ty::Varchar(Some(length)) | Ty::Char(length) => Some(*length as usize),
                _ => None,
            };
            if limit.is_some_and(|limit| text.chars().count() > limit) {
                return Err(invalid(column, format_args!("the text is longer than {}", ty.sql())));
            }
            cast(string_literal(&text))
        }
        Ty::Varbinary => match value {
            Value::String(text) => match hex_digits(text) {
                Some(digits) => plain(format!("X'{digits}'")),
                None => Err(invalid(column, "binary is written as 0x followed by an even number of hex digits")),
            },
            other => Err(invalid(column, format_args!("expected 0x and hex digits, got {}", kind(other)))),
        },
        Ty::Json => {
            let text = text_of(value).unwrap_or_default();
            serde_json::from_str::<Value>(&text)
                .map_err(|error| invalid(column, format_args!("not valid JSON: {error}")))?;
            plain(format!("JSON {}", string_literal(&text)))
        }
        Ty::Date => match value {
            Value::String(text) if parse_date(text.trim()).is_some() => {
                plain(format!("DATE {}", string_literal(text.trim())))
            }
            _ => Err(invalid(column, "expected a date as YYYY-MM-DD")),
        },
        Ty::Time { precision } => match value {
            Value::String(text) => {
                let text = text.trim();
                let fraction = text.split_once('.').map_or("", |(_, fraction)| fraction);
                // Digits past the column's precision are fine when they are zeros (what the grid shows carries the server's padding).
                let kept = fraction.get(usize::from(*precision)..).unwrap_or_default().bytes().all(|digit| digit == b'0');
                match parse_time(text) {
                    Some(_) if kept => {
                        cast(format!("TIME {}", string_literal(text)))
                    }
                    Some(_) => Err(invalid(column, "the time has more fraction digits than the column keeps")),
                    None => Err(invalid(column, "expected a time as HH:MM:SS[.fraction]")),
                }
            }
            other => Err(invalid(column, format_args!("expected a time as text, got {}", kind(other)))),
        },
        Ty::Timestamp { precision } | Ty::TimestampTz { precision } => {
            let zoned = matches!(ty, Ty::TimestampTz { .. });
            let Value::String(text) = value else {
                return Err(invalid(column, format_args!("expected a date and time as text, got {}", kind(value))));
            };
            let (local, offset) = timestamp_parts(column, text, *precision, zoned)?;
            let literal = match offset {
                Some(offset) => format!("TIMESTAMP '{local} {offset}'"),
                None => format!("TIMESTAMP '{local}'"),
            };
            cast(literal)
        }
        Ty::Uuid => match value {
            Value::String(text) if is_uuid(text.trim()) => {
                plain(format!("UUID {}", string_literal(&text.trim().to_ascii_lowercase())))
            }
            _ => Err(invalid(column, "expected a UUID as 8-4-4-4-12 hex digits")),
        },
        Ty::IpAddress => match value {
            Value::String(text) => match text.trim().parse::<std::net::IpAddr>() {
                Ok(address) => plain(format!("IPADDRESS '{address}'")),
                Err(_) => Err(invalid(column, "expected an IPv4 or IPv6 address")),
            },
            other => Err(invalid(column, format_args!("expected an address as text, got {}", kind(other)))),
        },
        Ty::TimeTz { .. } | Ty::Other(_) => Err(not_editable(column, ty)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(ty: &str, value: Value) -> Result<String, BackendError> {
        bind("c", &Ty::parse(ty), &value, Role::Write).map(|bound| bound.sql)
    }

    fn code(result: Result<String, BackendError>) -> String {
        result.unwrap_err().code.unwrap().into_owned()
    }

    #[test]
    fn numbers_are_exact_digits_cast_to_the_column() {
        assert_eq!(write("tinyint", json!(5)).unwrap(), "CAST(5 AS tinyint)");
        assert_eq!(write("bigint", json!("-9223372036854775808")).unwrap(), "CAST(-9223372036854775808 AS bigint)");
        assert_eq!(write("bigint", json!(9_007_199_254_740_993_i64)).unwrap(), "CAST(9007199254740993 AS bigint)");
        assert_eq!(code(write("tinyint", json!(300))), "mutation.invalid_value");
        assert_eq!(code(write("integer", json!("1.5"))), "mutation.invalid_value");
        assert_eq!(code(write("integer", json!(1.5))), "mutation.invalid_value");
        assert_eq!(code(write("integer", json!(true))), "mutation.invalid_value");
        assert_eq!(write("decimal(10,2)", json!("12.3")).unwrap(), "CAST(DECIMAL '12.30' AS decimal(10,2))");
        assert_eq!(write("decimal(10,2)", json!(-0.5)).unwrap(), "CAST(DECIMAL '-0.50' AS decimal(10,2))");
        assert_eq!(write("decimal(5,0)", json!(42)).unwrap(), "CAST(DECIMAL '42' AS decimal(5,0))");
        assert_eq!(code(write("decimal(5,2)", json!("1.234"))), "mutation.invalid_value");
        assert_eq!(code(write("decimal(5,2)", json!("1234.5"))), "mutation.invalid_value");
        assert_eq!(code(write("decimal(20,2)", json!(1.234_567_890_123_456_7))), "mutation.invalid_value");
        assert_eq!(
            write("decimal(30,2)", json!("123456789012345678901234567.89")).unwrap(),
            "CAST(DECIMAL '123456789012345678901234567.89' AS decimal(30,2))"
        );
        assert_eq!(write("double", json!(1.5)).unwrap(), "CAST(DOUBLE '1.5' AS double)");
        assert_eq!(write("real", json!("0.1")).unwrap(), "CAST(REAL '0.1' AS real)");
        assert_eq!(write("double", json!("-inf")).unwrap(), "CAST(-infinity() AS double)");
        assert_eq!(write("double", json!("NaN")).unwrap(), "CAST(nan() AS double)");
        assert_eq!(code(write("double", json!("abc"))), "mutation.invalid_value");
        assert_eq!(write("boolean", json!(true)).unwrap(), "TRUE");
        assert_eq!(write("boolean", json!("False")).unwrap(), "FALSE");
        assert_eq!(code(write("boolean", json!(1))), "mutation.invalid_value");
    }

    #[test]
    fn nan_is_flagged_for_a_key() {
        let bound = bind("c", &Ty::Double, &json!("nan"), Role::Key).unwrap();
        assert!(bound.nan);
        assert!(!bind("c", &Ty::Double, &json!(1), Role::Key).unwrap().nan);
    }

    #[test]
    fn text_is_quoted_checked_for_length_and_never_truncated() {
        assert_eq!(write("varchar", json!("it's")).unwrap(), "CAST('it''s' AS varchar)");
        assert_eq!(write("varchar(5)", json!("héllo")).unwrap(), "CAST('héllo' AS varchar(5))");
        assert_eq!(code(write("varchar(5)", json!("héllo!"))), "mutation.invalid_value");
        assert_eq!(code(write("char(2)", json!("abc"))), "mutation.invalid_value");
        // A number or a structure written to a text column is its text.
        assert_eq!(write("varchar", json!(5)).unwrap(), "CAST('5' AS varchar)");
        assert_eq!(write("varchar", json!({"a": [1]})).unwrap(), "CAST('{\"a\":[1]}' AS varchar)");
        // Backslashes and newlines are ordinary characters.
        assert_eq!(write("varchar", json!("a\\b\nc")).unwrap(), "CAST('a\\b\nc' AS varchar)");
        // A quote cannot end the literal early.
        assert_eq!(write("varchar", json!("'; DROP TABLE t; --")).unwrap(), "CAST('''; DROP TABLE t; --' AS varchar)");
    }

    #[test]
    fn binary_json_uuid_and_addresses_have_their_own_literals() {
        assert_eq!(write("varbinary", json!("0xDEad01")).unwrap(), "X'DEad01'");
        assert_eq!(write("varbinary", json!("0x")).unwrap(), "X''");
        assert_eq!(code(write("varbinary", json!("0xabc"))), "mutation.invalid_value");
        assert_eq!(code(write("varbinary", json!("hello"))), "mutation.invalid_value");
        assert_eq!(write("json", json!("{\"a\": 1}")).unwrap(), "JSON '{\"a\": 1}'");
        assert_eq!(write("json", json!([1, 2])).unwrap(), "JSON '[1,2]'");
        assert_eq!(code(write("json", json!("{oops"))), "mutation.invalid_value");
        assert_eq!(
            write("uuid", json!("12151FD2-7586-11E9-8F9E-2A86E4085A59")).unwrap(),
            "UUID '12151fd2-7586-11e9-8f9e-2a86e4085a59'"
        );
        assert_eq!(code(write("uuid", json!("not-a-uuid"))), "mutation.invalid_value");
        assert_eq!(write("ipaddress", json!("2001:0db8:0:0:0:0:0:1")).unwrap(), "IPADDRESS '2001:db8::1'");
        assert_eq!(code(write("ipaddress", json!("300.1.1.1"))), "mutation.invalid_value");
    }

    #[test]
    fn dates_and_times_are_validated_calendar_values() {
        assert_eq!(write("date", json!("2020-02-29")).unwrap(), "DATE '2020-02-29'");
        assert_eq!(code(write("date", json!("2021-02-29"))), "mutation.invalid_value");
        assert_eq!(code(write("date", json!("x'); DROP"))), "mutation.invalid_value");
        assert_eq!(write("time(3)", json!("12:34:56.789")).unwrap(), "CAST(TIME '12:34:56.789' AS time(3))");
        assert_eq!(code(write("time(0)", json!("12:34:56.5"))), "mutation.invalid_value");
        // Zeros past the precision are the server's padding, anything else would be lost.
        assert_eq!(write("time(3)", json!("12:34:56.789000")).unwrap(), "CAST(TIME '12:34:56.789000' AS time(3))");
        assert_eq!(write("time(0)", json!("12:34:56.000")).unwrap(), "CAST(TIME '12:34:56.000' AS time(0))");
        assert_eq!(code(write("time(3)", json!("12:34:56.789001"))), "mutation.invalid_value");
        assert_eq!(code(write("time(3)", json!("12:34:56.1234567890"))), "mutation.invalid_value");
        assert_eq!(code(write("time(3)", json!("25:00:00"))), "mutation.invalid_value");
        assert_eq!(
            write("timestamp(3)", json!("2020-01-01T12:34:56.789")).unwrap(),
            "CAST(TIMESTAMP '2020-01-01 12:34:56.789' AS timestamp(3))"
        );
        assert_eq!(
            write("timestamp(3)", json!("2020-01-01 12:34:56")).unwrap(),
            "CAST(TIMESTAMP '2020-01-01 12:34:56' AS timestamp(3))"
        );
        assert_eq!(code(write("timestamp(3)", json!("2020-01-01 12:34:56.7891"))), "mutation.invalid_value");
        assert_eq!(code(write("timestamp(3)", json!("2020-01-01 12:34:56 UTC"))), "mutation.invalid_value");
        assert_eq!(code(write("timestamp(3)", json!("2020-13-01 12:34:56"))), "mutation.invalid_value");
    }

    #[test]
    fn only_the_separator_after_the_date_is_a_t() {
        // The `T` of `UTC` is not the date and time separator: the zone is read as written.
        let ty = "timestamp(3) with time zone";
        for zone in ["UTC", "GMT", "UT", "Z"] {
            assert_eq!(
                write(ty, json!(format!("2020-01-01 12:34:56 {zone}"))).unwrap(),
                "CAST(TIMESTAMP '2020-01-01 12:34:56 +00:00' AS timestamp(3) with time zone)",
                "{zone}"
            );
        }
        assert_eq!(
            write(ty, json!("2020-01-01T12:34:56 UTC")).unwrap(),
            "CAST(TIMESTAMP '2020-01-01 12:34:56 +00:00' AS timestamp(3) with time zone)"
        );
        // Without a zone column, a zone is still refused (not mangled into another error).
        let error = write("timestamp(3)", json!("2020-01-01 12:34:56 UTC")).unwrap_err();
        assert!(error.message.contains("has a time zone"), "{}", error.message);
    }

    #[test]
    fn fraction_digits_past_the_precision_are_fine_when_they_are_zeros() {
        // What the grid shows for a `timestamp(p)` carries the server's padding.
        for (ty, text, literal) in [
            ("timestamp(1)", "2020-01-01 12:34:56.500", "2020-01-01 12:34:56.500"),
            ("timestamp(4)", "2020-01-01 12:34:56.123400", "2020-01-01 12:34:56.123400"),
            ("timestamp(7)", "2020-01-01 12:34:56.123456700", "2020-01-01 12:34:56.123456700"),
        ] {
            let expected = format!("CAST(TIMESTAMP '{literal}' AS {ty})");
            assert_eq!(write(ty, json!(text)).unwrap(), expected);
            let key = bind("c", &Ty::parse(ty), &json!(text), Role::Key).unwrap();
            assert_eq!(key.sql, expected);
        }
        // A digit that is not a zero would be lost.
        assert_eq!(code(write("timestamp(1)", json!("2020-01-01 12:34:56.501"))), "mutation.invalid_value");
        assert_eq!(code(write("timestamp(4)", json!("2020-01-01 12:34:56.123450"))), "mutation.invalid_value");
        assert_eq!(code(write("timestamp(9)", json!("2020-01-01 12:34:56.1234567890"))), "mutation.invalid_value");
        assert_eq!(code(write("timestamp(9)", json!("2020-01-01 12:34:56.0000000000"))), "mutation.invalid_value");
    }

    #[test]
    fn a_zoned_timestamp_is_written_in_the_zone_it_names() {
        let ty = "timestamp(3) with time zone";
        assert_eq!(
            write(ty, json!("2020-01-01T12:34:56.789+00:00")).unwrap(),
            "CAST(TIMESTAMP '2020-01-01 12:34:56.789 +00:00' AS timestamp(3) with time zone)"
        );
        assert_eq!(
            write(ty, json!("2020-01-01 12:34:56Z")).unwrap(),
            "CAST(TIMESTAMP '2020-01-01 12:34:56 +00:00' AS timestamp(3) with time zone)"
        );
        assert_eq!(
            write(ty, json!("2020-01-01 12:34:56 +05:30")).unwrap(),
            "CAST(TIMESTAMP '2020-01-01 12:34:56 +05:30' AS timestamp(3) with time zone)"
        );
        // No zone: the grid's UTC.
        assert_eq!(
            write(ty, json!("2020-01-01 12:34:56")).unwrap(),
            "CAST(TIMESTAMP '2020-01-01 12:34:56 +00:00' AS timestamp(3) with time zone)"
        );
        assert_eq!(code(write(ty, json!("2020-01-01 12:34:56 Europe/Vienna"))), "mutation.invalid_value");
    }

    #[test]
    fn null_is_a_typed_null_and_unwritable_types_are_refused() {
        assert_eq!(write("integer", Value::Null).unwrap(), "CAST(NULL AS integer)");
        assert_eq!(write("timestamp(6) with time zone", Value::Null).unwrap(), "CAST(NULL AS timestamp(6) with time zone)");
        for ty in ["array(integer)", "map(varchar, integer)", "row(a integer)", "interval day to second", "time(3) with time zone", "HyperLogLog"] {
            assert_eq!(code(write(ty, json!("x"))), "mutation.value_not_editable", "{ty}");
            assert_eq!(code(write(ty, Value::Null)), "mutation.value_not_editable", "{ty}");
        }
        // json can be written but not compared.
        let key = bind("c", &Ty::Json, &json!("{}"), Role::Key).unwrap_err();
        assert_eq!(key.code.as_deref(), Some("mutation.value_not_editable"));
    }

    #[test]
    fn decimal_text_keeps_every_digit() {
        assert_eq!(decimal_text(12_345, 2), "123.45");
        assert_eq!(decimal_text(-5, 2), "-0.05");
        assert_eq!(decimal_text(0, 3), "0.000");
        assert_eq!(decimal_text(7, 0), "7");
    }
}
