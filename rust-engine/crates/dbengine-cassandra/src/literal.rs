//! The CQL a value becomes when it is written or used as a row key.
//!
//! A statement the driver builds carries **typed literals built from what was validated**: the
//! digits of a number, a calendar date, hex of a blob, a `'`-doubled string. Nothing the caller
//! sent is pasted into a statement as it came, and a value the column cannot hold is
//! `mutation.invalid_value` before anything runs.
//!
//! What the grid shows and what is written agree (see `types`): a `timestamp` is a UTC instant
//! (`2024-02-29T23:59:59.123`, `... Z`, `... UTC` or `... +01:00` all name one) written as its
//! milliseconds since the epoch, a blob is `0x` + hex, `varint` and `decimal` are their exact
//! digits (a JSON number with more than 15 digits is refused: send it as text), a `float` is the
//! shortest text that reads back as the same `f32`.
//!
//! Types with no text that round-trips (`counter`, `duration`, collections, tuples, user-defined
//! types, vectors) are `mutation.value_not_editable`, whatever the value.

use crate::cql::string_literal;
use crate::types::{days_from_civil, days_in_month, Ty};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::BackendError;
use serde_json::Value;

/// Whether a value is written or addresses a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Write,
    Key,
}

fn invalid(column: &str, reason: impl std::fmt::Display) -> BackendError {
    BackendError::with_code(codes::MUTATION_INVALID_VALUE, format!("column `{column}`: {reason}"))
}

pub(crate) fn not_editable(column: &str, ty: &Ty) -> BackendError {
    BackendError::with_code(
        codes::MUTATION_VALUE_NOT_EDITABLE,
        format!(
            "column `{column}` is `{}`: its value cannot be written back from the text the grid shows",
            ty.name()
        ),
    )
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

/// The exact text of a number or numeric string.
fn number_text(column: &str, value: &Value) -> Result<String, BackendError> {
    match value {
        Value::Number(number) => Ok(number.to_string()),
        Value::String(text) => Ok(text.trim().to_owned()),
        other => Err(invalid(column, format_args!("expected a number, got {}", kind(other)))),
    }
}

/// An integer in `min..=max` from a JSON integer or a string of digits.
fn integer(column: &str, value: &Value, min: i128, max: i128) -> Result<i128, BackendError> {
    let parsed = match value {
        Value::Number(number) => number.as_i64().map(i128::from).or_else(|| number.as_u64().map(i128::from)),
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

/// A floating-point literal: its shortest exact text, or one of CQL's special constants.
fn float(column: &str, value: &Value, single: bool) -> Result<String, BackendError> {
    let text = number_text(column, value)?;
    match text.to_ascii_lowercase().as_str() {
        "nan" => return Ok("NaN".into()),
        "inf" | "+inf" | "infinity" | "+infinity" => return Ok("Infinity".into()),
        "-inf" | "-infinity" => return Ok("-Infinity".into()),
        _ => {}
    }
    let shown = if single {
        text.parse::<f32>().ok().filter(|number| number.is_finite()).map(|number| format!("{number:e}"))
    } else {
        text.parse::<f64>().ok().filter(|number| number.is_finite()).map(|number| format!("{number:e}"))
    };
    shown.ok_or_else(|| invalid(column, format_args!("`{text}` is not a finite number")))
}

/// A `decimal`: `[-]digits[.digits][E[+-]digits]`, as the digits it has (a leading `+` goes).
fn decimal(column: &str, value: &Value) -> Result<String, BackendError> {
    let text = number_text(column, value)?;
    // A JSON float carries at most 15 digits the driver can vouch for.
    if matches!(value, Value::Number(number) if !number.is_i64() && !number.is_u64())
        && text.bytes().filter(u8::is_ascii_digit).count() > 15
    {
        return Err(invalid(column, "send a decimal with more than 15 digits as text"));
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(&text);
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(at) => (&unsigned[..at], Some(&unsigned[at + 1..])),
        None => (unsigned, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let exponent_ok = exponent.is_none_or(|exponent| digits(exponent.strip_prefix(['-', '+']).unwrap_or(exponent)));
    if !digits(whole) || !fraction.is_none_or(digits) || !exponent_ok {
        return Err(invalid(column, format_args!("`{text}` is not a decimal number")));
    }
    Ok(text.strip_prefix('+').unwrap_or(&text).to_owned())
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

/// `0x` + an even number of hex digits.
fn hex_digits(text: &str) -> Option<&str> {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    (digits.len() % 2 == 0 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(digits)
}

fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, length)| group.len() == length && group.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn small(text: &str, digits: usize) -> Option<u32> {
    (text.len() == digits && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// `YYYY-MM-DD` (four-digit year) as days since the epoch.
fn parse_date(text: &str) -> Option<i64> {
    let mut parts = text.splitn(3, '-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    let (year, month, day) = (i64::from(small(year, 4)?), small(month, 2)?, small(day, 2)?);
    ((1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month)).then(|| days_from_civil(year, month, day))
}

/// `HH:MM:SS[.fraction]` as nanoseconds since midnight, and how many fraction digits it had.
fn parse_time(text: &str) -> Option<(i64, usize)> {
    let (clock, fraction) = match text.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (text, None),
    };
    let mut parts = clock.splitn(3, ':');
    let (hours, minutes, seconds) = (small(parts.next()?, 2)?, small(parts.next()?, 2)?, small(parts.next()?, 2)?);
    if hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    let (nanos, digits) = match fraction {
        None => (0, 0),
        Some(fraction) => {
            if fraction.is_empty() || fraction.len() > 9 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            (fraction.parse::<i64>().ok()? * 10_i64.pow(9 - fraction.len() as u32), fraction.len())
        }
    };
    Some((((i64::from(hours) * 60 + i64::from(minutes)) * 60 + i64::from(seconds)) * 1_000_000_000 + nanos, digits))
}

/// The offset in seconds a zone text names: `Z`, `UTC`, `GMT`, `+HH:MM`, `+HHMM`, `+HH`.
fn zone_offset(text: &str) -> Option<i64> {
    match text {
        "" | "Z" | "z" | "UTC" | "GMT" => return Some(0),
        _ => {}
    }
    let (sign, rest) = match text.as_bytes().first()? {
        b'+' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => return None,
    };
    let (hours, minutes) = match rest.split_once(':') {
        Some((hours, minutes)) => (small(hours, 2)?, small(minutes, 2)?),
        // `get`, not a slice: a byte index inside a multi-byte character is not a boundary.
        None if rest.len() == 4 => (small(rest.get(..2)?, 2)?, small(rest.get(2..)?, 2)?),
        None => (small(rest, 2)?, 0),
    };
    (hours <= 18 && minutes <= 59).then(|| sign * (i64::from(hours) * 3600 + i64::from(minutes) * 60))
}

/// A timestamp text as milliseconds since the epoch: `YYYY-MM-DD[T| ]HH:MM:SS[.fraction][zone]`,
/// or a date alone (midnight). More than three fraction digits are fine when the rest are zeros.
fn parse_timestamp(column: &str, text: &str) -> Result<i64, BackendError> {
    let text = text.trim();
    let shape = "expected YYYY-MM-DD HH:MM:SS[.fraction][Z|+HH:MM]";
    let fail = || invalid(column, format_args!("`{text}` is not a date and time ({shape})"));
    let (date, rest) = match text.as_bytes().get(10) {
        Some(b' ' | b'T') => (&text[..10], &text[11..]),
        None => (text, ""),
        Some(_) => return Err(fail()),
    };
    let days = parse_date(date).ok_or_else(fail)?;
    if rest.is_empty() {
        return Ok(days * 86_400_000);
    }
    let clock_length = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_digit() || matches!(byte, b':' | b'.'))
        .count();
    let (clock, zone) = (&rest[..clock_length], rest[clock_length..].trim());
    let (nanos, digits) = parse_time(clock).ok_or_else(fail)?;
    if nanos % 1_000_000 != 0 {
        return Err(invalid(
            column,
            format_args!("`{text}` has more fraction digits than a timestamp keeps (milliseconds, {digits} given)"),
        ));
    }
    let offset = zone_offset(zone).ok_or_else(|| {
        invalid(column, format_args!("the zone `{zone}` is not UTC, Z or a +HH:MM offset"))
    })?;
    Ok(days * 86_400_000 + nanos / 1_000_000 - offset * 1000)
}

/// The CQL of `value` for column `column` of type `ty`. A `null` is `null` (the caller decides
/// whether a null may be written or must be left out).
pub(crate) fn bind(column: &str, ty: &Ty, value: &Value, role: Role) -> Result<String, BackendError> {
    if !ty.is_editable() {
        return Err(not_editable(column, ty));
    }
    if value.is_null() {
        return if role == Role::Key {
            Err(invalid(column, "a key column is never null"))
        } else {
            Ok("null".into())
        };
    }
    match ty {
        Ty::Boolean => match value {
            Value::Bool(flag) => Ok(flag.to_string()),
            Value::String(text) if text.eq_ignore_ascii_case("true") => Ok("true".into()),
            Value::String(text) if text.eq_ignore_ascii_case("false") => Ok("false".into()),
            other => Err(invalid(column, format_args!("expected true or false, got {}", kind(other)))),
        },
        Ty::TinyInt => Ok(integer(column, value, i128::from(i8::MIN), i128::from(i8::MAX))?.to_string()),
        Ty::SmallInt => Ok(integer(column, value, i128::from(i16::MIN), i128::from(i16::MAX))?.to_string()),
        Ty::Int => Ok(integer(column, value, i128::from(i32::MIN), i128::from(i32::MAX))?.to_string()),
        Ty::BigInt => Ok(integer(column, value, i128::from(i64::MIN), i128::from(i64::MAX))?.to_string()),
        Ty::Varint => {
            let text = number_text(column, value)?;
            let digits = text.strip_prefix(['-', '+']).unwrap_or(&text);
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid(column, "expected a whole number"));
            }
            Ok(text.strip_prefix('+').unwrap_or(&text).to_owned())
        }
        Ty::Float => float(column, value, true),
        Ty::Double => float(column, value, false),
        Ty::Decimal => decimal(column, value),
        Ty::Text => Ok(string_literal(&text_of(value).unwrap_or_default())),
        Ty::Ascii => {
            let text = text_of(value).unwrap_or_default();
            if !text.is_ascii() {
                return Err(invalid(column, "an ascii column takes ASCII characters only"));
            }
            Ok(string_literal(&text))
        }
        Ty::Blob => match value {
            Value::String(text) => match hex_digits(text) {
                Some(digits) => Ok(format!("0x{digits}")),
                None => Err(invalid(column, "binary is written as 0x followed by an even number of hex digits")),
            },
            other => Err(invalid(column, format_args!("expected 0x and hex digits, got {}", kind(other)))),
        },
        Ty::Uuid | Ty::Timeuuid => match value {
            Value::String(text) if is_uuid(text.trim()) => {
                let text = text.trim().to_ascii_lowercase();
                if *ty == Ty::Timeuuid && text.as_bytes()[14] != b'1' {
                    return Err(invalid(column, "a timeuuid is a version 1 UUID"));
                }
                Ok(text)
            }
            _ => Err(invalid(column, "expected a UUID as 8-4-4-4-12 hex digits")),
        },
        Ty::Inet => match value {
            Value::String(text) => text
                .trim()
                .parse::<std::net::IpAddr>()
                .map(|address| string_literal(&address.to_string()))
                .map_err(|_| invalid(column, "expected an IPv4 or IPv6 address")),
            _ => Err(invalid(column, "expected an IPv4 or IPv6 address")),
        },
        Ty::Date => match value {
            Value::String(text) if parse_date(text.trim()).is_some() => Ok(string_literal(text.trim())),
            _ => Err(invalid(column, "expected a date as YYYY-MM-DD")),
        },
        Ty::Time => match value {
            Value::String(text) if parse_time(text.trim()).is_some() => Ok(string_literal(text.trim())),
            _ => Err(invalid(column, "expected a time as HH:MM:SS[.fraction] (up to nine fraction digits)")),
        },
        Ty::Timestamp => match value {
            Value::String(text) => Ok(parse_timestamp(column, text)?.to_string()),
            other => Err(invalid(column, format_args!("expected a date and time as text, got {}", kind(other)))),
        },
        Ty::Counter | Ty::Duration | Ty::Other(_) => Err(not_editable(column, ty)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok(ty: &str, value: Value) -> String {
        bind("c", &Ty::parse(ty), &value, Role::Write).unwrap_or_else(|error| panic!("{ty} {value}: {}", error.message))
    }

    fn refused(ty: &str, value: Value) -> (String, String) {
        let error = bind("c", &Ty::parse(ty), &value, Role::Write).err().unwrap_or_else(|| panic!("{ty} {value} was accepted"));
        (error.code.unwrap().into_owned(), error.message)
    }

    #[test]
    fn integers_are_exact_and_in_range() {
        assert_eq!(ok("tinyint", json!(-128)), "-128");
        assert_eq!(ok("smallint", json!("32767")), "32767");
        assert_eq!(ok("int", json!(2_147_483_647)), "2147483647");
        assert_eq!(ok("bigint", json!("-9223372036854775808")), "-9223372036854775808");
        assert_eq!(ok("bigint", json!(9_223_372_036_854_775_807_i64)), "9223372036854775807");
        for (ty, value) in [("tinyint", json!(128)), ("int", json!("2147483648")), ("bigint", json!("9223372036854775808")), ("int", json!(1.5)), ("int", json!("1e3")), ("int", json!(""))] {
            assert_eq!(refused(ty, value).0, "mutation.invalid_value", "{ty}");
        }
        // A varint has no limit: its digits are the value.
        let big = "123456789012345678901234567890123456789012345678901234567890";
        assert_eq!(ok("varint", json!(big)), big);
        assert_eq!(ok("varint", json!("+5")), "5");
        assert_eq!(refused("varint", json!("1.5")).0, "mutation.invalid_value");
    }

    #[test]
    fn floats_and_decimals_keep_their_digits() {
        assert_eq!(ok("double", json!(1.5)), "1.5e0");
        assert_eq!(ok("double", json!("0.1")), "1e-1");
        assert_eq!(ok("float", json!("0.1")), "1e-1");
        assert_eq!(ok("float", json!("3.4028235e38")), "3.4028235e38");
        assert_eq!(ok("double", json!("NaN")), "NaN");
        assert_eq!(ok("double", json!("-Infinity")), "-Infinity");
        assert_eq!(ok("float", json!("inf")), "Infinity");
        assert_eq!(refused("float", json!("1e39")).0, "mutation.invalid_value");
        assert_eq!(refused("double", json!("abc")).0, "mutation.invalid_value");
        assert_eq!(ok("decimal", json!("12.50")), "12.50");
        assert_eq!(ok("decimal", json!("-0.000000000000000000000000000001")), "-0.000000000000000000000000000001");
        assert_eq!(ok("decimal", json!("+1E+3")), "1E+3");
        assert_eq!(ok("decimal", json!(12)), "12");
        assert_eq!(ok("decimal", json!(1.25)), "1.25");
        for text in ["", ".5", "5.", "1e", "1,5", "0x10", "1 2", "--1"] {
            assert_eq!(refused("decimal", json!(text)).0, "mutation.invalid_value", "{text:?}");
        }
        // A JSON float of 17 digits is already rounded: it is refused, not guessed.
        assert!(refused("decimal", json!(0.12345678901234567)).1.contains("as text"));
    }

    #[test]
    fn text_is_quoted_and_ascii_is_checked() {
        assert_eq!(ok("text", json!("it's")), "'it''s'");
        assert_eq!(ok("text", json!("a\\b\n")), "'a\\b\n'");
        assert_eq!(ok("text", json!(5)), "'5'");
        assert_eq!(ok("text", json!({"a": 1})), "'{\"a\":1}'");
        assert_eq!(ok("ascii", json!("plain")), "'plain'");
        assert_eq!(refused("ascii", json!("h\u{e9}")).0, "mutation.invalid_value");
        assert_eq!(ok("boolean", json!(true)), "true");
        assert_eq!(ok("boolean", json!("FALSE")), "false");
        assert_eq!(refused("boolean", json!(1)).0, "mutation.invalid_value");
    }

    #[test]
    fn blobs_uuids_and_addresses_are_validated() {
        assert_eq!(ok("blob", json!("0xDEADbeef")), "0xDEADbeef");
        assert_eq!(ok("blob", json!("0x")), "0x");
        for text in ["DEADBEEF", "0xabc", "0xzz", "X'AB'"] {
            assert_eq!(refused("blob", json!(text)).0, "mutation.invalid_value", "{text}");
        }
        assert_eq!(ok("uuid", json!("12151FD2-7586-11E9-8F9E-2A86E4085A59")), "12151fd2-7586-11e9-8f9e-2a86e4085a59");
        assert_eq!(ok("timeuuid", json!("12151fd2-7586-11e9-8f9e-2a86e4085a59")), "12151fd2-7586-11e9-8f9e-2a86e4085a59");
        assert!(refused("timeuuid", json!("12151fd2-7586-41e9-8f9e-2a86e4085a59")).1.contains("version 1"));
        assert_eq!(refused("uuid", json!("12151fd2758611e98f9e2a86e4085a59")).0, "mutation.invalid_value");
        assert_eq!(ok("inet", json!("2001:0db8:0:0:0:0:0:1")), "'2001:db8::1'");
        assert_eq!(ok("inet", json!("10.0.0.1")), "'10.0.0.1'");
        assert_eq!(refused("inet", json!("10.0.0.256")).0, "mutation.invalid_value");
        assert_eq!(refused("inet", json!("x'); DROP TABLE t; --")).0, "mutation.invalid_value");
    }

    #[test]
    fn dates_times_and_timestamps_are_calendar_checked() {
        assert_eq!(ok("date", json!("2024-02-29")), "'2024-02-29'");
        assert_eq!(refused("date", json!("2023-02-29")).0, "mutation.invalid_value");
        assert_eq!(refused("date", json!("2024-13-01")).0, "mutation.invalid_value");
        assert_eq!(refused("date", json!("24-1-1")).0, "mutation.invalid_value");
        assert_eq!(ok("time", json!("23:59:59.123456789")), "'23:59:59.123456789'");
        assert_eq!(ok("time", json!("00:00:00")), "'00:00:00'");
        assert_eq!(refused("time", json!("24:00:00")).0, "mutation.invalid_value");
        assert_eq!(refused("time", json!("12:00:00.1234567890")).0, "mutation.invalid_value");
        assert_eq!(ok("timestamp", json!("1970-01-01T00:00:00")), "0");
        assert_eq!(ok("timestamp", json!("2024-02-29T23:59:59.123")), "1709251199123");
        assert_eq!(ok("timestamp", json!("2024-02-29 23:59:59.123Z")), "1709251199123");
        assert_eq!(ok("timestamp", json!("2024-03-01 00:59:59.123 +01:00")), "1709251199123");
        assert_eq!(ok("timestamp", json!("2024-02-29 23:59:59.123000 UTC")), "1709251199123");
        assert_eq!(ok("timestamp", json!("1969-12-31T23:59:59.999")), "-1");
        assert_eq!(ok("timestamp", json!("2024-02-29")), "1709164800000");
        assert_eq!(refused("timestamp", json!("2024-02-29T23:59:59.1234")).0, "mutation.invalid_value");
        assert_eq!(refused("timestamp", json!("2024-02-29T23:59:59 Europe/Vienna")).0, "mutation.invalid_value");
        assert_eq!(refused("timestamp", json!("yesterday")).0, "mutation.invalid_value");
        assert_eq!(refused("timestamp", json!(5)).0, "mutation.invalid_value");
    }

    #[test]
    fn a_zone_with_a_multi_byte_character_is_refused_not_a_panic() {
        // Byte 2 of the zone text falls inside the character: a slice there would panic.
        for zone in ["+a\u{e9}1", "+\u{e9}12", "-1\u{e9}1", "+\u{e9}\u{e9}", "+12\u{e9}", "+\u{1F600}"] {
            let text = format!("2024-01-01T00:00:00{zone}");
            assert_eq!(refused("timestamp", json!(text)).0, "mutation.invalid_value", "{zone}");
        }
        assert_eq!(ok("timestamp", json!("2024-01-01T00:00:00+0100")), "1704063600000");
    }

    #[test]
    fn read_only_types_and_null_keys_are_refused() {
        for ty in ["counter", "duration", "list<int>", "map<text, int>", "tuple<int, text>", "address", "vector<float, 3>"] {
            assert_eq!(refused(ty, json!("x")).0, "mutation.value_not_editable", "{ty}");
            assert_eq!(refused(ty, Value::Null).0, "mutation.value_not_editable", "{ty}");
        }
        assert_eq!(ok("int", Value::Null), "null");
        let error = bind("c", &Ty::Int, &Value::Null, Role::Key).err().unwrap();
        assert_eq!(error.code.as_deref(), Some("mutation.invalid_value"));
        assert!(error.message.contains("never null"));
    }
}
