//! The session a NATS tab reads and changes through.
//!
//! **A session of its own**, opened from the connection's profile as the Process List's is (`secondary_session_spec`: the same
//! credentials, TLS and SSH tunnel), so a long read or a subscription never waits behind another tab and closing the tab ends what it
//! started on the server. The tab opens it when the first request needs it and keeps it until it closes or the connection does; a
//! request that fails drops it, so the next one starts from a new connection. Every request runs off the UI thread.

use std::sync::{Arc, Mutex};

use arrow_array::RecordBatch;
use engine_driver_api::{MutationRequest, MutationResult, QueryRequest};
use engine_driver_host::LoaderError;
use serde_json::Value;

use super::super::accounts::DriverCatalog;
use super::super::structure_edit::apply::SessionSpec;
use crate::sql_account::catalog::ReadError;

/// One page the driver answered.
pub(in crate::app) struct Reply {
    pub(in crate::app) batch: RecordBatch,
    /// More rows exist than the page holds.
    pub(in crate::app) truncated: bool,
    pub(in crate::app) total: Option<u64>,
}

/// What a change did.
#[derive(Debug)]
pub(in crate::app) struct Changed {
    pub(in crate::app) affected: u64,
    /// It was made, and there is something left to say of it (an upload whose old chunks remain).
    pub(in crate::app) partial: Option<String>,
}

/// What a tab asks of its session.
pub(in crate::app) trait NatsApi: Send {
    /// One read: `kind` is the driver's query kind (`nats.messages`), `object` the stream, bucket or store it is about.
    fn query(&mut self, kind: &str, object: Option<&str>, payload: Value, limit: u64) -> Result<Reply, ReadError>;
    /// One change: the driver's mutation kind (`publish`, `kv_put`).
    fn mutate(&mut self, kind: &str, object: Option<&str>, payload: Value) -> Result<Changed, ReadError>;
}

/// A session of the driver.
pub(in crate::app) struct DriverNats(DriverCatalog);

fn failure(error: LoaderError) -> ReadError {
    match error {
        // The account may not do it: the driver's own words, and the session is as good as before.
        LoaderError::DriverRejected { code, message, .. } if code.ends_with(".permission_denied") => ReadError::Denied(crate::sessions::redact_secrets(&message)),
        error => ReadError::from_server(crate::sessions::redact_secrets(&error.to_string())),
    }
}

impl NatsApi for DriverNats {
    fn query(&mut self, kind: &str, object: Option<&str>, payload: Value, limit: u64) -> Result<Reply, ReadError> {
        let session = self.0.driver_session();
        let operation = session.begin_operation().map_err(failure)?;
        let request = QueryRequest { kind: kind.into(), operation_id: operation.id(), database: None, object: object.map(str::to_owned), offset: 0, limit, payload };
        let json = serde_json::to_string(&request).map_err(|error| ReadError::Malformed(error.to_string()))?;
        let page = session.open_query(&json).map_err(failure)?;
        let read = (|| {
            let lease = session.acquire_arrow_page(page.page_id, 0, page.row_count).map_err(|error| ReadError::Malformed(error.to_string()))?;
            // SAFETY: the lease holds the Arrow C Data pair the driver exported for this page; import consumes it once.
            let imported = unsafe { lease.into_record_batch() }.map_err(|error| ReadError::Malformed(error.to_string()))?;
            Ok(Reply { batch: imported.batch.clone(), truncated: page.flags.truncated, total: page.total_count.filter(|_| page.total_is_exact) })
        })();
        let _ = session.release_page(page.page_id);
        read
    }

    fn mutate(&mut self, kind: &str, object: Option<&str>, payload: Value) -> Result<Changed, ReadError> {
        let session = self.0.driver_session();
        let operation = session.begin_operation().map_err(failure)?;
        let request = MutationRequest { operation_id: operation.id(), kind: kind.into(), database: None, object: object.map(str::to_owned), identity: serde_json::json!({}), payload };
        changed(session.mutate(&request))
    }
}

/// `mutation.partial` is a change that was made (the new object is there): its message is to be shown, not as a failure.
fn changed(result: Result<MutationResult, LoaderError>) -> Result<Changed, ReadError> {
    match result {
        Ok(result) => Ok(Changed { affected: result.affected_rows, partial: None }),
        Err(LoaderError::DriverRejected { code, message, .. }) if code == "mutation.partial" => Ok(Changed { affected: 1, partial: Some(crate::sessions::redact_secrets(&message)) }),
        Err(error) => Err(failure(error)),
    }
}

/// Test double: makes the session a tab asks for.
#[cfg(test)]
pub(in crate::app) type Injected = dyn Fn() -> Box<dyn NatsApi> + Send + Sync;

/// How to open the session, when the tab has none.
pub(in crate::app) enum Source {
    Driver(Box<SessionSpec>),
    #[cfg(test)]
    Injected(Arc<Injected>),
}

impl Source {
    fn open(self) -> Result<Box<dyn NatsApi>, ReadError> {
        match self {
            Self::Driver(spec) => Ok(Box::new(DriverNats(DriverCatalog::open(*spec)?))),
            #[cfg(test)]
            Self::Injected(make) => Ok(make()),
        }
    }
}

/// The tab's session, once it has one.
pub(in crate::app) type Slot = Arc<Mutex<Option<Box<dyn NatsApi>>>>;

/// Runs `work` on the tab's session (opened from `source` if there is none), blocking: call it off the UI thread. A failed request
/// drops the session, so the next one starts from a new connection; one the server refused (`Denied`) leaves it as it was. So does an `Err` source: a connection that is not open has no
/// session either, and nothing goes through one that is left from before.
pub(in crate::app) fn with_api<T>(slot: &Slot, source: Result<Source, String>, work: impl FnOnce(&mut dyn NatsApi) -> Result<T, ReadError>) -> Result<T, ReadError> {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let source = source.map_err(|why| {
        *guard = None;
        ReadError::Failed(why)
    })?;
    if guard.is_none() {
        *guard = Some(source.open()?);
    }
    let api = guard.as_mut().expect("opened above");
    let result = work(&mut **api);
    if result.as_ref().is_err_and(|error| !matches!(error, ReadError::Denied(_))) {
        *guard = None;
    }
    result
}

/// Lets go of the session without waiting for the server (a disconnect is a network round trip). The tab gets an empty slot; the
/// old one is dropped on a worker thread, or by the thread of the request still using it, which is then the last to hold it.
pub(in crate::app) fn release(slot: &mut Slot) {
    let old = std::mem::take(slot);
    std::thread::spawn(move || drop(old));
}

/// A page as the driver answers one, for the tests: `kind` of a column is `s` text, `i` integer, `t` instant (microseconds) or `b` flag.
#[cfg(test)]
pub(in crate::app) fn test_batch(columns: &[(&'static str, char)], rows: &[Vec<String>]) -> arrow_array::RecordBatch {
    let mut arrays: Vec<arrow_array::ArrayRef> = Vec::new();
    let mut fields = Vec::new();
    for (at, (name, kind)) in columns.iter().enumerate() {
        match kind {
            'i' => {
                let mut builder = arrow_array::builder::Int64Builder::new();
                for row in rows {
                    match row[at].parse::<i64>() { Ok(value) => builder.append_value(value), Err(_) => builder.append_null() }
                }
                arrays.push(std::sync::Arc::new(builder.finish()));
                fields.push(arrow_schema::Field::new(*name, arrow_schema::DataType::Int64, true));
            }
            't' => {
                let mut builder = arrow_array::builder::TimestampMicrosecondBuilder::new();
                for row in rows {
                    match row[at].parse::<i64>() { Ok(value) => builder.append_value(value), Err(_) => builder.append_null() }
                }
                arrays.push(std::sync::Arc::new(builder.finish()));
                fields.push(arrow_schema::Field::new(*name, arrow_schema::DataType::Timestamp(arrow_schema::TimeUnit::Microsecond, None), true));
            }
            'b' => {
                let mut builder = arrow_array::builder::BooleanBuilder::new();
                for row in rows {
                    builder.append_value(row[at] == "true");
                }
                arrays.push(std::sync::Arc::new(builder.finish()));
                fields.push(arrow_schema::Field::new(*name, arrow_schema::DataType::Boolean, true));
            }
            _ => {
                let mut builder = arrow_array::builder::StringBuilder::new();
                for row in rows {
                    if row[at].is_empty() { builder.append_null() } else { builder.append_value(&row[at]) }
                }
                arrays.push(std::sync::Arc::new(builder.finish()));
                fields.push(arrow_schema::Field::new(*name, arrow_schema::DataType::Utf8, true));
            }
        }
    }
    arrow_array::RecordBatch::try_new_with_options(std::sync::Arc::new(arrow_schema::Schema::new(fields)), arrays, &arrow_array::RecordBatchOptions::new().with_row_count(Some(rows.len()))).unwrap()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_upload_is_a_change_made_with_its_message_and_other_refusals_are_failures() {
        let rejected = |code: &str| Err(LoaderError::DriverRejected { code: code.into(), message: "`a` was uploaded, but old chunks remain".into(), retryable: false });
        let partial = changed(rejected("mutation.partial")).unwrap();
        assert_eq!((partial.affected, partial.partial.as_deref()), (1, Some("`a` was uploaded, but old chunks remain")));
        assert!(matches!(changed(rejected("mutation.permission_denied")), Err(ReadError::Denied(_))));
        assert!(matches!(changed(rejected("mutation.failed")), Err(ReadError::Failed(_))));
    }
}
