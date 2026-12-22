//! `nats.kv_keys` and `nats.kv_history`: the entries of a Key-Value bucket.
//!
//! A bucket is the stream `KV_<bucket>`; a key `k` is the subject `$KV.<bucket>.k`, a revision is
//! the stream sequence of its message, and a delete or purge is a message with the header
//! `KV-Operation` (or, when a limit removed the key, `Nats-Marker-Reason`). A bucket that mirrors
//! another keeps the origin's subjects. The list is the last message of every subject (one pass of a consumer that
//! starts at "last per subject"), so the values arrive with the keys and no key is read twice.
//!
//! * `nats.kv_keys` (`object` is the bucket): `payload.filter` is a key pattern (`app.*`,
//!   `app.>`), `payload.include_deleted` keeps the keys whose last operation is a delete or a
//!   purge (without it they do not count toward the page), `payload.after_seq` starts after a
//!   revision (the page after the last one shown; the page's `truncated` says there is one),
//!   `payload.full` keeps `value` whole. The keys are listed from their headers alone and the values
//!   are fetched for the page, so a page costs its own values. A page with no row that says there
//!   is more (the scan stopped over deleted keys) has the sequence it got to as its `total_count`:
//!   the `after_seq` to ask next. `payload.max_scan` lowers how many entries one ask looks at. Columns `key`, `value` (cut at 64 KiB: then `truncated`),
//!   `revision`, `created`, `operation` (`PUT`, `DEL`, `PURGE`), `size`, `truncated` and `format`.
//! * `nats.kv_history`: `payload.key`; every revision the bucket still holds, oldest first,
//!   with the same columns.

use crate::browse::{read, Msg, Read, Start};
use crate::payload::describe;
use crate::table::{Cell, Kind, Table};
use crate::{bad_request, output, page_rows, payload_of, text_of, NatsConn, PageSource};
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};

fn bucket_of(request: &QueryRequest) -> Result<&str, BackendError> {
    request.object.as_deref().map(str::trim).filter(|name| !name.is_empty()).ok_or_else(|| bad_request("`object` names the bucket"))
}

pub(crate) fn stream_of(bucket: &str) -> String {
    format!("{}{bucket}", crate::navigator::KV_PREFIX)
}

/// `PUT`, `DEL` or `PURGE`: the operation header of an entry, or, for the marker a server (2.11+) writes when a limit removes a key,
/// its reason.
pub(crate) fn operation_of(message: &Msg) -> &'static str {
    let header = |name: &str| message.headers.as_ref().and_then(|headers| headers.get(name)).map(|value| value.as_str());
    match (header("KV-Operation"), header("Nats-Marker-Reason")) {
        (Some("DEL"), _) | (None, Some("Remove")) => "DEL",
        (Some("PURGE"), _) | (None, Some("MaxAge" | "Purge")) => "PURGE",
        _ => "PUT",
    }
}

fn entry_table(prefix: &str, entries: &[Msg]) -> Table {
    let mut table = Table::new(&[
        ("key", Kind::Text),
        ("value", Kind::Text),
        ("revision", Kind::Int),
        ("created", Kind::Time),
        ("operation", Kind::Text),
        ("size", Kind::Int),
        ("truncated", Kind::Bool),
        ("format", Kind::Text),
    ]);
    for entry in entries {
        let key = entry.subject.strip_prefix(prefix).unwrap_or(&entry.subject).to_owned();
        let operation = operation_of(entry);
        let (value, format) = if operation == "PUT" { describe(&entry.data) } else { (String::new(), "text") };
        table.push(vec![
            key.into(),
            if operation == "PUT" { value.into() } else { Cell::Null },
            entry.seq.into(),
            Cell::Time(entry.time_us),
            operation.into(),
            entry.size.into(),
            entry.truncated().into(),
            format.into(),
        ]);
    }
    table
}

pub(crate) async fn keys(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let bucket = bucket_of(request)?;
    let payload = payload_of(request);
    let include_deleted = payload.get("include_deleted").and_then(serde_json::Value::as_bool) == Some(true);
    let full = payload.get("full").and_then(serde_json::Value::as_bool) == Some(true);
    let after = payload.get("after_seq").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let stream = stream_of(bucket);
    // The page is `take` keys that count: a deleted one is left out before the count, and the next page starts after the last revision.
    let page = read(
        connection,
        &Read { stream: &stream, filter: text_of(payload, "filter"), bucket: Some(bucket), start: Start::LastPerSubject, before: None, after, live_only: !include_deleted, full, scan_cap: payload.get("max_scan").and_then(serde_json::Value::as_u64), take: page_rows(request.limit) as usize },
    )
    .await?;
    // A page with no key that says there is more (the scan cap was reached over deleted keys): its `total` is the sequence the read got to,
    // the `after_seq` of the next ask.
    let cursor = (page.messages.is_empty() && page.more).then_some(page.reached);
    output(entry_table(&page.prefix, &page.messages), cursor, page.more, PageSource::Kv(bucket.to_owned()))
}

pub(crate) async fn history(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let bucket = bucket_of(request)?;
    let key = text_of(payload_of(request), "key").ok_or_else(|| bad_request("`key` names the key"))?;
    let stream = stream_of(bucket);
    let page = read(connection, &Read { stream: &stream, filter: Some(key), bucket: Some(bucket), start: Start::First, before: None, after: 0, live_only: false, full: false, scan_cap: None, take: page_rows(request.limit) as usize }).await?;
    output(entry_table(&page.prefix, &page.messages), None, page.more, PageSource::Kv(bucket.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::cast::AsArray;

    fn entry(seq: u64, subject: &str, operation: Option<&str>, data: &[u8]) -> Msg {
        let headers = operation.map(|operation| {
            let mut headers = async_nats::HeaderMap::new();
            headers.insert("KV-Operation", operation);
            headers
        });
        Msg { seq, subject: subject.into(), time_us: 10, headers, data: data.to_vec(), size: data.len() }
    }

    #[test]
    fn a_row_has_the_key_without_the_subject_prefix_and_the_operation() {
        let batch = entry_table("$KV.cfg.", &[entry(3, "$KV.cfg.app.name", None, b"x"), entry(4, "$KV.cfg.app.old", Some("DEL"), b""), entry(5, "$KV.cfg.gone", Some("PURGE"), b"")])
            .finish()
            .unwrap();
        assert_eq!(batch.column(0).as_string::<i32>().value(0), "app.name");
        assert_eq!(batch.column(1).as_string::<i32>().value(0), "x");
        assert_eq!(batch.column(4).as_string::<i32>().value(1), "DEL");
        assert_eq!(batch.column(4).as_string::<i32>().value(2), "PURGE");
        assert!(batch.column(1).is_null(1), "a deleted key has no value");
    }

    #[test]
    fn a_limit_marker_is_a_delete_or_a_purge() {
        for (reason, wanted) in [("MaxAge", "PURGE"), ("Purge", "PURGE"), ("Remove", "DEL"), ("Other", "PUT")] {
            let mut marker = entry(1, "$KV.cfg.k", None, b"");
            let mut headers = async_nats::HeaderMap::new();
            headers.insert("Nats-Marker-Reason", reason);
            marker.headers = Some(headers);
            assert_eq!(operation_of(&marker), wanted, "{reason}");
        }
    }
}
