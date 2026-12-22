//! The JetStream API: request/reply on `$JS.API.*` with JSON bodies. The typed client has the
//! same calls, but the server's own JSON is what the grid shows and what a configuration dialog
//! edits, so it is read and sent as it is.

use crate::NatsConn;
use async_nats::client::RequestErrorKind;
use engine_driver_kit::BackendError;
use serde_json::Value;
use std::time::Duration;

/// How long one API call waits for its answer.
pub(crate) const API_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn request_error(error: &async_nats::RequestError, what: &str) -> BackendError {
    match error.kind() {
        RequestErrorKind::NoResponders => {
            BackendError::with_code("query.not_found", format!("{what}: no responders (JetStream is not enabled for this account, or nothing listens on the subject)"))
        }
        RequestErrorKind::TimedOut => BackendError::with_code("operation.timeout", format!("{what}: no answer in time")).retryable(),
        RequestErrorKind::InvalidSubject => BackendError::with_code("query.bad_request", format!("{what}: not a valid subject")),
        RequestErrorKind::MaxPayloadExceeded => BackendError::with_code("query.bad_request", format!("{what}: the message is larger than the server's maximum payload")),
        RequestErrorKind::Other if unanswered(error) => BackendError::with_code("operation.timeout", format!("{what}: the connection was lost ({error})")).retryable(),
        RequestErrorKind::Other => BackendError::new(format!("{what}: {error}")),
    }
}

/// Whether a failure says nothing of what the server did: a timeout or a lost connection, anywhere down the chain.
pub(crate) fn unanswered(error: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(error), |link| link.source()).any(|link| {
        // The system's messages start with a capital (`Connection reset by peer`).
        let text = link.to_string().to_ascii_lowercase();
        ["timed out", "broken pipe", "channel closed", "connection closed", "connection reset", "failed to send"].iter().any(|sign| text.contains(sign))
    })
}

/// `$JS.API.<tail>` with an optional JSON body; the server's `error` object becomes a failure.
pub(crate) async fn api(connection: &NatsConn, tail: &str, body: Option<&Value>) -> Result<Value, BackendError> {
    let subject = format!("$JS.API.{tail}");
    let payload = body.map_or_else(Default::default, |body| bytes::Bytes::from(body.to_string()));
    let request = async_nats::Request::new().payload(payload).timeout(Some(API_TIMEOUT));
    let asked = subject.clone();
    let send = async { connection.client.send_request(subject, request).await.map_err(|error| request_error(&error, "JetStream")) };
    let reply = connection.violations.watched("query", |refused| refused == asked, send).await?;
    let value: Value = serde_json::from_slice(&reply.payload).map_err(|error| BackendError::new(format!("JetStream answered something that is not JSON: {error}")))?;
    if let Some(error) = value.get("error") {
        return Err(api_error(error));
    }
    Ok(value)
}

/// `{"code":404,"err_code":10059,"description":"stream not found"}`.
pub(crate) fn api_error(error: &Value) -> BackendError {
    let description = error.get("description").and_then(Value::as_str).unwrap_or("JetStream error");
    let code = error.get("code").and_then(Value::as_u64).unwrap_or(0);
    let err_code = error.get("err_code").and_then(Value::as_u64).unwrap_or(0);
    let wire = match code {
        404 => "query.not_found",
        400 => "query.bad_request",
        403 => "query.permission_denied",
        _ => "query.failed",
    };
    BackendError::with_code(wire, format!("{description} (JetStream error {err_code}, status {code})"))
}

/// Every item of a paged list (`STREAM.LIST`, `CONSUMER.LIST.<stream>`): `key` names the array.
pub(crate) async fn list_all(connection: &NatsConn, tail: &str, key: &str, limit: usize) -> Result<(Vec<Value>, bool), BackendError> {
    let mut items: Vec<Value> = Vec::new();
    loop {
        let body = serde_json::json!({ "offset": items.len() });
        let page = api(connection, tail, Some(&body)).await?;
        let total = page.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
        let batch = page.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        let empty = batch.is_empty();
        items.extend(batch);
        if items.len() >= limit {
            items.truncate(limit);
            return Ok((items, total > limit));
        }
        if empty || items.len() >= total {
            return Ok((items, false));
        }
    }
}

/// The account's JetStream information, `None` when JetStream is not enabled for it.
pub(crate) async fn account_info(connection: &NatsConn) -> Result<Option<Value>, BackendError> {
    match api(connection, "INFO", None).await {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.code.as_deref() == Some("query.not_found") && error.message.contains("no responders") => Ok(None),
        // "JetStream not enabled for account" (error 10039) is an answer, not a failure.
        Err(error) if error.message.contains("not enabled") => Ok(None),
        Err(error) => Err(error),
    }
}

/// A name that goes into a subject of the API (`STREAM.INFO.<name>`): one token, so a name with a
/// dot, a wildcard or a space can never address another call. A `$` inside a token changes
/// nothing (the server's own `$MQTT_…` streams have one).
pub(crate) fn token<'a>(name: &'a str, what: &str) -> Result<&'a str, BackendError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(BackendError::with_code("query.bad_request", format!("the {what} name is empty")));
    }
    if name.contains(|c: char| c.is_whitespace() || matches!(c, '.' | '*' | '>' | '/' | '\\') || c.is_control()) {
        return Err(BackendError::with_code(
            "query.bad_request",
            format!("`{name}` is not a valid {what} name (no spaces, dots, wildcards or slashes)"),
        ));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_subject_token() {
        assert_eq!(token(" orders ", "stream").unwrap(), "orders");
        assert_eq!(token("my-stream_2", "stream").unwrap(), "my-stream_2");
        assert_eq!(token("$MQTT_msgs", "stream").unwrap(), "$MQTT_msgs");
        for bad in ["", "a.b", "a*", ">", "a b", "a/b", "$JS.API", "a\nb"] {
            assert!(token(bad, "stream").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_timeout_or_a_lost_connection_is_no_answer() {
        for text in ["request timed out: no responses", "broken pipe", "failed to send message", "channel closed", "Connection reset by peer"] {
            assert!(unanswered(&std::io::Error::other(text)), "{text}");
        }
        assert!(!unanswered(&std::io::Error::other("wrong last sequence: 4")));
    }

    #[test]
    fn an_api_error_keeps_the_servers_words_and_a_wire_code() {
        let error = api_error(&serde_json::json!({"code": 404, "err_code": 10059, "description": "stream not found"}));
        assert_eq!(error.code.as_deref(), Some("query.not_found"));
        assert!(error.message.contains("stream not found") && error.message.contains("10059"));
        assert_eq!(api_error(&serde_json::json!({"code": 400})).code.as_deref(), Some("query.bad_request"));
        assert_eq!(api_error(&serde_json::json!({"code": 503})).code.as_deref(), Some("query.failed"));
    }
}
