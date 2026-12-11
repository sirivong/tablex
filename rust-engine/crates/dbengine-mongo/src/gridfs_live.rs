//! `mongo.gridfs` against a real server, through the driver's own exports (the JSON a host sends). Opt-in: set
//! `TABLEX_TEST_MONGO_GRIDFS_URI` to a disposable `mongod` (a `mongo:7` or `mongo:8` container named `tablex-gridfs-*`) and run
//! `cargo nextest run -p dbengine-mongo --features abi-v2 --run-ignored only live_gridfs`.

use crate::ffi::*;
use crate::gridfs::PART_SUFFIX;
use sha2::{Digest, Sha256};
use std::ffi::{c_char, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

type Export = unsafe extern "C" fn(u64, *const c_char) -> *mut c_char;

fn call(function: Export, connection: u64, request: serde_json::Value) -> serde_json::Value {
    let request = CString::new(request.to_string()).unwrap();
    let response = unsafe { function(connection, request.as_ptr()) };
    let text = unsafe { CStr::from_ptr(response) }.to_str().unwrap().to_owned();
    unsafe { dbengine_free_string(response) };
    serde_json::from_str(&text).unwrap()
}

/// A connection to the test server and a database of its own, dropped (with the temp folder) when the test ends.
struct Live {
    id: u64,
    database: String,
    dir: PathBuf,
    next: AtomicU64,
}

impl Live {
    fn start(name: &str) -> Self {
        let uri = std::env::var("TABLEX_TEST_MONGO_GRIDFS_URI").expect("TABLEX_TEST_MONGO_GRIDFS_URI");
        unsafe { dbengine_free_string(dbengine_init()) };
        let request = CString::new(serde_json::json!({ "uri": uri }).to_string()).unwrap();
        let response = unsafe { dbengine_connect(request.as_ptr()) };
        let connected: serde_json::Value = serde_json::from_str(unsafe { CStr::from_ptr(response) }.to_str().unwrap()).unwrap();
        unsafe { dbengine_free_string(response) };
        let id = connected["value"]["connection_id"].as_u64().unwrap_or_else(|| panic!("connect: {connected}"));
        let dir = std::env::temp_dir().join(format!("tablex-gridfs-live-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { id, database: format!("tablex_gridfs_{}_{name}", std::process::id()), dir, next: AtomicU64::new(1) }
    }

    fn operation(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// One GridFS request: `fields` is the action and its arguments.
    fn gridfs(&self, bucket: &str, read_only: bool, operation: u64, fields: serde_json::Value) -> serde_json::Value {
        let mut request = serde_json::json!({ "operation_id": operation, "database": self.database, "bucket": bucket, "read_only": read_only });
        request.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        call(dbengine_mongo_gridfs, self.id, request)
    }

    fn ok(&self, bucket: &str, fields: serde_json::Value) -> serde_json::Value {
        let reply = self.gridfs(bucket, false, self.operation(), fields);
        assert_eq!(reply["ok"], true, "{reply}");
        reply["value"].clone()
    }

    fn upload(&self, bucket: &str, path: &Path, name: &str, content_type: Option<&str>) -> serde_json::Value {
        self.ok(bucket, serde_json::json!({ "action": "upload", "source": path, "filename": name, "content_type": content_type }))
    }

    fn list(&self, bucket: &str, fields: serde_json::Value) -> serde_json::Value {
        let mut request = serde_json::json!({ "action": "list" });
        request.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        self.ok(bucket, request)
    }

    fn names(&self, listing: &serde_json::Value) -> Vec<String> {
        listing["files"].as_array().unwrap().iter().map(|file| file["filename"].as_str().unwrap().to_owned()).collect()
    }

    /// How many documents of a collection of the test database match `filter`.
    fn count(&self, collection: &str, filter: serde_json::Value) -> u64 {
        let reply = call(dbengine_mongo_command, self.id, serde_json::json!({ "operation_id": self.operation(), "database": self.database, "command": { "count": collection, "query": filter }, "read_only": true }));
        assert_eq!(reply["ok"], true, "{reply}");
        let n = &reply["value"]["reply"]["n"];
        n.as_u64().or_else(|| n["$numberInt"].as_str().and_then(|n| n.parse().ok())).unwrap_or_else(|| panic!("{reply}"))
    }

    fn file(&self, name: &str, length: u64, seed: u64) -> PathBuf {
        let path = self.dir.join(name);
        write_noise(&path, length, seed);
        path
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let request = serde_json::json!({ "operation_id": 9_999, "kind": "drop_database", "database": self.database, "object": null, "identity": null, "payload": null });
        drop(call(dbengine_mutate, self.id, request));
        unsafe { dbengine_free_string(dbengine_disconnect(self.id)) };
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `length` bytes of a repeatable noise (a 30 MB file of one repeated byte would hide a swapped chunk).
fn write_noise(path: &Path, length: u64, seed: u64) {
    use std::io::Write;
    let mut state = seed | 1;
    let mut file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut left = length;
    let mut block = vec![0u8; 1 << 20];
    while left > 0 {
        for byte in block.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = (state >> 24) as u8;
        }
        let take = left.min(block.len() as u64) as usize;
        file.write_all(&block[..take]).unwrap();
        left -= take as u64;
    }
}

fn sha(path: &Path) -> String {
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path).unwrap(), &mut hasher).unwrap();
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn parts_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).filter(|name| name.ends_with(PART_SUFFIX)).collect()
}

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

#[test]
#[ignore = "needs TABLEX_TEST_MONGO_GRIDFS_URI pointing at a disposable mongod"]
fn live_gridfs_upload_list_filter_sort_page_preview_download_rename_delete() {
    use base64::Engine;
    let live = Live::start("e2e");
    let png = live.dir.join("photo.png");
    std::fs::write(&png, base64::engine::general_purpose::STANDARD.decode(PNG).unwrap()).unwrap();
    let text = live.dir.join("readme.txt");
    std::fs::write(&text, "line one\nline two\n".repeat(100)).unwrap();
    let empty = live.dir.join("empty.dat");
    std::fs::write(&empty, b"").unwrap();
    let big = live.file("big.bin", 30 * 1024 * 1024, 7);
    let small = live.file("small.bin", 1_000, 11);

    // Upload: several files, a 30 MB one among them; the reply says the id and the length.
    let mut ids = std::collections::BTreeMap::new();
    let uploads: [(&str, &Path, Option<&str>); 8] = [
        ("readme.txt", &text, Some("text/plain")),
        ("photo.png", &png, Some("image/png")),
        ("Report-2026.CSV", &small, None),
        ("big.bin", &big, Some("application/octet-stream")),
        ("empty.dat", &empty, None),
        ("\u{fc}n\u{ef}.txt", &small, None),
        ("a-b.txt", &small, None),
        ("a.b.txt", &small, None),
    ];
    for (name, path, content_type) in uploads {
        let reply = live.upload("fs", path, name, content_type);
        assert_eq!(reply["length"], std::fs::metadata(path).unwrap().len(), "{name}");
        ids.insert(name, reply["id"].clone());
    }

    // The bucket is a navigator row, and its two collections stay listed beside it.
    let request = CString::new(serde_json::json!({ "parent": null, "database": live.database, "cursor": null, "limit": 100 }).to_string()).unwrap();
    let response = unsafe { dbengine_list_nav_nodes(live.id, request.as_ptr()) };
    let nodes: serde_json::Value = serde_json::from_str(unsafe { CStr::from_ptr(response) }.to_str().unwrap()).unwrap();
    unsafe { dbengine_free_string(response) };
    let rows: Vec<(String, String)> = nodes["value"]["nodes"].as_array().unwrap().iter().map(|node| (node["kind"].as_str().unwrap().to_owned(), node["label"].as_str().unwrap().to_owned())).collect();
    assert!(rows.contains(&("bucket".into(), "fs".into())), "{rows:?}");
    assert!(rows.contains(&("collection".into(), "fs.files".into())) && rows.contains(&("collection".into(), "fs.chunks".into())), "{rows:?}");

    // List: everything, with its metadata, and the total.
    let all = live.list("fs", serde_json::json!({ "limit": 100 }));
    assert_eq!((all["total"].as_u64(), all["total_exact"].as_bool()), (Some(8), Some(true)));
    let by_name = live.names(&all);
    let mut sorted = by_name.clone();
    sorted.sort();
    assert_eq!(by_name, sorted, "sorted by filename, in the server's byte order");
    let png_entry = all["files"].as_array().unwrap().iter().find(|file| file["filename"] == "photo.png").unwrap();
    assert_eq!((png_entry["content_type"].as_str(), png_entry["metadata"].as_str()), (Some("image/png"), Some(r#"{"contentType":"image/png"}"#)));
    assert_eq!(png_entry["id"], ids["photo.png"]);

    // Sort by size and by date, both ways.
    let by_size = live.names(&live.list("fs", serde_json::json!({ "sort": "size", "limit": 100 })));
    assert_eq!((by_size.first().map(String::as_str), by_size.last().map(String::as_str)), (Some("empty.dat"), Some("big.bin")));
    let by_size_desc = live.names(&live.list("fs", serde_json::json!({ "sort": "size", "descending": true, "limit": 100 })));
    assert_eq!(by_size_desc.first().map(String::as_str), Some("big.bin"));
    let by_date = live.names(&live.list("fs", serde_json::json!({ "sort": "date", "limit": 100 })));
    assert_eq!(by_date, ["readme.txt", "photo.png", "Report-2026.CSV", "big.bin", "empty.dat", "\u{fc}n\u{ef}.txt", "a-b.txt", "a.b.txt"], "uploaded order");
    let by_date_desc = live.names(&live.list("fs", serde_json::json!({ "sort": "date", "descending": true, "limit": 100 })));
    assert_eq!(by_date_desc, by_date.iter().rev().cloned().collect::<Vec<_>>());

    // Pages: no file twice, none missing, and the total on every page (also past the end).
    let mut paged = Vec::new();
    for offset in [0, 3, 6, 9] {
        let page = live.list("fs", serde_json::json!({ "offset": offset, "limit": 3 }));
        assert_eq!(page["total"], 8, "offset {offset}");
        paged.extend(live.names(&page));
    }
    assert_eq!(paged, by_name);

    // Filter: a case-insensitive literal substring, matched by the server.
    assert_eq!(live.names(&live.list("fs", serde_json::json!({ "name": "REPORT" }))), ["Report-2026.CSV"]);
    let dotted = live.list("fs", serde_json::json!({ "name": "a.b" }));
    assert_eq!((live.names(&dotted), dotted["total"].as_u64()), (vec!["a.b.txt".to_owned()], Some(1)), "the dot is a dot");
    assert_eq!(live.list("fs", serde_json::json!({ "name": "nothing like this" }))["total"], 0);

    // Preview: a bounded prefix of a big file, a whole small one; a prefix is not the file.
    let preview = live.dir.join("preview.bin");
    let head = live.ok("fs", serde_json::json!({ "action": "download", "id": ids["big.bin"], "destination": preview, "max_bytes": 1_000_000 }));
    assert_eq!((head["bytes"].as_u64(), head["truncated"].as_bool(), head["length"].as_u64()), (Some(1_000_000), Some(true), Some(30 * 1024 * 1024)));
    assert_eq!(std::fs::read(&preview).unwrap(), std::fs::read(&big).unwrap()[..1_000_000]);
    let whole = live.dir.join("photo-back.png");
    let reply = live.ok("fs", serde_json::json!({ "action": "download", "id": ids["photo.png"], "destination": whole, "max_bytes": 2_000_000 }));
    assert_eq!(reply["truncated"], false);
    assert_eq!(sha(&whole), sha(&png));
    let none = live.dir.join("empty-back.dat");
    let reply = live.ok("fs", serde_json::json!({ "action": "download", "id": ids["empty.dat"], "destination": none }));
    assert_eq!((reply["bytes"].as_u64(), reply["truncated"].as_bool()), (Some(0), Some(false)));
    assert_eq!(std::fs::metadata(&none).unwrap().len(), 0);

    // Download: the 30 MB file back, watched while it comes, and the same bytes.
    let back = live.dir.join("big-back.bin");
    let operation = live.operation();
    let connection = live.id;
    let watcher = std::thread::spawn(move || {
        let mut seen = Vec::new();
        loop {
            let reply = call(dbengine_mongo_gridfs, connection, serde_json::json!({ "action": "progress", "target": operation }));
            let (bytes, running) = (reply["value"]["bytes"].as_u64().unwrap(), reply["value"]["running"].as_bool().unwrap());
            if running {
                seen.push(bytes);
            } else if !seen.is_empty() {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let reply = live.gridfs("fs", false, operation, serde_json::json!({ "action": "download", "id": ids["big.bin"], "destination": back }));
    assert_eq!(reply["ok"], true, "{reply}");
    let seen = watcher.join().unwrap();
    assert!(seen.windows(2).all(|pair| pair[0] <= pair[1]), "progress only grows: {seen:?}");
    assert_eq!(sha(&back), sha(&big), "the downloaded 30 MB are the uploaded 30 MB");
    assert!(parts_in(&live.dir).is_empty());

    // Rename.
    live.ok("fs", serde_json::json!({ "action": "rename", "id": ids["readme.txt"], "new_name": "notes.txt" }));
    assert_eq!(live.names(&live.list("fs", serde_json::json!({ "name": "notes" }))), ["notes.txt"]);
    assert!(live.list("fs", serde_json::json!({ "name": "readme" }))["files"].as_array().unwrap().is_empty());
    let missing = live.gridfs("fs", false, live.operation(), serde_json::json!({ "action": "rename", "id": { "$oid": "64b64c8f9d3a4a0c1c2d3e4f" }, "new_name": "x" }));
    assert_eq!((missing["ok"].as_bool(), missing["error"]["code"].as_str()), (Some(false), Some("query.failed")), "{missing}");

    // A read-only request reads, and changes nothing.
    let (files_before, chunks_before) = (live.count("fs.files", serde_json::json!({})), live.count("fs.chunks", serde_json::json!({})));
    for fields in [
        serde_json::json!({ "action": "upload", "source": small, "filename": "refused.bin" }),
        serde_json::json!({ "action": "delete", "ids": [ids["a-b.txt"]] }),
        serde_json::json!({ "action": "rename", "id": ids["a-b.txt"], "new_name": "refused.txt" }),
    ] {
        let reply = live.gridfs("fs", true, live.operation(), fields.clone());
        assert_eq!((reply["ok"].as_bool(), reply["error"]["code"].as_str()), (Some(false), Some(engine_driver_api::sql::codes::QUERY_READ_ONLY_VIOLATION)), "{fields}: {reply}");
    }
    assert_eq!((live.count("fs.files", serde_json::json!({})), live.count("fs.chunks", serde_json::json!({}))), (files_before, chunks_before));
    let reading = live.gridfs("fs", true, live.operation(), serde_json::json!({ "action": "list" }));
    assert_eq!(reading["ok"], true);

    // Delete: the files and their chunks are gone, the others stay.
    let big_chunks = live.count("fs.chunks", serde_json::json!({ "files_id": ids["big.bin"] }));
    assert_eq!(big_chunks, (30 * 1024 * 1024u64).div_ceil(261_120));
    let reply = live.ok("fs", serde_json::json!({ "action": "delete", "ids": [ids["big.bin"], ids["photo.png"], { "$oid": "64b64c8f9d3a4a0c1c2d3e4f" }] }));
    assert_eq!(reply["deleted"], 2);
    assert_eq!(reply["errors"].as_array().unwrap().len(), 1, "an id that is not a file is reported, the rest are deleted: {reply}");
    assert_eq!(live.count("fs.files", serde_json::json!({ "_id": ids["big.bin"] })), 0);
    assert_eq!(live.count("fs.chunks", serde_json::json!({ "files_id": ids["big.bin"] })), 0);
    assert_eq!(live.count("fs.chunks", serde_json::json!({ "files_id": ids["photo.png"] })), 0);
    assert_eq!(live.list("fs", serde_json::json!({}))["total"], 6);
    // Downloading what was deleted fails, and leaves nothing behind.
    let gone = live.dir.join("gone.bin");
    let reply = live.gridfs("fs", false, live.operation(), serde_json::json!({ "action": "download", "id": ids["big.bin"], "destination": gone }));
    assert_eq!(reply["ok"], false);
    assert!(!gone.exists() && parts_in(&live.dir).is_empty());

    // Another bucket is its own listing.
    live.upload("photos", &small, "p1.jpg", Some("image/jpeg"));
    assert_eq!(live.names(&live.list("photos", serde_json::json!({}))), ["p1.jpg"]);
    assert_eq!(live.list("fs", serde_json::json!({}))["total"], 6);
}

/// The transfer is cancelled as soon as it has moved a byte.
fn cancel_when_moving(live: &Live, operation: u64, request: serde_json::Value) -> serde_json::Value {
    let connection = live.id;
    let canceller = std::thread::spawn(move || {
        let started = std::time::Instant::now();
        loop {
            let reply = call(dbengine_mongo_gridfs, connection, serde_json::json!({ "action": "progress", "target": operation }));
            if reply["value"]["bytes"].as_u64().unwrap_or(0) > 0 || started.elapsed() > Duration::from_secs(60) {
                let cancel = call(dbengine_cancel_operation, connection, serde_json::json!({ "operation_id": operation }));
                assert_eq!(cancel["ok"], true, "{cancel}");
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let reply = live.gridfs("fs", false, operation, request);
    canceller.join().unwrap();
    reply
}

#[test]
#[ignore = "needs TABLEX_TEST_MONGO_GRIDFS_URI pointing at a disposable mongod"]
fn live_gridfs_cancelling_a_download_leaves_no_file_and_the_file_stays() {
    let live = Live::start("cancel_down");
    let big = live.file("big.bin", 200 * 1024 * 1024, 3);
    let id = live.upload("fs", &big, "big.bin", None)["id"].clone();
    let target = live.dir.join("out.bin");
    // Cancelled once bytes flow: nothing at the destination, not even the partial file.
    let reply = cancel_when_moving(&live, live.operation(), serde_json::json!({ "action": "download", "id": id, "destination": target }));
    assert_eq!((reply["ok"].as_bool(), reply["error"]["code"].as_str()), (Some(false), Some("query.cancelled")), "{reply}");
    assert!(!target.exists(), "no file at the destination");
    assert!(parts_in(&live.dir).is_empty(), "no partial file");
    // An older file at the destination is not touched either.
    std::fs::write(&target, b"older").unwrap();
    let reply = cancel_when_moving(&live, live.operation(), serde_json::json!({ "action": "download", "id": id, "destination": target }));
    assert_eq!(reply["error"]["code"], "query.cancelled", "{reply}");
    assert_eq!(std::fs::read(&target).unwrap(), b"older");
    assert!(parts_in(&live.dir).is_empty());
    // A cancel that came before the call stops it before it starts.
    let operation = live.operation();
    assert_eq!(call(dbengine_cancel_operation, live.id, serde_json::json!({ "operation_id": operation }))["ok"], true);
    let early = live.dir.join("early.bin");
    let reply = live.gridfs("fs", false, operation, serde_json::json!({ "action": "download", "id": id, "destination": early }));
    assert_eq!(reply["error"]["code"], "query.cancelled", "{reply}");
    assert!(!early.exists() && parts_in(&live.dir).is_empty());
    // The file is still whole in the bucket.
    let whole = live.dir.join("whole.bin");
    live.ok("fs", serde_json::json!({ "action": "download", "id": id, "destination": whole }));
    assert_eq!(sha(&whole), sha(&big));
}

#[test]
#[ignore = "needs TABLEX_TEST_MONGO_GRIDFS_URI pointing at a disposable mongod"]
fn live_gridfs_cancelling_an_upload_leaves_neither_a_file_nor_chunks() {
    let live = Live::start("cancel_up");
    let big = live.file("big.bin", 200 * 1024 * 1024, 5);
    let reply = cancel_when_moving(&live, live.operation(), serde_json::json!({ "action": "upload", "source": big, "filename": "big.bin" }));
    assert_eq!((reply["ok"].as_bool(), reply["error"]["code"].as_str()), (Some(false), Some("query.cancelled")), "{reply}");
    assert_eq!(live.count("fs.files", serde_json::json!({})), 0);
    assert_eq!(live.count("fs.chunks", serde_json::json!({})), 0, "the chunks written before the cancel are removed");
    assert_eq!(live.list("fs", serde_json::json!({}))["total"], 0);
}
