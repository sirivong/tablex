//! The session a GridFS tab reads and acts through.
//!
//! **A session of its own**, opened from the connection's profile as the Process List's is (`secondary_session_spec`), so a transfer
//! never waits behind a query of a tab and a query never waits behind a transfer. The tab opens it when the first request needs it
//! and keeps it until it closes or the connection does. Every request runs off the UI thread; each one is an operation of its own
//! in the driver (`mongo.gridfs`), so a list, a preview and a download can be in flight together and each can be cancelled.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::super::accounts::{CancelOperation, DriverCatalog};
use super::super::structure_edit::apply::SessionSpec;
use super::model::{parse_listing, ListQuery, Listing};
use crate::sql_account::catalog::ReadError;

/// Why a request did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum GridError {
    /// The user (or a newer request) cancelled it.
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for GridError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl From<ReadError> for GridError {
    fn from(error: ReadError) -> Self {
        Self::Failed(error.to_string())
    }
}

/// What a running request shares with the tab: the bytes it has moved, and the way to stop it. Cloned into the worker and the view.
#[derive(Default)]
pub(in crate::app) struct Transfer {
    progress: AtomicU64,
    cancelled: AtomicBool,
    canceller: Mutex<Option<CancelOperation>>,
}

impl Transfer {
    pub(in crate::app) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The bytes moved so far.
    pub(in crate::app) fn progress(&self) -> u64 {
        self.progress.load(Ordering::Relaxed)
    }

    pub(in crate::app) fn set_progress(&self, bytes: u64) {
        self.progress.store(bytes, Ordering::Relaxed);
    }

    pub(in crate::app) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Stops the request: the driver ends it as soon as it can, and a request that has not started yet never does.
    pub(in crate::app) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let canceller = self.canceller.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        if let Some(canceller) = canceller {
            // A round trip to the server: not on the UI thread.
            std::thread::spawn(move || canceller());
        }
    }

    /// The worker hands over the way to cancel the request it is about to send.
    pub(in crate::app) fn attach(&self, canceller: CancelOperation) {
        *self.canceller.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&canceller));
        if self.is_cancelled() {
            canceller();
        }
    }

    /// The request ended: the way to cancel it (and the driver handle it holds) goes with it.
    pub(in crate::app) fn detach(&self) {
        let taken = self.canceller.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        // The last owner of a driver handle stops its runtime; that is not the UI thread's to do.
        if taken.is_some() {
            std::thread::spawn(move || drop(taken));
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        let taken = self.canceller.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if taken.is_some() {
            std::thread::spawn(move || drop(taken));
        }
    }
}

/// What a download did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) struct Downloaded {
    pub(in crate::app) bytes: u64,
    pub(in crate::app) length: u64,
    /// Fewer bytes than the file has: a bounded read, as a preview is.
    pub(in crate::app) truncated: bool,
}

/// What a delete did: the files removed, and why the others were not.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(in crate::app) struct DeleteReport {
    pub(in crate::app) deleted: u64,
    pub(in crate::app) errors: Vec<String>,
}

/// What a GridFS tab asks of its bucket.
pub(in crate::app) trait GridFsApi: Send + Sync {
    /// A page of the files.
    fn list(&self, query: &ListQuery, transfer: &Transfer) -> Result<Listing, GridError>;
    /// Streams the file (or its first `max_bytes`) into `destination`, which is written whole or not at all.
    fn download(&self, id: &Value, destination: &Path, max_bytes: Option<u64>, transfer: &Transfer) -> Result<Downloaded, GridError>;
    /// Streams the file at `source` into the bucket as `filename`.
    fn upload(&self, source: &Path, filename: &str, content_type: Option<&str>, read_only: bool, transfer: &Transfer) -> Result<(), GridError>;
    fn delete(&self, ids: &[Value], read_only: bool, transfer: &Transfer) -> Result<DeleteReport, GridError>;
    fn rename(&self, id: &Value, new_name: &str, read_only: bool, transfer: &Transfer) -> Result<(), GridError>;
}

/// The driver's `mongo.gridfs` operation on one bucket, over a session of its own.
struct DriverGridFs {
    catalog: Mutex<DriverCatalog>,
    database: String,
    bucket: String,
}

impl DriverGridFs {
    /// One request. `watch` asks the driver how many bytes it has moved while the request runs (a transfer).
    fn run(&self, fields: Value, read_only: bool, watch: bool, transfer: &Transfer) -> Result<Value, GridError> {
        if transfer.is_cancelled() {
            return Err(GridError::Cancelled);
        }
        let runner = self.catalog.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).gridfs_runner()?;
        let operation = runner.operation_id().0;
        let mut request = serde_json::json!({ "operation_id": operation, "database": self.database, "bucket": self.bucket, "read_only": read_only });
        if let (Some(request), Some(fields)) = (request.as_object_mut(), fields.as_object()) {
            request.extend(fields.clone());
        }
        let canceller = runner.clone();
        transfer.attach(Arc::new(move || {
            let _ = canceller.cancel_operation();
        }));
        let finished = AtomicBool::new(false);
        let reply = std::thread::scope(|scope| {
            if watch {
                let (runner, finished) = (runner.clone(), &finished);
                scope.spawn(move || {
                    let ask = serde_json::json!({ "action": "progress", "target": operation }).to_string();
                    while !finished.load(Ordering::Relaxed) {
                        if let Some(bytes) = runner.mongo_gridfs(&ask).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()).and_then(|envelope| envelope["value"]["bytes"].as_u64()) {
                            transfer.set_progress(bytes);
                        }
                        // Short sleeps, so the end of the request is not waited out.
                        for _ in 0..6 {
                            if finished.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(25));
                        }
                    }
                });
            }
            let reply = runner.mongo_gridfs(&request.to_string());
            finished.store(true, Ordering::Relaxed);
            reply
        });
        transfer.detach();
        let text = reply.map_err(|error| GridError::Failed(crate::sessions::redact_secrets(&error.to_string())))?;
        let envelope: Value = serde_json::from_str(&text).map_err(|error| GridError::Failed(format!("bad driver reply: {error}")))?;
        if envelope["ok"].as_bool() == Some(true) {
            return Ok(envelope["value"].clone());
        }
        if envelope["error"]["code"].as_str() == Some("query.cancelled") {
            return Err(GridError::Cancelled);
        }
        Err(GridError::Failed(crate::sessions::redact_secrets(envelope["error"]["message"].as_str().unwrap_or("the driver refused the request"))))
    }
}

impl GridFsApi for DriverGridFs {
    fn list(&self, query: &ListQuery, transfer: &Transfer) -> Result<Listing, GridError> {
        let reply = self.run(query.request(), false, false, transfer)?;
        parse_listing(&reply).map_err(GridError::Failed)
    }

    fn download(&self, id: &Value, destination: &Path, max_bytes: Option<u64>, transfer: &Transfer) -> Result<Downloaded, GridError> {
        let reply = self.run(serde_json::json!({ "action": "download", "id": id, "destination": destination, "max_bytes": max_bytes }), false, true, transfer)?;
        Ok(Downloaded { bytes: reply["bytes"].as_u64().unwrap_or(0), length: reply["length"].as_u64().unwrap_or(0), truncated: reply["truncated"].as_bool().unwrap_or(false) })
    }

    fn upload(&self, source: &Path, filename: &str, content_type: Option<&str>, read_only: bool, transfer: &Transfer) -> Result<(), GridError> {
        self.run(serde_json::json!({ "action": "upload", "source": source, "filename": filename, "content_type": content_type }), read_only, true, transfer).map(|_| ())
    }

    fn delete(&self, ids: &[Value], read_only: bool, transfer: &Transfer) -> Result<DeleteReport, GridError> {
        let reply = self.run(serde_json::json!({ "action": "delete", "ids": ids }), read_only, false, transfer)?;
        Ok(DeleteReport {
            deleted: reply["deleted"].as_u64().unwrap_or(0),
            errors: reply["errors"].as_array().map(|errors| errors.iter().filter_map(|error| error.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
        })
    }

    fn rename(&self, id: &Value, new_name: &str, read_only: bool, transfer: &Transfer) -> Result<(), GridError> {
        self.run(serde_json::json!({ "action": "rename", "id": id, "new_name": new_name }), read_only, false, transfer).map(|_| ())
    }
}

/// Test double: makes the bucket a tab asks for.
#[cfg(test)]
pub(in crate::app) type InjectedGridFs = dyn Fn() -> Arc<dyn GridFsApi> + Send + Sync;

/// How to open the session, when the tab has none.
pub(in crate::app) enum Source {
    /// The spec of the second session, and the bucket it opens.
    Driver(Box<SessionSpec>, String, String),
    #[cfg(test)]
    Injected(Arc<InjectedGridFs>),
}

impl Source {
    fn open(self) -> Result<Arc<dyn GridFsApi>, GridError> {
        match self {
            Self::Driver(spec, database, bucket) => Ok(Arc::new(DriverGridFs { catalog: Mutex::new(DriverCatalog::open(*spec)?), database, bucket })),
            #[cfg(test)]
            Self::Injected(make) => Ok(make()),
        }
    }
}

/// The tab's session, once it has one.
pub(in crate::app) type Slot = Arc<Mutex<Option<Arc<dyn GridFsApi>>>>;

/// The tab's session, opened from `source` if it has none (blocking: call it off the UI thread). A failure to open is not kept: the
/// next request tries again.
pub(in crate::app) fn api_of(slot: &Slot, source: Result<Source, String>) -> Result<Arc<dyn GridFsApi>, GridError> {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(api) = guard.as_ref() {
        return Ok(Arc::clone(api));
    }
    let api = source.map_err(GridError::Failed)?.open()?;
    *guard = Some(Arc::clone(&api));
    Ok(api)
}

/// Lets go of the session without waiting for the server (a disconnect is a network round trip), nor for an open in progress,
/// which holds the slot's lock. The tab gets an empty slot; the old one is dropped on a worker thread, or by the thread of the
/// request still using it, which is then the last to hold it.
pub(in crate::app) fn release(slot: &mut Slot) {
    let old = std::mem::take(slot);
    std::thread::spawn(move || drop(old));
}
