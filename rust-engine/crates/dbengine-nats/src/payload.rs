//! How the bytes of a message are shown: JSON when they parse as an object or an array, text
//! when they are UTF-8, base64 otherwise. The grid holds the text exactly as it was sent, never a
//! reformatted copy: the detail panel pretty-prints.

use base64::Engine;

/// What `format` says of a payload.
pub(crate) const JSON: &str = "json";
pub(crate) const TEXT: &str = "text";
pub(crate) const BASE64: &str = "base64";

/// `bytes` cut to at most `max` bytes, not inside a UTF-8 character (a text keeps being a text).
pub(crate) fn cut(bytes: &[u8], max: usize) -> &[u8] {
    if bytes.len() <= max {
        return bytes;
    }
    let head = &bytes[..max];
    match std::str::from_utf8(head) {
        Err(error) if error.error_len().is_none() => &head[..error.valid_up_to()],
        _ => head,
    }
}

/// The payload as a cell and its format.
pub(crate) fn describe(bytes: &[u8]) -> (String, &'static str) {
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            let trimmed = text.trim_start();
            let json = (trimmed.starts_with('{') || trimmed.starts_with('['))
                && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok();
            (text.to_owned(), if json { JSON } else { TEXT })
        }
        Err(_) => (base64::engine::general_purpose::STANDARD.encode(bytes), BASE64),
    }
}

/// The bytes of a payload the app sends: `data` as text, or `data_base64` as bytes.
pub(crate) fn bytes_of(payload: &serde_json::Value) -> Result<Vec<u8>, String> {
    if let Some(encoded) = payload.get("data_base64").and_then(serde_json::Value::as_str) {
        return base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .map_err(|error| format!("`data_base64` is not base64: {error}"));
    }
    match payload.get("data") {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::String(text)) => Ok(text.clone().into_bytes()),
        Some(other) => Ok(other.to_string().into_bytes()),
    }
}

/// Headers as a JSON object text (`{"name":"value"}`, a name that repeats holds an array), sorted
/// by name; `None` when there are none.
pub(crate) fn headers_text(headers: Option<&async_nats::HeaderMap>) -> Option<String> {
    let headers = headers.filter(|headers| !headers.is_empty())?;
    let mut entries: Vec<(String, Vec<String>)> = headers
        .iter()
        .map(|(name, values)| (name.to_string(), values.iter().map(|value| value.as_str().to_owned()).collect()))
        .collect();
    entries.sort();
    let mut object = serde_json::Map::new();
    for (name, mut values) in entries {
        object.insert(
            name,
            if values.len() == 1 { serde_json::Value::String(values.remove(0)) } else { values.into_iter().map(serde_json::Value::String).collect() },
        );
    }
    Some(serde_json::Value::Object(object).to_string())
}

/// The headers a request names: an object of text values (or arrays of them).
pub(crate) fn header_map(value: Option<&serde_json::Value>) -> Result<Option<async_nats::HeaderMap>, String> {
    let Some(object) = value.and_then(serde_json::Value::as_object).filter(|object| !object.is_empty()) else {
        return Ok(None);
    };
    let mut map = async_nats::HeaderMap::new();
    for (name, value) in object {
        // What the client refuses it refuses by panicking: anything but visible ASCII, and `:`.
        if name.is_empty() || name.contains(|c: char| !c.is_ascii_graphic() || c == ':') {
            return Err(format!("`{name}` is not a header name"));
        }
        // On a stream's subject this header makes the server drop the messages before the new one: a purge, which has its own change.
        if name.eq_ignore_ascii_case("Nats-Rollup") {
            return Err("the `Nats-Rollup` header deletes the messages of a stream: use the purge change, which is approved as what it is".into());
        }
        // And the scheduled message does the same when it is produced (server 2.12+).
        if name.eq_ignore_ascii_case("Nats-Schedule-Rollup") {
            return Err("the `Nats-Schedule-Rollup` header deletes the messages of the schedule's target: use the purge change, which is approved as what it is".into());
        }
        let mut add = |value: &serde_json::Value| -> Result<(), String> {
            let text = match value {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            if text.contains(['\r', '\n']) {
                return Err(format!("the value of header `{name}` has a line break"));
            }
            map.append(name.as_str(), text.as_str());
            Ok(())
        };
        match value {
            serde_json::Value::Array(items) => items.iter().try_for_each(&mut add)?,
            other => add(other)?,
        }
    }
    Ok(Some(map))
}

/// A unix instant of the `time` crate as microseconds.
pub(crate) fn micros(time: time::OffsetDateTime) -> i64 {
    i64::try_from(time.unix_timestamp_nanos() / 1_000).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_objects_and_arrays_are_json_other_text_is_text_binary_is_base64() {
        assert_eq!(describe(br#"{"a":1}"#), (r#"{"a":1}"#.to_owned(), JSON));
        assert_eq!(describe(b"  [1,2]").1, JSON);
        assert_eq!(describe(b"123").1, TEXT);
        assert_eq!(describe(b"{not json").1, TEXT);
        assert_eq!(describe(b"hello").0, "hello");
        assert_eq!(describe(&[0xff, 0xfe, 0x00]), ("//4A".to_owned(), BASE64));
        assert_eq!(describe(b"").1, TEXT);
    }

    #[test]
    fn a_rollup_header_is_refused_whatever_its_case() {
        for name in ["Nats-Rollup", "nats-rollup", "NATS-ROLLUP", "Nats-Schedule-Rollup", "nats-schedule-rollup"] {
            let error = header_map(Some(&serde_json::json!({ name: "all" }))).unwrap_err();
            assert!(error.contains("purge"), "{name}: {error}");
        }
        assert!(header_map(Some(&serde_json::json!({"Nats-Msg-Id": "a", "X-Rollup": "1"}))).unwrap().is_some());
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        assert_eq!(cut(b"abc", 10), b"abc");
        assert_eq!(cut(b"abcdef", 4), b"abcd");
        let text = "aé".as_bytes(); // 61 c3 a9
        assert_eq!(cut(text, 2), b"a", "half of é is dropped");
        assert_eq!(cut(&[0xff, 0xfe, 0xfd], 2), [0xff, 0xfe], "binary is cut where it is");
    }

    #[test]
    fn a_request_payload_is_text_or_base64() {
        assert_eq!(bytes_of(&serde_json::json!({"data": "hi"})).unwrap(), b"hi");
        assert_eq!(bytes_of(&serde_json::json!({"data_base64": "//4A"})).unwrap(), [0xff, 0xfe, 0]);
        assert_eq!(bytes_of(&serde_json::json!({})).unwrap(), b"");
        assert_eq!(bytes_of(&serde_json::json!({"data": {"a": 1}})).unwrap(), br#"{"a":1}"#);
        assert!(bytes_of(&serde_json::json!({"data_base64": "!!"})).is_err());
    }

    #[test]
    fn headers_round_trip_and_repeat() {
        let map = header_map(Some(&serde_json::json!({"b": "2", "a": ["x", "y"]}))).unwrap().unwrap();
        assert_eq!(headers_text(Some(&map)).unwrap(), r#"{"a":["x","y"],"b":"2"}"#);
        assert!(headers_text(None).is_none());
        assert!(header_map(Some(&serde_json::json!({}))).unwrap().is_none());
        for name in ["", "a b", "a:b", "a\tb", "a\u{0}b", "a\u{7f}", "é", "X-\u{212a}"] {
            assert!(header_map(Some(&serde_json::json!({ name: "x" }))).is_err(), "{name:?}");
        }
        assert!(header_map(Some(&serde_json::json!({"a": "x\ny"}))).is_err());
    }
}
