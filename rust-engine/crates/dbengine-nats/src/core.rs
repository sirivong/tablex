//! Core NATS: `nats.request` (request/reply), and the subject check publishing shares.
//!
//! `payload` of `nats.request`: `subject`, `data` (text) or `data_base64`, `headers` (an object),
//! `timeout_ms` (default 5000, from 100 to 60 000). One row: `subject` (of the reply),
//! `headers`, `size`, `format`, `data` and `elapsed_ms`. No responder on the subject is
//! `query.no_responders`, silence for the timeout is `operation.timeout` (not retryable: a
//! service may have acted on it).

use crate::payload::{bytes_of, describe, header_map, headers_text};
use crate::table::{Kind, Table};
use crate::{bad_request, output, payload_of, text_of, NatsConn, PageSource};
use async_nats::client::RequestErrorKind;
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_MS: u64 = 5_000;

pub(crate) fn request_timeout(payload: &serde_json::Value) -> Duration {
    let millis = payload.get("timeout_ms").and_then(serde_json::Value::as_u64).unwrap_or(DEFAULT_TIMEOUT_MS);
    Duration::from_millis(millis.clamp(100, 60_000))
}

/// The subjects of the server's own APIs: JetStream (`$JS.API.STREAM.DELETE.orders` deletes a stream), the Key-Value and Object stores and
/// the system account. A message to one is a change the typed ones make with their own rules (and their approval), so a publish or a
/// request that names one is refused whatever it carries.
const RESERVED: [&str; 4] = ["$JS.", "$KV.", "$O.", "$SYS."];

/// The server's own prefix `subject` is under, if any.
pub(crate) fn reserved_prefix(subject: &str) -> Option<&'static str> {
    RESERVED.into_iter().find(|prefix| subject.starts_with(*prefix) || subject == prefix.trim_end_matches('.'))
}

/// A subject a message can be sent to: tokens separated by dots, no wildcards, no whitespace, not one of the server's own APIs.
pub(crate) fn publish_subject(subject: &str) -> Result<&str, BackendError> {
    let subject = subject.trim();
    if subject.is_empty() {
        return Err(bad_request("the subject is empty"));
    }
    if subject.contains(char::is_whitespace) || subject.starts_with('.') || subject.ends_with('.') || subject.contains("..") {
        return Err(bad_request(format!("`{subject}` is not a valid subject")));
    }
    if subject.split('.').any(|token| token == "*" || token == ">") {
        return Err(bad_request("a message is sent to one subject: wildcards (`*`, `>`) are for subscribing"));
    }
    if let Some(prefix) = reserved_prefix(subject) {
        return Err(bad_request(format!(
            "`{subject}` is one of the server's own subjects (`{prefix}…`): streams, buckets and stores are changed by their own changes, which are approved as what they are"
        )));
    }
    Ok(subject)
}

pub(crate) async fn request(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let payload = payload_of(request);
    let subject = publish_subject(text_of(payload, "subject").ok_or_else(|| bad_request("`subject` is missing"))?)?;
    let data = bytes_of(payload).map_err(bad_request)?;
    let timeout = request_timeout(payload);
    let mut outgoing = async_nats::Request::new().payload(data.into()).timeout(Some(timeout));
    if let Some(headers) = header_map(payload.get("headers")).map_err(bad_request)? {
        outgoing = outgoing.headers(headers);
    }
    let started = Instant::now();
    let reply = connection.client.send_request(subject.to_owned(), outgoing).await.map_err(|error| match error.kind() {
        RequestErrorKind::NoResponders => BackendError::with_code("query.no_responders", format!("nothing is listening on `{subject}` (no responders)")),
        // Not retryable: a service may have acted on the request and not answered.
        RequestErrorKind::TimedOut => BackendError::with_code("operation.timeout", format!("no reply from `{subject}` within {} ms; it may have been handled", timeout.as_millis())),
        _ => crate::js::request_error(&error, "request"),
    })?;
    let elapsed = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let (data, format) = describe(&reply.payload);
    let mut table = Table::new(&[
        ("subject", Kind::Text),
        ("headers", Kind::Text),
        ("size", Kind::Int),
        ("format", Kind::Text),
        ("data", Kind::Text),
        ("elapsed_ms", Kind::Int),
    ]);
    table.push(vec![
        reply.subject.to_string().into(),
        headers_text(reply.headers.as_ref()).into(),
        reply.payload.len().into(),
        format.into(),
        data.into(),
        elapsed.into(),
    ]);
    output(table, Some(1), false, PageSource::Plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_publish_subject_has_no_wildcards_or_gaps() {
        assert_eq!(publish_subject(" orders.new ").unwrap(), "orders.new");
        for bad in ["", "a b", ".a", "a.", "a..b", "a.*", "a.>", ">"] {
            assert!(publish_subject(bad).is_err(), "{bad:?}");
        }
        assert!(publish_subject("a*b").is_ok(), "a star inside a token is a literal");
        // The server's own APIs are not for a publish or a request, whatever they carry.
        for reserved in ["$JS.API.STREAM.DELETE.orders", "$JS.ACK.x", "$KV.cfg.k", "$O.files.M.x", "$SYS.REQ.SERVER.PING", "$JS"] {
            let error = publish_subject(reserved).unwrap_err();
            assert!(error.message.contains("own subjects"), "{reserved}: {}", error.message);
        }
        assert!(publish_subject("$custom.x").is_ok() && publish_subject("js.api").is_ok() && publish_subject("$js.api").is_ok());
    }

    #[test]
    fn the_request_timeout_is_clamped() {
        assert_eq!(request_timeout(&serde_json::json!({})), Duration::from_millis(5000));
        assert_eq!(request_timeout(&serde_json::json!({"timeout_ms": 1})), Duration::from_millis(100));
        assert_eq!(request_timeout(&serde_json::json!({"timeout_ms": 10_000_000})), Duration::from_secs(60));
    }
}
