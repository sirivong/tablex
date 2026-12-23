//! DynamoDB's attribute values (`{"S": ..}`, `{"N": ..}` ...), their text, and back.
//!
//! | DynamoDB          | label          | a cell shows                        |
//! |-------------------|----------------|-------------------------------------|
//! | `S`               | `string`       | the text                            |
//! | `N`               | `decimal`      | the server's digits, never an `f64` |
//! | `B`               | `binary`       | `0x` + hex                          |
//! | `BOOL`            | `boolean`      | `true` / `false`                    |
//! | `NULL`            | `null`         | NULL                                |
//! | `M`, `L`          | `map`, `list`  | JSON text                           |
//! | `SS`, `NS`, `BS`  | `set<...>`     | a JSON array                        |
//!
//! An edit writes back the attribute's own type. JSON text cannot say that a value inside a map or a
//! list is binary or a set, so such a map or list is not edited as text.
//!
//! The members of a map and the elements of a set have no order, and two reads may send them in two:
//! their text is in name order, so that the same value is always the same text (an edit compares what
//! was shown with what is there).

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::value::RawValue;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Attribute name to attribute value, as the API sends them.
pub(crate) type Item = Map<String, Value>;

/// DynamoDB's own limit of maps and lists inside each other.
const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tag {
    S,
    N,
    B,
    Bool,
    Null,
    M,
    L,
    Ss,
    Ns,
    Bs,
}

impl Tag {
    /// The member name of the API (`AttributeType` of a key, too).
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::S => "S",
            Self::N => "N",
            Self::B => "B",
            Self::Bool => "BOOL",
            Self::Null => "NULL",
            Self::M => "M",
            Self::L => "L",
            Self::Ss => "SS",
            Self::Ns => "NS",
            Self::Bs => "BS",
        }
    }

    pub(crate) fn of(code: &str) -> Option<Self> {
        [Self::S, Self::N, Self::B, Self::Bool, Self::Null, Self::M, Self::L, Self::Ss, Self::Ns, Self::Bs]
            .into_iter()
            .find(|tag| tag.code() == code)
    }

    /// The type a column label names; `None` for `null` and `mixed`, which name no one type.
    pub(crate) fn of_label(label: &str) -> Option<Option<Self>> {
        if matches!(label, "null" | "mixed") {
            return Some(None);
        }
        [Self::S, Self::N, Self::B, Self::Bool, Self::M, Self::L, Self::Ss, Self::Ns, Self::Bs]
            .into_iter()
            .find(|tag| tag.label() == label)
            .map(Some)
    }

    /// The type name a column carries. `decimal` is what the app keeps as exact text.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::S => "string",
            Self::N => "decimal",
            Self::B => "binary",
            Self::Bool => "boolean",
            Self::Null => "null",
            Self::M => "map",
            Self::L => "list",
            Self::Ss => "set<string>",
            Self::Ns => "set<decimal>",
            Self::Bs => "set<binary>",
        }
    }
}

/// The type and the content of one attribute value.
pub(crate) fn parts(value: &Value) -> Option<(Tag, &Value)> {
    let (code, content) = value.as_object()?.iter().next()?;
    Some((Tag::of(code)?, content))
}

/// The label of a column whose present values are `values`: NULL does not make a column mixed, and a
/// column of nothing but NULLs is `null`. `None` without a value.
pub(crate) fn column_label<'a>(values: impl Iterator<Item = &'a Value>) -> Option<&'static str> {
    let mut label = None;
    for (tag, _) in values.filter_map(parts) {
        match label {
            None | Some("null") => label = Some(tag.label()),
            Some(_) if tag == Tag::Null => {}
            Some(seen) if seen == tag.label() => {}
            Some(_) => return Some("mixed"),
        }
    }
    label
}

/// Base64 (the wire form of binary) as `0x` + hex.
pub(crate) fn hex_of(base64: &str) -> String {
    let Ok(bytes) = BASE64.decode(base64) else {
        return base64.to_owned();
    };
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// `0x` + hex digits as the base64 of the wire.
pub(crate) fn base64_of_hex(text: &str) -> Option<String> {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    if digits.len() % 2 != 0 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes: Vec<u8> = (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&digits[at..at + 2], 16))
        .collect::<Result<_, _>>()
        .ok()?;
    Some(BASE64.encode(bytes))
}

/// The text of a cell; `None` for a NULL.
pub(crate) fn text(value: &Value) -> Option<Cow<'_, str>> {
    let (tag, content) = parts(value)?;
    Some(match (tag, content) {
        (Tag::Null, _) => return None,
        (Tag::S | Tag::N, Value::String(text)) => Cow::Borrowed(text),
        (Tag::B, Value::String(base64)) => Cow::Owned(hex_of(base64)),
        (Tag::Bool, Value::Bool(flag)) => Cow::Borrowed(if *flag { "true" } else { "false" }),
        _ => {
            let mut out = String::new();
            write_json(value, &mut out);
            Cow::Owned(out)
        }
    })
}

fn quoted(text: &str, out: &mut String) {
    out.push_str(&Value::from(text).to_string());
}

/// Whether `text` is a JSON number as it is (no conversion, so no digit is lost).
fn is_json_number(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit() || c == '-') && serde_json::from_str::<&RawValue>(text).is_ok()
}

fn list<'a, T: 'a>(items: impl IntoIterator<Item = &'a T>, out: &mut String, mut write: impl FnMut(&'a T, &mut String)) {
    out.push('[');
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        write(item, out);
    }
    out.push(']');
}

/// `value` as plain JSON, numbers with all their digits.
pub(crate) fn write_json(value: &Value, out: &mut String) {
    let Some((tag, content)) = parts(value) else {
        out.push_str("null");
        return;
    };
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let number = |value: &Value, out: &mut String| {
        let digits = value.as_str().unwrap_or_default();
        if is_json_number(digits) {
            out.push_str(digits);
        } else {
            quoted(digits, out);
        }
    };
    let elements = content.as_array().map(Vec::as_slice).unwrap_or_default();
    match tag {
        Tag::S => quoted(&text(content), out),
        Tag::N => number(content, out),
        Tag::B => quoted(&hex_of(&text(content)), out),
        Tag::Bool => out.push_str(if content.as_bool() == Some(true) { "true" } else { "false" }),
        Tag::Null => out.push_str("null"),
        Tag::M => {
            out.push('{');
            let members: BTreeMap<&String, &Value> = content.as_object().into_iter().flatten().collect();
            for (index, (name, member)) in members.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                quoted(name, out);
                out.push(':');
                write_json(member, out);
            }
            out.push('}');
        }
        Tag::L => list(elements, out, write_json),
        Tag::Ss | Tag::Ns | Tag::Bs => {
            let mut members: Vec<&Value> = elements.iter().collect();
            members.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            match tag {
                Tag::Ss => list(members.iter().copied(), out, |element, out| quoted(&text(element), out)),
                Tag::Ns => list(members.iter().copied(), out, number),
                _ => list(members.iter().copied(), out, |element, out| quoted(&hex_of(&text(element)), out)),
            }
        }
    }
}

/// Whether a map or list holds, at any depth, a value that plain JSON cannot name.
pub(crate) fn nests_typed(value: &Value) -> bool {
    let inner = |member: &Value| matches!(parts(member), Some((Tag::B | Tag::Ss | Tag::Ns | Tag::Bs, _))) || nests_typed(member);
    match parts(value) {
        Some((Tag::M, Value::Object(map))) => map.values().any(inner),
        Some((Tag::L, Value::Array(list))) => list.iter().any(inner),
        _ => false,
    }
}

/// A number as DynamoDB takes it: a sign, digits with an optional point, an optional exponent. The
/// range and the 38 digits of precision are the server's to check.
pub(crate) fn number(text: &str) -> Option<&str> {
    let text = text.trim();
    let text = text.strip_prefix('+').unwrap_or(text);
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent.strip_prefix(['+', '-']).unwrap_or(exponent))),
        None => (unsigned, None),
    };
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let valid = digits(whole)
        && digits(fraction)
        && !(whole.is_empty() && fraction.is_empty())
        && exponent.is_none_or(|exponent| !exponent.is_empty() && digits(exponent));
    valid.then_some(text)
}

/// A number's value: whether it is negative, its significant digits and the power of ten of the last one.
fn decimal(text: &str) -> Option<(bool, String, i64)> {
    let text = number(text)?;
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(unsigned) => (true, unsigned),
        None => (false, text),
    };
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0').trim_end_matches('0');
    if significant.is_empty() {
        return Some((false, String::new(), 0));
    }
    let zeros = digits.len() - digits.trim_end_matches('0').len();
    let power = exponent.checked_sub(fraction.len() as i64)?.checked_add(zeros as i64)?;
    Some((negative, significant.to_owned(), power))
}

/// Whether two attribute values are one: numbers by their value (`1.0` is `1`), the rest as they are.
fn same(a: &Value, b: &Value) -> bool {
    match (parts(a), parts(b)) {
        (Some((Tag::N, x)), Some((Tag::N, y))) => match (x.as_str().and_then(decimal), y.as_str().and_then(decimal)) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
        _ => a == b,
    }
}

/// Whether `item` is the one of `key`.
pub(crate) fn has_key(item: &Item, key: &Item) -> bool {
    key.iter().all(|(name, value)| item.get(name).is_some_and(|held| same(held, value)))
}

/// The type a JSON value stands for when nothing else says one.
fn infer(value: &Value, depth: usize) -> Result<Value, String> {
    if depth > MAX_DEPTH {
        return Err("maps and lists are nested more than 32 deep".into());
    }
    Ok(match value {
        Value::Null => json!({"NULL": true}),
        Value::Bool(flag) => json!({ "BOOL": flag }),
        Value::Number(number) => json!({"N": number.to_string()}),
        Value::String(text) => json!({ "S": text }),
        Value::Array(list) => {
            let list = list.iter().map(|value| infer(value, depth + 1)).collect::<Result<Vec<_>, _>>()?;
            json!({ "L": list })
        }
        Value::Object(map) => {
            let map = map
                .iter()
                .map(|(name, value)| Ok((name.clone(), infer(value, depth + 1)?)))
                .collect::<Result<Item, String>>()?;
            json!({ "M": map })
        }
    })
}

/// JSON text as an attribute value, each number with the digits typed.
fn from_text(text: &str, depth: usize) -> Result<Value, String> {
    if depth > MAX_DEPTH {
        return Err("maps and lists are nested more than 32 deep".into());
    }
    let text = text.trim();
    let not_json = |error: serde_json::Error| format!("not JSON: {error}");
    Ok(match text.as_bytes().first() {
        Some(b'{') => {
            let members: BTreeMap<String, &RawValue> = serde_json::from_str(text).map_err(not_json)?;
            let map = members
                .into_iter()
                .map(|(name, value)| Ok((name, from_text(value.get(), depth + 1)?)))
                .collect::<Result<Item, String>>()?;
            json!({ "M": map })
        }
        Some(b'[') => {
            let elements: Vec<&RawValue> = serde_json::from_str(text).map_err(not_json)?;
            let list = elements
                .into_iter()
                .map(|value| from_text(value.get(), depth + 1))
                .collect::<Result<Vec<_>, _>>()?;
            json!({ "L": list })
        }
        Some(b'"') => json!({"S": serde_json::from_str::<String>(text).map_err(not_json)?}),
        _ => match text {
            "true" => json!({"BOOL": true}),
            "false" => json!({"BOOL": false}),
            "null" => json!({"NULL": true}),
            _ if is_json_number(text) => json!({ "N": text }),
            _ => return Err("not a JSON value".into()),
        },
    })
}

/// The attribute value of `value` (a cell, an insert value or a key of a mutation) for an attribute of
/// type `tag`; `None` when nothing says what the attribute is.
pub(crate) fn from_json(value: &Value, tag: Option<Tag>) -> Result<Value, String> {
    let tag = match tag {
        Some(tag) if !value.is_null() && tag != Tag::Null => tag,
        _ => return infer(value, 0),
    };
    let wrong = |what: &str| format!("a {} attribute takes {what}", tag.label());
    Ok(match tag {
        Tag::S => match value {
            Value::String(text) => json!({ "S": text }),
            other => json!({"S": other.to_string()}),
        },
        Tag::N => {
            let digits = match value {
                Value::String(text) => number(text).map(str::to_owned),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            };
            json!({"N": digits.ok_or_else(|| wrong("a number"))?})
        }
        Tag::B => {
            let base64 = value.as_str().and_then(base64_of_hex);
            json!({"B": base64.ok_or_else(|| wrong("0x and an even number of hex digits"))?})
        }
        Tag::Bool => match value {
            Value::Bool(flag) => json!({ "BOOL": flag }),
            Value::String(text) if text.eq_ignore_ascii_case("true") => json!({"BOOL": true}),
            Value::String(text) if text.eq_ignore_ascii_case("false") => json!({"BOOL": false}),
            _ => return Err(wrong("true or false")),
        },
        Tag::M | Tag::L | Tag::Ss | Tag::Ns | Tag::Bs => {
            let parsed = match value {
                Value::String(text) => from_text(text, 0)?,
                other => infer(other, 0)?,
            };
            let what = if tag == Tag::M { "a JSON object" } else { "a JSON array" };
            let fits = |kind: Tag| parts(&parsed).is_some_and(|(found, _)| found == kind);
            match tag {
                Tag::M if fits(Tag::M) => parsed,
                Tag::L if fits(Tag::L) => parsed,
                Tag::M | Tag::L => return Err(wrong(what)),
                // A set stays a set of its own type.
                _ => {
                    let elements = parts(&parsed)
                        .filter(|(kind, _)| *kind == Tag::L)
                        .and_then(|(_, content)| content.as_array())
                        .ok_or_else(|| wrong(what))?;
                    let element = |value: &Value| -> Option<String> {
                        let (kind, content) = parts(value)?;
                        let content = content.as_str()?;
                        match (tag, kind) {
                            (Tag::Ss, Tag::S) => Some(content.to_owned()),
                            (Tag::Ns, Tag::N | Tag::S) => number(content).map(str::to_owned),
                            (Tag::Bs, Tag::S) => base64_of_hex(content),
                            _ => None,
                        }
                    };
                    let members = elements
                        .iter()
                        .map(element)
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| wrong("an array of its own type (binary as \"0x..\")"))?;
                    let mut set = Map::new();
                    set.insert(tag.code().to_owned(), json!(members));
                    Value::Object(set)
                }
            }
        }
        Tag::Null => unreachable!("handled above"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_keep_every_digit_in_cells_maps_and_back() {
        let big = "12345678901234567890123456789012345678";
        let value = json!({"M": {"a": {"N": big}, "b": {"L": [{"N": "0.1000000000000000000001"}, {"N": "1E+125"}]}}});
        let shown = text(&value).unwrap().into_owned();
        assert_eq!(shown, format!(r#"{{"a":{big},"b":[0.1000000000000000000001,1E+125]}}"#));
        assert_eq!(from_json(&json!(shown), Some(Tag::M)).unwrap(), value);
        assert_eq!(text(&json!({"N": big})).unwrap(), big);
        assert_eq!(from_json(&json!(big), Some(Tag::N)).unwrap(), json!({ "N": big }));
        assert_eq!(from_json(&json!(7), Some(Tag::N)).unwrap(), json!({"N": "7"}));
    }

    #[test]
    fn what_is_and_is_not_a_number() {
        for (text, kept) in [(" 1 ", "1"), ("+2", "2"), ("-0.5", "-0.5"), (".5", ".5"), ("5.", "5."), ("1e-130", "1e-130")] {
            assert_eq!(number(text), Some(kept), "{text}");
        }
        for text in ["", "-", ".", "1e", "e1", "0x1", "NaN", "Infinity", "1_000", "1 2", "--1", "1.2.3"] {
            assert_eq!(number(text), None, "{text}");
        }
    }

    #[test]
    fn a_set_stays_a_set_of_its_type() {
        let strings = json!({"SS": ["a", "b"]});
        assert_eq!(text(&strings).unwrap(), r#"["a","b"]"#);
        assert_eq!(from_json(&json!(r#"["c"]"#), Some(Tag::Ss)).unwrap(), json!({"SS": ["c"]}));
        assert_eq!(from_json(&json!("[1, 2.50]"), Some(Tag::Ns)).unwrap(), json!({"NS": ["1", "2.50"]}));
        assert_eq!(from_json(&json!(r#"["0x0aff"]"#), Some(Tag::Bs)).unwrap(), json!({"BS": ["Cv8="]}));
        assert_eq!(text(&json!({"BS": ["Cv8="]})).unwrap(), r#"["0x0aff"]"#);
        assert!(from_json(&json!("[1]"), Some(Tag::Ss)).is_err());
        assert!(from_json(&json!(r#"{"a":1}"#), Some(Tag::Ss)).is_err());
        assert!(from_json(&json!("a"), Some(Tag::Ss)).is_err());
        // And a list never becomes one.
        assert_eq!(from_json(&json!(r#"["a"]"#), Some(Tag::L)).unwrap(), json!({"L": [{"S": "a"}]}));
    }

    #[test]
    fn the_same_map_or_set_is_the_same_text_whatever_its_order() {
        let one = json!({"M": {"b": {"SS": ["y", "x"]}, "a": {"NS": ["2", "10"]}}});
        let other = json!({"M": {"a": {"NS": ["10", "2"]}, "b": {"SS": ["x", "y"]}}});
        assert_eq!(text(&one), text(&other));
        assert_eq!(text(&one).unwrap(), r#"{"a":[10,2],"b":["x","y"]}"#);
    }

    #[test]
    fn number_keys_are_one_by_value() {
        let key = |text: &str| Item::from_iter([("n".to_owned(), json!({ "N": text }))]);
        for (a, b) in [("1", "1.0"), ("10", "1e1"), ("0.10", ".1"), ("-0", "0"), ("120", "1.2E+2"), ("001", "1")] {
            assert!(has_key(&key(a), &key(b)), "{a} {b}");
        }
        for (a, b) in [("1", "-1"), ("1", "10"), ("1.5", "15"), ("12345678901234567890123456789012345678", "12345678901234567890123456789012345679")] {
            assert!(!has_key(&key(a), &key(b)), "{a} {b}");
        }
        // Text is text.
        let text = |text: &str| Item::from_iter([("n".to_owned(), json!({ "S": text }))]);
        assert!(!has_key(&text("1"), &text("1.0")));
    }

    #[test]
    fn a_column_label_names_its_type() {
        for tag in [Tag::S, Tag::N, Tag::B, Tag::Bool, Tag::M, Tag::L, Tag::Ss, Tag::Ns, Tag::Bs] {
            assert_eq!(Tag::of_label(tag.label()), Some(Some(tag)));
        }
        assert_eq!((Tag::of_label("null"), Tag::of_label("mixed"), Tag::of_label("number")), (Some(None), Some(None), None));
    }

    #[test]
    fn binary_booleans_and_null() {
        assert_eq!(text(&json!({"B": "Cv8="})).unwrap(), "0x0aff");
        assert_eq!(from_json(&json!("0x0AFF"), Some(Tag::B)).unwrap(), json!({"B": "Cv8="}));
        assert!(from_json(&json!("0aff"), Some(Tag::B)).is_err());
        assert_eq!(from_json(&json!("TRUE"), Some(Tag::Bool)).unwrap(), json!({"BOOL": true}));
        assert!(from_json(&json!("yes"), Some(Tag::Bool)).is_err());
        assert_eq!(text(&json!({"NULL": true})), None);
        assert_eq!(from_json(&Value::Null, Some(Tag::S)).unwrap(), json!({"NULL": true}));
        // A NULL attribute takes whatever it is given.
        assert_eq!(from_json(&json!("x"), Some(Tag::Null)).unwrap(), json!({"S": "x"}));
    }

    #[test]
    fn a_map_holding_binary_or_a_set_cannot_be_written_from_json() {
        assert!(!nests_typed(&json!({"M": {"a": {"S": "x"}, "b": {"L": [{"N": "1"}]}}})));
        assert!(nests_typed(&json!({"M": {"a": {"M": {"b": {"SS": ["x"]}}}}})));
        assert!(nests_typed(&json!({"L": [{"B": "Cv8="}]})));
        assert!(!nests_typed(&json!({"SS": ["x"]})));
    }

    #[test]
    fn deep_nesting_is_refused_not_overflowed() {
        let text = "[".repeat(100_000) + &"]".repeat(100_000);
        assert!(from_json(&json!(text), Some(Tag::L)).is_err());
    }

    #[test]
    fn a_column_is_labelled_by_its_values() {
        let label = |values: &[Value]| column_label(values.iter());
        assert_eq!(label(&[json!({"NULL": true}), json!({"N": "1"}), json!({"NULL": true})]), Some("decimal"));
        assert_eq!(label(&[json!({"N": "1"}), json!({"S": "a"})]), Some("mixed"));
        assert_eq!(label(&[json!({"NULL": true})]), Some("null"));
        assert_eq!(label(&[]), None);
    }
}
