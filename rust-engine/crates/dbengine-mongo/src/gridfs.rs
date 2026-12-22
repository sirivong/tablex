//! `mongo.gridfs`: the GridFS browser's operations (`dbengine_mongo_gridfs`, capability `mongo.gridfs`).
//!
//! Request: `{ operation_id, database, bucket?, read_only?, action, ... }`; `bucket` defaults to `fs`. The actions:
//!
//! * `list { name?, sort?, descending?, offset?, limit? }`: a page of the bucket's files. `name` is a case-insensitive substring
//!   of the filename, matched on the server; `sort` is `name`, `size` or `date`. Reply `{ files, total, total_exact }`, a file being
//!   `{ id, id_text, filename, length, content_type, upload_date_ms, chunk_size, metadata }` (`id` as canonical Extended JSON, to be
//!   sent back as it is; `metadata` as compact relaxed JSON text).
//! * `download { id, destination, max_bytes? }`: streams the file chunk by chunk into `destination` (an absolute path), at most
//!   `max_bytes` of it (a preview reads a bounded prefix). The bytes go to `<destination>.tablex-part`, which becomes `destination`
//!   only when the transfer is complete; a cancel or a failure removes it. Reply `{ bytes, length, truncated }`.
//! * `upload { source, filename, content_type? }`: streams the file at `source` (an absolute path) into the bucket. A cancel or a
//!   failure removes the chunks already written. Reply `{ id, id_text, length }`.
//! * `delete { ids }`: deletes the files and their chunks. Reply `{ deleted, errors }`.
//! * `rename { id, new_name }`.
//! * `progress { target }`: the bytes a running transfer (the `operation_id` of its request) has moved so far, `{ bytes, running }`.
//!   It registers no operation, so it can be asked while the transfer's own call is still open.
//!
//! The writes (`upload`, `delete`, `rename`) are refused when the request says `read_only`. Cancel with `dbengine_cancel_operation`
//! and the request's `operation_id`; transfers watch the token between reads, and a wait for the server ends at once.

use crate::driver::{AggControl, CancelToken};
use bson::{doc, Bson, Document};
use futures::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Tag of the operations of this module (`killOp` finds them by it).
pub(crate) const TAG_PREFIX: &str = "tablex-gridfs:";
/// The most files one `list` returns.
const MAX_PAGE: u64 = 1000;
/// Bytes moved per read of a transfer.
const IO_BUFFER: usize = 256 * 1024;
/// How long the exact total of a filtered listing may run on the server.
const COUNT_BUDGET: Duration = Duration::from_secs(5);
/// Suffix of the file a download writes before it is complete.
pub(crate) const PART_SUFFIX: &str = ".tablex-part";

fn default_bucket() -> String {
    "fs".to_owned()
}

fn default_page() -> u64 {
    100
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SortKey {
    #[default]
    Name,
    Size,
    Date,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum Action {
    List {
        #[serde(default)]
        name: String,
        #[serde(default)]
        sort: SortKey,
        #[serde(default)]
        descending: bool,
        #[serde(default)]
        offset: u64,
        #[serde(default = "default_page")]
        limit: u64,
    },
    Download {
        id: serde_json::Value,
        destination: String,
        #[serde(default)]
        max_bytes: Option<u64>,
    },
    Upload {
        source: String,
        filename: String,
        #[serde(default)]
        content_type: Option<String>,
    },
    Delete {
        ids: Vec<serde_json::Value>,
    },
    Rename {
        id: serde_json::Value,
        new_name: String,
    },
    Progress {
        target: u64,
    },
}

impl Action {
    fn writes(&self) -> bool {
        matches!(self, Self::Upload { .. } | Self::Delete { .. } | Self::Rename { .. })
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct GridFsRequest {
    #[serde(default)]
    pub operation_id: u64,
    #[serde(default)]
    pub database: String,
    #[serde(default = "default_bucket")]
    pub bucket: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(flatten)]
    pub action: Action,
}

#[derive(Debug)]
pub(crate) enum GridFsError {
    BadRequest(String),
    ReadOnly(String),
    Cancelled,
    Failed(String),
    Unsupported,
}

impl GridFsError {
    fn failed(error: impl std::fmt::Display) -> Self {
        Self::Failed(error.to_string())
    }
}

impl GridFsRequest {
    /// The refusals that need no server: a write on a read-only request, a missing database or bucket.
    pub(crate) fn check(&self) -> Result<(), GridFsError> {
        if matches!(self.action, Action::Progress { .. }) {
            return Ok(());
        }
        if self.database.trim().is_empty() {
            return Err(GridFsError::BadRequest("select a database before using GridFS".into()));
        }
        if self.bucket.is_empty() || self.bucket.contains(['\0', '$']) {
            return Err(GridFsError::BadRequest("the bucket name is not valid".into()));
        }
        if self.read_only && self.action.writes() {
            return Err(GridFsError::ReadOnly("this connection is read-only: GridFS files cannot be changed".into()));
        }
        match &self.action {
            Action::Download { destination, .. } => absolute(destination, "destination")?,
            Action::Upload { source, filename, .. } => {
                absolute(source, "source")?;
                if filename.is_empty() {
                    return Err(GridFsError::BadRequest("a file needs a name".into()));
                }
            }
            Action::Rename { new_name, .. } if new_name.is_empty() => {
                return Err(GridFsError::BadRequest("a file needs a name".into()));
            }
            Action::Delete { ids } if ids.is_empty() => {
                return Err(GridFsError::BadRequest("no file to delete".into()));
            }
            _ => {}
        }
        Ok(())
    }
}

fn absolute(path: &str, what: &str) -> Result<(), GridFsError> {
    if Path::new(path).is_absolute() {
        Ok(())
    } else {
        Err(GridFsError::BadRequest(format!("{what} must be an absolute path")))
    }
}

/// The GridFS buckets among the collections of a database, by name: each `<name>.files` that has a `<name>.chunks`.
pub(crate) fn buckets_of(collections: &[String]) -> Vec<String> {
    let mut buckets: Vec<String> = collections
        .iter()
        .filter_map(|name| name.strip_suffix(".files"))
        .filter(|bucket| !bucket.is_empty() && collections.iter().any(|name| name.strip_suffix(".chunks") == Some(*bucket)))
        .map(str::to_owned)
        .collect();
    buckets.sort();
    buckets
}

/// The filter of a filename substring: case-insensitive, the text taken literally (no pattern characters).
pub(crate) fn name_filter(name: &str) -> Document {
    if name.is_empty() {
        return Document::new();
    }
    doc! { "filename": { "$regex": regex::escape(name), "$options": "i" } }
}

/// The sort of a listing; the id breaks ties, so a page boundary never repeats or skips a file.
pub(crate) fn sort_document(sort: SortKey, descending: bool) -> Document {
    let direction = if descending { -1 } else { 1 };
    let field = match sort {
        SortKey::Name => "filename",
        SortKey::Size => "length",
        SortKey::Date => "uploadDate",
    };
    doc! { field: direction, "_id": direction }
}

fn id_of(value: &serde_json::Value) -> Result<Bson, GridFsError> {
    if value.is_null() {
        return Err(GridFsError::BadRequest("a file id is missing".into()));
    }
    Bson::try_from(value.clone()).map_err(|error| GridFsError::BadRequest(format!("bad file id: {error}")))
}

/// What the file's id looks like to a person: an ObjectId as its hex, a string as it is, anything else as JSON.
pub(crate) fn id_text(id: &Bson) -> String {
    match id {
        Bson::ObjectId(oid) => oid.to_hex(),
        Bson::String(text) => text.clone(),
        other => other.clone().into_relaxed_extjson().to_string(),
    }
}

fn number(value: Option<&Bson>) -> Option<u64> {
    match value? {
        Bson::Int32(n) => u64::try_from(*n).ok(),
        Bson::Int64(n) => u64::try_from(*n).ok(),
        Bson::Double(n) if *n >= 0.0 => Some(*n as u64),
        _ => None,
    }
}

/// The content type of a file: the top-level `contentType` older drivers wrote, else the one in its metadata.
fn content_type(file: &Document) -> Option<String> {
    let text = |value: Option<&Bson>| value.and_then(Bson::as_str).filter(|text| !text.is_empty()).map(str::to_owned);
    text(file.get("contentType")).or_else(|| text(file.get_document("metadata").ok().and_then(|metadata| metadata.get("contentType"))))
}

/// One file of a listing, as the reply says it.
pub(crate) fn entry_of(file: &Document) -> serde_json::Value {
    let id = file.get("_id").cloned().unwrap_or(Bson::Null);
    let metadata = file.get_document("metadata").ok().filter(|metadata| !metadata.is_empty()).map(|metadata| Bson::Document(metadata.clone()).into_relaxed_extjson().to_string());
    serde_json::json!({
        "id": id.clone().into_canonical_extjson(),
        "id_text": id_text(&id),
        "filename": file.get_str("filename").ok(),
        "length": number(file.get("length")).unwrap_or(0),
        "content_type": content_type(file),
        "upload_date_ms": file.get_datetime("uploadDate").ok().map(|date| date.timestamp_millis()),
        "chunk_size": number(file.get("chunkSize")),
        "metadata": metadata,
    })
}

async fn cancelled(cancel: Option<&CancelToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// Waits for `work` (a driver call), ending at once when the token fires.
async fn unless_cancelled<F: std::future::IntoFuture>(work: F, cancel: Option<&CancelToken>) -> Result<F::Output, GridFsError> {
    tokio::select! {
        output = work.into_future() => Ok(output),
        () = cancelled(cancel) => Err(GridFsError::Cancelled),
    }
}

fn is_cancelled(cancel: Option<&CancelToken>) -> bool {
    cancel.is_some_and(CancelToken::is_cancelled)
}

/// A download in progress: written beside its destination and moved onto it by [`commit`](Self::commit); dropped any other way
/// (a cancel, a failure, a panic) it removes what it wrote.
pub(crate) struct PartFile {
    destination: PathBuf,
    part: PathBuf,
    file: Option<std::fs::File>,
}

impl PartFile {
    pub(crate) fn create(destination: &Path) -> Result<Self, GridFsError> {
        let mut name = destination.file_name().ok_or_else(|| GridFsError::BadRequest("destination has no file name".into()))?.to_os_string();
        name.push(PART_SUFFIX);
        let part = destination.with_file_name(name);
        let file = std::fs::File::create(&part).map_err(|error| GridFsError::Failed(format!("cannot write {}: {error}", destination.display())))?;
        Ok(Self { destination: destination.to_path_buf(), part, file: Some(file) })
    }

    pub(crate) fn writer(&mut self) -> &mut std::fs::File {
        self.file.as_mut().expect("the file is open until commit")
    }

    /// Makes the file the destination.
    pub(crate) fn commit(mut self) -> Result<(), GridFsError> {
        if let Some(file) = self.file.take() {
            file.sync_all().map_err(GridFsError::failed)?;
        }
        std::fs::rename(&self.part, &self.destination).map_err(|error| GridFsError::Failed(format!("cannot write {}: {error}", self.destination.display())))?;
        // Renamed: nothing is left for `drop` to remove.
        self.part = PathBuf::new();
        Ok(())
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if !self.part.as_os_str().is_empty() {
            self.file.take();
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

/// Copies up to `limit` bytes of `reader` into `writer`, a buffer at a time, counting them in `progress`. A cancel ends it between
/// reads, and a read that waits on the server ends at once.
pub(crate) async fn copy_limited<R, W>(mut reader: R, writer: &mut W, limit: u64, cancel: Option<&CancelToken>, progress: &AtomicU64) -> Result<u64, GridFsError>
where
    R: AsyncRead + Unpin,
    W: std::io::Write,
{
    let mut buffer = vec![0u8; IO_BUFFER];
    let mut copied = 0u64;
    while copied < limit {
        let want = usize::try_from(limit - copied).map_or(IO_BUFFER, |left| left.min(IO_BUFFER));
        let read = tokio::select! {
            read = reader.read(&mut buffer[..want]) => read.map_err(GridFsError::failed)?,
            () = cancelled(cancel) => return Err(GridFsError::Cancelled),
        };
        if read == 0 {
            break;
        }
        writer.write_all(&buffer[..read]).map_err(GridFsError::failed)?;
        copied += read as u64;
        progress.store(copied, Ordering::Relaxed);
        if is_cancelled(cancel) {
            return Err(GridFsError::Cancelled);
        }
    }
    Ok(copied)
}

/// Streams `source` into `upload`, a buffer at a time, counting the bytes in `progress`.
pub(crate) async fn pump<R, W>(source: &mut R, upload: &mut W, cancel: Option<&CancelToken>, progress: &AtomicU64) -> Result<u64, GridFsError>
where
    R: std::io::Read,
    W: futures::io::AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; IO_BUFFER];
    let mut sent = 0u64;
    loop {
        if is_cancelled(cancel) {
            return Err(GridFsError::Cancelled);
        }
        let read = source.read(&mut buffer).map_err(GridFsError::failed)?;
        if read == 0 {
            return Ok(sent);
        }
        tokio::select! {
            written = upload.write_all(&buffer[..read]) => written.map_err(GridFsError::failed)?,
            () = cancelled(cancel) => return Err(GridFsError::Cancelled),
        }
        sent += read as u64;
        progress.store(sent, Ordering::Relaxed);
    }
}

fn mongo_error(error: mongodb::error::Error) -> GridFsError {
    GridFsError::Failed(crate::admin::redact(&error.to_string()))
}

/// Runs `request` (not a `progress`) against `client`; a transfer counts its bytes in `control.progress`.
pub(crate) async fn run(client: &mongodb::Client, request: &GridFsRequest, control: &AggControl) -> Result<serde_json::Value, GridFsError> {
    request.check()?;
    let progress = &*control.progress;
    if is_cancelled(control.cancel.as_ref()) {
        return Err(GridFsError::Cancelled);
    }
    let database = client.database(&request.database);
    let bucket = database.gridfs_bucket(mongodb::options::GridFsBucketOptions::builder().bucket_name(request.bucket.clone()).build());
    let files = database.collection::<Document>(&format!("{}.files", request.bucket));
    let cancel = control.cancel.as_ref();
    match &request.action {
        Action::List { name, sort, descending, offset, limit } => list(&files, name, *sort, *descending, *offset, *limit, cancel).await,
        Action::Download { id, destination, max_bytes } => {
            let id = id_of(id)?;
            let found = unless_cancelled(files.find_one(doc! { "_id": id.clone() }), cancel).await?.map_err(mongo_error)?;
            let length = number(found.as_ref().ok_or_else(|| GridFsError::Failed("the file no longer exists".into()))?.get("length")).unwrap_or(0);
            let mut part = PartFile::create(Path::new(destination))?;
            let limit = max_bytes.unwrap_or(u64::MAX);
            let bytes = if length == 0 || limit == 0 {
                0
            } else {
                let stream = unless_cancelled(bucket.open_download_stream(id), cancel).await?.map_err(mongo_error)?;
                copy_limited(stream, part.writer(), limit, cancel, progress).await?
            };
            part.commit()?;
            Ok(serde_json::json!({ "bytes": bytes, "length": length, "truncated": bytes < length }))
        }
        Action::Upload { source, filename, content_type } => {
            let mut file = std::fs::File::open(source).map_err(|error| GridFsError::Failed(format!("cannot read {source}: {error}")))?;
            let mut upload = bucket.open_upload_stream(filename);
            if let Some(content_type) = content_type.as_deref().filter(|text| !text.is_empty()) {
                upload = upload.metadata(doc! { "contentType": content_type });
            }
            let mut stream = unless_cancelled(upload, cancel).await?.map_err(mongo_error)?;
            let id = stream.id().clone();
            match pump(&mut file, &mut stream, cancel, progress).await {
                Ok(length) => {
                    stream.close().await.map_err(GridFsError::failed)?;
                    Ok(serde_json::json!({ "id": id.clone().into_canonical_extjson(), "id_text": id_text(&id), "length": length }))
                }
                Err(error) => {
                    // The chunks written so far are not a file: remove them before saying why.
                    let _ = stream.abort().await;
                    Err(error)
                }
            }
        }
        Action::Delete { ids } => {
            let (mut deleted, mut errors) = (0u64, Vec::new());
            for id in ids {
                if is_cancelled(cancel) {
                    return Err(GridFsError::Cancelled);
                }
                match bucket.delete(id_of(id)?).await {
                    Ok(()) => deleted += 1,
                    Err(error) => errors.push(crate::admin::redact(&error.to_string())),
                }
            }
            Ok(serde_json::json!({ "deleted": deleted, "errors": errors }))
        }
        Action::Rename { id, new_name } => {
            bucket.rename(id_of(id)?, new_name.clone()).await.map_err(mongo_error)?;
            Ok(serde_json::json!({}))
        }
        Action::Progress { .. } => Err(GridFsError::BadRequest("progress is not an operation".into())),
    }
}

async fn list(files: &mongodb::Collection<Document>, name: &str, sort: SortKey, descending: bool, offset: u64, limit: u64, cancel: Option<&CancelToken>) -> Result<serde_json::Value, GridFsError> {
    use futures::TryStreamExt;
    let filter = name_filter(name);
    let limit = limit.clamp(1, MAX_PAGE);
    let page = async {
        let cursor = files.find(filter.clone()).sort(sort_document(sort, descending)).skip(offset).limit(i64::try_from(limit).unwrap_or(i64::MAX)).await.map_err(mongo_error)?;
        let documents: Vec<Document> = cursor.try_collect().await.map_err(mongo_error)?;
        Ok::<_, GridFsError>(documents)
    };
    let documents = unless_cancelled(page, cancel).await??;
    // A page that is the last one says the total itself; otherwise ask the server, within a budget.
    let found = documents.len() as u64;
    let known = (found < limit && (found > 0 || offset == 0)).then(|| offset + found);
    let (total, exact) = match known {
        Some(total) => (Some(total), true),
        None if filter.is_empty() => {
            let count = unless_cancelled(files.estimated_document_count(), cancel).await?.ok();
            (count, count.is_some())
        }
        None => {
            let count = unless_cancelled(files.count_documents(filter).max_time(COUNT_BUDGET), cancel).await?.ok();
            (count, count.is_some())
        }
    };
    Ok(serde_json::json!({
        "files": documents.iter().map(entry_of).collect::<Vec<_>>(),
        "total": total,
        "total_exact": exact,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn request(json: serde_json::Value) -> Result<GridFsRequest, serde_json::Error> {
        serde_json::from_value(json)
    }

    #[test]
    fn a_list_request_defaults_to_the_fs_bucket_and_the_first_hundred_files_by_name() {
        let request = request(serde_json::json!({ "operation_id": 7, "database": "shop", "action": "list" })).unwrap();
        assert_eq!((request.operation_id, request.database.as_str(), request.bucket.as_str(), request.read_only), (7, "shop", "fs", false));
        match request.action {
            Action::List { name, sort, descending, offset, limit } => {
                assert_eq!((name.as_str(), sort, descending, offset, limit), ("", SortKey::Name, false, 0, 100));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn every_action_parses_from_the_shape_the_host_sends() {
        let parse = |action: serde_json::Value| {
            let mut json = serde_json::json!({ "operation_id": 1, "database": "d", "bucket": "photos" });
            json.as_object_mut().unwrap().extend(action.as_object().unwrap().clone());
            request(json).unwrap().action
        };
        assert!(matches!(parse(serde_json::json!({ "action": "download", "id": { "$oid": "64b64c8f9d3a4a0c1c2d3e4f" }, "destination": "/tmp/x", "max_bytes": 5 })), Action::Download { max_bytes: Some(5), .. }));
        assert!(matches!(parse(serde_json::json!({ "action": "upload", "source": "/tmp/x", "filename": "x.png", "content_type": "image/png" })), Action::Upload { .. }));
        assert!(matches!(parse(serde_json::json!({ "action": "delete", "ids": ["a", { "$oid": "64b64c8f9d3a4a0c1c2d3e4f" }] })), Action::Delete { ids } if ids.len() == 2));
        assert!(matches!(parse(serde_json::json!({ "action": "rename", "id": "a", "new_name": "b" })), Action::Rename { .. }));
        assert!(matches!(parse(serde_json::json!({ "action": "progress", "target": 9 })), Action::Progress { target: 9 }));
        assert!(request(serde_json::json!({ "action": "explode" })).is_err());
    }

    #[test]
    fn a_bucket_is_a_files_collection_with_its_chunks_beside_it() {
        let names = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
        assert_eq!(buckets_of(&names(&["users", "fs.files", "fs.chunks", "photos.chunks", "photos.files", "orphan.files", "stray.chunks", "a.b.files", "a.b.chunks"])), ["a.b", "fs", "photos"]);
        assert!(buckets_of(&names(&["users", "files", "chunks", ".files", ".chunks"])).is_empty());
    }

    #[test]
    fn a_filename_filter_is_a_case_insensitive_literal_substring() {
        assert_eq!(name_filter(""), Document::new());
        let filter = name_filter("a.b(c)+[1]");
        let inner = filter.get_document("filename").unwrap();
        assert_eq!(inner.get_str("$regex").unwrap(), r"a\.b\(c\)\+\[1\]");
        assert_eq!(inner.get_str("$options").unwrap(), "i");
        let pattern = regex::Regex::new(&format!("(?i){}", inner.get_str("$regex").unwrap())).unwrap();
        assert!(pattern.is_match("my-A.B(C)+[1].txt"));
        assert!(!pattern.is_match("aXb(c)+[1]"));
    }

    #[test]
    fn a_sort_names_its_field_and_breaks_ties_by_id_in_the_same_direction() {
        assert_eq!(sort_document(SortKey::Name, false), doc! { "filename": 1, "_id": 1 });
        assert_eq!(sort_document(SortKey::Size, true), doc! { "length": -1, "_id": -1 });
        assert_eq!(sort_document(SortKey::Date, false), doc! { "uploadDate": 1, "_id": 1 });
    }

    #[test]
    fn a_file_entry_reads_a_modern_and_a_legacy_files_document() {
        let id = bson::oid::ObjectId::parse_str("64b64c8f9d3a4a0c1c2d3e4f").unwrap();
        let modern = doc! { "_id": id, "length": 12_i64, "chunkSize": 261_120, "uploadDate": bson::DateTime::from_millis(1_700_000_000_000), "filename": "a.png", "metadata": { "contentType": "image/png", "owner": "x" } };
        let entry = entry_of(&modern);
        assert_eq!(entry["id"], serde_json::json!({ "$oid": "64b64c8f9d3a4a0c1c2d3e4f" }));
        assert_eq!(entry["id_text"], "64b64c8f9d3a4a0c1c2d3e4f");
        assert_eq!((entry["filename"].as_str(), entry["length"].as_u64(), entry["chunk_size"].as_u64()), (Some("a.png"), Some(12), Some(261_120)));
        assert_eq!(entry["content_type"], "image/png");
        assert_eq!(entry["upload_date_ms"], 1_700_000_000_000_i64);
        assert_eq!(entry["metadata"], r#"{"contentType":"image/png","owner":"x"}"#);
        // A file of the old drivers: the content type is a field of its own, there is no metadata, the length is a double.
        let legacy = doc! { "_id": "doc-1", "length": 3.0, "contentType": "text/plain", "filename": "n.txt" };
        let entry = entry_of(&legacy);
        assert_eq!((entry["id_text"].as_str(), entry["length"].as_u64(), entry["content_type"].as_str()), (Some("doc-1"), Some(3), Some("text/plain")));
        assert!(entry["metadata"].is_null() && entry["upload_date_ms"].is_null());
        // A file with nothing but an id still lists.
        assert_eq!(entry_of(&doc! { "_id": 5 })["id_text"], "5");
    }

    #[test]
    fn a_write_on_a_read_only_request_is_refused_before_any_server_is_asked() {
        // Absolute on the system the test runs on: `/tmp/a` is not on Windows.
        let file = std::env::temp_dir().join("a").to_string_lossy().into_owned();
        let write = |action: serde_json::Value, read_only: bool| {
            let mut json = serde_json::json!({ "database": "d", "read_only": read_only });
            json.as_object_mut().unwrap().extend(action.as_object().unwrap().clone());
            request(json).unwrap().check()
        };
        for action in [
            serde_json::json!({ "action": "upload", "source": file, "filename": "a" }),
            serde_json::json!({ "action": "delete", "ids": ["a"] }),
            serde_json::json!({ "action": "rename", "id": "a", "new_name": "b" }),
        ] {
            assert!(matches!(write(action.clone(), true), Err(GridFsError::ReadOnly(_))), "{action}");
            assert!(write(action, false).is_ok());
        }
        // Reading is never refused.
        assert!(write(serde_json::json!({ "action": "list" }), true).is_ok());
        assert!(write(serde_json::json!({ "action": "download", "id": "a", "destination": file }), true).is_ok());
    }

    #[test]
    fn a_request_without_a_database_a_name_or_an_absolute_path_is_refused() {
        let bad = |json: serde_json::Value| request(json).unwrap().check().unwrap_err();
        assert!(matches!(bad(serde_json::json!({ "action": "list" })), GridFsError::BadRequest(_)));
        assert!(matches!(bad(serde_json::json!({ "database": "d", "bucket": "", "action": "list" })), GridFsError::BadRequest(_)));
        assert!(matches!(bad(serde_json::json!({ "database": "d", "action": "download", "id": "a", "destination": "rel/path" })), GridFsError::BadRequest(_)));
        assert!(matches!(bad(serde_json::json!({ "database": "d", "action": "upload", "source": "rel", "filename": "a" })), GridFsError::BadRequest(_)));
        assert!(matches!(bad(serde_json::json!({ "database": "d", "action": "rename", "id": "a", "new_name": "" })), GridFsError::BadRequest(_)));
        assert!(matches!(bad(serde_json::json!({ "database": "d", "action": "delete", "ids": [] })), GridFsError::BadRequest(_)));
        // A progress question names no database.
        assert!(request(serde_json::json!({ "action": "progress", "target": 1 })).unwrap().check().is_ok());
    }

    #[test]
    fn a_file_id_is_read_from_extended_json_and_null_is_refused() {
        assert_eq!(id_of(&serde_json::json!({ "$oid": "64b64c8f9d3a4a0c1c2d3e4f" })).unwrap(), Bson::ObjectId(bson::oid::ObjectId::parse_str("64b64c8f9d3a4a0c1c2d3e4f").unwrap()));
        assert_eq!(id_of(&serde_json::json!("abc")).unwrap(), Bson::String("abc".into()));
        assert_eq!(id_of(&serde_json::json!({ "$numberInt": "5" })).unwrap(), Bson::Int32(5));
        assert!(id_of(&serde_json::Value::Null).is_err());
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tablex-gridfs-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn block<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
    }

    #[test]
    fn a_part_file_becomes_its_destination_only_when_committed() {
        let dir = scratch("commit");
        let destination = dir.join("out.bin");
        let mut part = PartFile::create(&destination).unwrap();
        std::io::Write::write_all(part.writer(), b"hello").unwrap();
        assert!(!destination.exists(), "nothing at the destination before the transfer is complete");
        assert!(dir.join("out.bin.tablex-part").exists());
        part.commit().unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"hello");
        assert!(!dir.join("out.bin.tablex-part").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_part_file_that_is_dropped_leaves_nothing_and_keeps_an_older_file_at_the_destination() {
        let dir = scratch("drop");
        let destination = dir.join("out.bin");
        std::fs::write(&destination, b"old").unwrap();
        let mut part = PartFile::create(&destination).unwrap();
        std::io::Write::write_all(part.writer(), b"new, unfinished").unwrap();
        drop(part);
        assert_eq!(std::fs::read(&destination).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "the partial file is gone");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_part_file_cannot_be_made_in_a_folder_that_does_not_exist() {
        let missing = std::env::temp_dir().join("tablex-gridfs-no-such-folder").join("out.bin");
        assert!(matches!(PartFile::create(&missing), Err(GridFsError::Failed(_))));
    }

    /// A reader that hands out `total` bytes in pieces of `piece`, then fails or waits forever.
    struct Slow {
        left: usize,
        piece: usize,
        then: Then,
    }

    enum Then {
        End,
        Fail,
        Hang,
    }

    impl AsyncRead for Slow {
        fn poll_read(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, buf: &mut [u8]) -> std::task::Poll<std::io::Result<usize>> {
            if self.left == 0 {
                return match self.then {
                    Then::End => std::task::Poll::Ready(Ok(0)),
                    Then::Fail => std::task::Poll::Ready(Err(std::io::Error::other("the server went away"))),
                    Then::Hang => std::task::Poll::Pending,
                };
            }
            let n = self.left.min(self.piece).min(buf.len());
            buf[..n].fill(7);
            self.left -= n;
            std::task::Poll::Ready(Ok(n))
        }
    }

    #[test]
    fn a_copy_moves_the_whole_stream_and_counts_the_bytes() {
        let progress = AtomicU64::new(0);
        let mut out = Vec::new();
        let copied = block(copy_limited(Slow { left: 600_000, piece: 70_000, then: Then::End }, &mut out, u64::MAX, None, &progress)).unwrap();
        assert_eq!((copied, out.len(), progress.load(Ordering::Relaxed)), (600_000, 600_000, 600_000));
    }

    #[test]
    fn a_copy_stops_at_its_limit_and_reads_no_more_than_that() {
        let progress = AtomicU64::new(0);
        let mut out = Vec::new();
        // A stream that never ends: only the limit stops the copy.
        let copied = block(copy_limited(Slow { left: usize::MAX, piece: 100_000, then: Then::End }, &mut out, 1_000_001, None, &progress)).unwrap();
        assert_eq!((copied, out.len()), (1_000_001, 1_000_001));
    }

    #[test]
    fn a_copy_of_a_stream_that_fails_reports_it() {
        let progress = AtomicU64::new(0);
        let mut out = Vec::new();
        let error = block(copy_limited(Slow { left: 10, piece: 5, then: Then::Fail }, &mut out, u64::MAX, None, &progress)).unwrap_err();
        assert!(matches!(error, GridFsError::Failed(message) if message.contains("went away")));
        assert_eq!(progress.load(Ordering::Relaxed), 10, "what arrived before the failure is counted");
    }

    #[test]
    fn a_cancel_ends_a_copy_that_waits_on_the_server_and_a_download_then_leaves_no_file() {
        let dir = scratch("cancel");
        let destination = dir.join("big.bin");
        let cancel = CancelToken::default();
        let canceller = cancel.clone();
        let progress = AtomicU64::new(0);
        let outcome = block(async {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                canceller.cancel();
            });
            let mut part = PartFile::create(&destination)?;
            copy_limited(Slow { left: 300_000, piece: 100_000, then: Then::Hang }, part.writer(), u64::MAX, Some(&cancel), &progress).await?;
            part.commit()
        });
        assert!(matches!(outcome, Err(GridFsError::Cancelled)));
        assert_eq!(progress.load(Ordering::Relaxed), 300_000, "the bytes before the stall were moved");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "neither the file nor its partial one is left");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_cancel_that_came_first_stops_a_copy_before_it_writes() {
        let cancel = CancelToken::default();
        cancel.cancel();
        let mut out = Vec::new();
        let error = block(copy_limited(Slow { left: 10, piece: 10, then: Then::End }, &mut out, u64::MAX, Some(&cancel), &AtomicU64::new(0))).unwrap_err();
        assert!(matches!(error, GridFsError::Cancelled));
    }

    /// An upload sink that counts, and fails after `fail_after` bytes.
    struct Sink {
        taken: usize,
        fail_after: usize,
        closed: std::sync::Arc<AtomicBool>,
    }

    impl futures::io::AsyncWrite for Sink {
        fn poll_write(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
            if self.taken >= self.fail_after {
                self.closed.store(true, Ordering::Relaxed);
                return std::task::Poll::Ready(Err(std::io::Error::other("write refused")));
            }
            self.taken += buf.len();
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_close(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn an_upload_pump_sends_the_whole_source_and_counts_it() {
        let source = vec![1u8; 700_000];
        let mut sink = Sink { taken: 0, fail_after: usize::MAX, closed: Default::default() };
        let progress = AtomicU64::new(0);
        let sent = block(pump(&mut std::io::Cursor::new(source), &mut sink, None, &progress)).unwrap();
        assert_eq!((sent, sink.taken, progress.load(Ordering::Relaxed)), (700_000, 700_000, 700_000));
    }

    #[test]
    fn an_upload_pump_reports_a_refused_write_and_a_cancel() {
        let mut sink = Sink { taken: 0, fail_after: 1, closed: Default::default() };
        let error = block(pump(&mut std::io::Cursor::new(vec![1u8; 700_000]), &mut sink, None, &AtomicU64::new(0))).unwrap_err();
        assert!(matches!(error, GridFsError::Failed(message) if message.contains("refused")));
        let cancel = CancelToken::default();
        cancel.cancel();
        let mut sink = Sink { taken: 0, fail_after: usize::MAX, closed: Default::default() };
        let error = block(pump(&mut std::io::Cursor::new(vec![1u8; 10]), &mut sink, Some(&cancel), &AtomicU64::new(0))).unwrap_err();
        assert!(matches!(error, GridFsError::Cancelled));
        assert_eq!(sink.taken, 0);
    }
}
