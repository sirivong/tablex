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

/// Where a download is written until it is whole: beside `destination`, under a name nobody can have prepared.
fn part_path(destination: &std::path::Path) -> std::path::PathBuf {
    destination.with_file_name(format!(".{}.tablex-part", nuid::next()))
}

/// Opened only when nothing is there, so a link put at the name is not followed.
async fn new_part_file(path: &std::path::Path) -> std::io::Result<tokio::fs::File> {
    tokio::fs::OpenOptions::new().write(true).create_new(true).open(path).await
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
    let name = store_of(request)?;
    open_store(connection, name).await?;
    let failed = |error: &dyn std::fmt::Display| BackendError::new(format!("cannot list the object store: {error}"));
    // Read here and not with the client's `list`: that gives the records without their messages, and an object written by the
    // `nats` tool has no time in its record (the year 1). The time its message was stored is when it was written.
    let stream = async_nats::jetstream::new(connection.client.clone()).get_stream(format!("OBJ_{name}")).await.map_err(|error| failed(&error))?;
    let consumer = stream
        .create_consumer(async_nats::jetstream::consumer::push::OrderedConfig {
            deliver_policy: async_nats::jetstream::consumer::DeliverPolicy::All,
            deliver_subject: connection.client.new_inbox(),
            filter_subject: format!("$O.{name}.M.>"),
            ..Default::default()
        })
        .await
        .map_err(|error| failed(&error))?;
    let mut pending = consumer.cached_info().num_pending;
    let mut records = consumer.messages().await.map_err(|error| failed(&error))?;
    let limit = page_rows(request.limit) as usize;
    let mut table = Table::new(&[
        ("name", Kind::Text),
        ("size", Kind::Int),
        ("chunks", Kind::Int),
        ("modified", Kind::Time),
        ("digest", Kind::Text),
        ("description", Kind::Text),
    ]);
    let mut truncated = false;
    while pending > 0 {
        let Some(record) = records.next().await else { break };
        let record = record.map_err(|error| failed(&error))?;
        let stored = record.info().map_err(|error| failed(&error))?;
        pending = stored.pending;
        let published = stored.published;
        let info: async_nats::jetstream::object_store::ObjectInfo = serde_json::from_slice(&record.payload).map_err(|error| failed(&error))?;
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
            Cell::Time(micros(info.modified.filter(|time| time.unix_timestamp() > 0).unwrap_or(published))),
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
    let partial = part_path(&destination);
    // Removes the part file when the download fails or is cancelled (the future is dropped).
    let mut guard = PartFile(Some(partial.clone()));
    let copied = async {
        let mut file = new_part_file(&partial).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_file_has_a_name_of_its_own_beside_the_destination() {
        let destination = std::path::Path::new("/downloads/report.csv");
        let (a, b) = (part_path(destination), part_path(destination));
        assert_ne!(a, b);
        assert_eq!(a.parent(), destination.parent());
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with('.') && name.ends_with(".tablex-part") && !name.contains("report"), "{name}");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_at_the_part_files_name_is_not_written_through() {
        let folder = tempfile::tempdir().unwrap();
        let (victim, link) = (folder.path().join("victim"), folder.path().join("link"));
        std::fs::write(&victim, "kept").unwrap();
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let error = crate::RUNTIME.block_on(new_part_file(&link)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "kept");
        // Nor a link to nothing, which would create it.
        let dangling = folder.path().join("dangling");
        std::os::unix::fs::symlink(folder.path().join("made"), &dangling).unwrap();
        assert!(crate::RUNTIME.block_on(new_part_file(&dangling)).is_err());
        assert!(!folder.path().join("made").exists());
    }
}
