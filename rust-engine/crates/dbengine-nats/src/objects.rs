//! `nats.objects` and `nats.object_get`: an Object store.
//!
//! * `nats.objects` (`object` is the store): `name`, `size`, `chunks`, `modified`, `digest`,
//!   `description`, deleted objects left out.
//! * `nats.object_get` (`object` is the store, `payload.name` the object, `payload.destination`
//!   a file path): copies the object into the file, replacing it; one row `name`, `bytes`,
//!   `destination`. The file is written next to its final name and moved into place when the
//!   whole object arrived, so a failed or cancelled download leaves nothing half written.

use crate::payload::micros;
use crate::table::{Cell, Kind, Table};
use crate::{bad_request, output, page_rows, payload_of, text_of, NatsConn, PageSource};
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};
use futures_util::StreamExt;

struct PartFile(Option<std::path::PathBuf>);

impl Drop for PartFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn store_of(request: &QueryRequest) -> Result<&str, BackendError> {
    request.object.as_deref().map(str::trim).filter(|name| !name.is_empty()).ok_or_else(|| bad_request("`object` names the store"))
}

pub(crate) async fn open_store(connection: &NatsConn, name: &str) -> Result<async_nats::jetstream::object_store::ObjectStore, BackendError> {
    let js = async_nats::jetstream::new(connection.client.clone());
    js.get_object_store(name).await.map_err(|error| {
        let text = error.to_string();
        if text.contains("not found") {
            BackendError::with_code("query.not_found", format!("the object store `{name}` does not exist"))
        } else {
            BackendError::new(format!("cannot open the object store `{name}`: {text}"))
        }
    })
}

pub(crate) async fn list(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let store = open_store(connection, store_of(request)?).await?;
    let limit = page_rows(request.limit) as usize;
    let mut list = store.list().await.map_err(|error| BackendError::new(format!("cannot list the object store: {error}")))?;
    let mut table = Table::new(&[
        ("name", Kind::Text),
        ("size", Kind::Int),
        ("chunks", Kind::Int),
        ("modified", Kind::Time),
        ("digest", Kind::Text),
        ("description", Kind::Text),
    ]);
    let mut truncated = false;
    while let Some(info) = list.next().await {
        let info = info.map_err(|error| BackendError::new(format!("cannot list the object store: {error}")))?;
        if info.deleted {
            continue;
        }
        if table.len() >= limit {
            truncated = true;
            break;
        }
        table.push(vec![
            info.name.into(),
            info.size.into(),
            info.chunks.into(),
            info.modified.map(micros).map_or(Cell::Null, Cell::Time),
            info.digest.into(),
            info.description.filter(|text| !text.is_empty()).into(),
        ]);
    }
    output(table, None, truncated, PageSource::Plain)
}

pub(crate) async fn download(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let payload = payload_of(request);
    // As it is: a name may begin or end with a space.
    let name = payload.get("name").and_then(serde_json::Value::as_str).filter(|name| !name.is_empty()).ok_or_else(|| bad_request("`name` names the object"))?;
    let destination = text_of(payload, "destination").ok_or_else(|| bad_request("`destination` names the file to write"))?;
    let store = open_store(connection, store_of(request)?).await?;
    let mut object = store.get(name).await.map_err(|error| {
        let text = error.to_string();
        if text.contains("not found") {
            BackendError::with_code("query.not_found", format!("the object `{name}` does not exist"))
        } else {
            BackendError::new(format!("cannot read the object `{name}`: {text}"))
        }
    })?;
    let destination = std::path::PathBuf::from(destination);
    // A name nobody can have prepared, opened only when nothing is there: a link put at the part file's name is not followed.
    let partial = destination.with_file_name(format!(".{}.tablex-part", nuid::next()));
    // Removes the part file when the download fails or is cancelled (the future is dropped).
    let mut guard = PartFile(Some(partial.clone()));
    let copied = async {
        let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&partial).await?;
        let bytes = tokio::io::copy(&mut object, &mut file).await?;
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        drop(file);
        tokio::fs::rename(&partial, &destination).await?;
        std::io::Result::Ok(bytes)
    }
    .await;
    match copied {
        Ok(bytes) => {
            guard.0 = None;
            let mut table = Table::new(&[("name", Kind::Text), ("bytes", Kind::Int), ("destination", Kind::Text)]);
            table.push(vec![name.into(), bytes.into(), destination.to_string_lossy().into_owned().into()]);
            output(table, Some(1), false, PageSource::Plain)
        }
        Err(error) => {
            Err(BackendError::with_code("query.failed", format!("cannot download `{name}` to {}: {error}", destination.display())))
        }
    }
}
