//! GPUI workspace session: the tabs the shell had open, persisted so a relaunch restores order,
//! pins, the active tab, per-tab text and table filters, and collapsed tab groups.
//!
//! The session is one row of the app database (`<data dir>/tablex/tablex.db`, document kind
//! `session`, see [`engine_storage::documents`]). Before that it was
//! `<data dir>/tablex/gpui-workspace-session.json`: the first read moves that file in and leaves
//! it as it was (it is not written any more, so an older tablex still sees its last session).
//! The Swift app's `workspace-session.json` is never written (see `session.rs`, which stays a
//! read-only import used when there is no session at all).
//!
//! Format: versioned JSON with `serde(default)` on every field so older and newer sessions degrade
//! instead of failing. A write is one transaction of the database. A corrupted session is
//! reported to the caller and never aborts startup.

use crate::query_mode::QueryMode;
use serde::{Deserialize, Serialize};
use engine_storage::documents::{self, SESSION, SESSION_NAME};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Bump when the schema changes incompatibly; readers refuse newer files.
pub const SESSION_VERSION: u32 = 1;
/// Where a damaged session is moved to (kept, not destroyed).
const CORRUPT_NAME: &str = documents::SESSION_CORRUPT_NAME;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionTab {
    /// `welcome`, `query`, `connection`, `diagram` or `source`.
    pub kind: String,
    pub title: String,
    pub connection_id: String,
    pub database: String,
    pub schema: Option<String>,
    pub collection: String,
    pub query_mode: Option<QueryMode>,
    pub is_pinned: bool,
    pub sql: String,
    pub output_limit: i64,
    /// Applied WHERE / ORDER BY of a `sqlTable` tab (what paging re-runs).
    pub table_where: String,
    pub table_order_by: String,
    /// Unapplied editor text, stored only when it differs from the applied one.
    pub table_where_draft: Option<String>,
    pub table_order_by_draft: Option<String>,
    /// Filter-builder rules of a `sqlTable` tab (drafts included) and the
    /// WHERE text the builder last wrote (to detect a manual edit).
    pub table_filter_rules: Vec<crate::sql_filter::SqlFilterRule>,
    pub table_filter_where: Option<String>,
    /// Result columns hidden in the grid of a `sqlTable` tab.
    pub table_hidden_columns: Vec<String>,
    /// Result columns pinned to the left of the grid, in pin order.
    pub pinned_columns: Vec<crate::pinned_column::PinnedColumn>,
    /// The `.sql` file the tab is bound to.
    pub file_path: Option<String>,
    /// The file's text when the tab differs from it (else the tab's own text is the file's).
    pub file_saved: Option<String>,
    /// Pipeline of a `mongoAggregate` tab.
    pub aggregate: Option<SessionAggregate>,
    /// The FILTER, SORT and projection of a `mongoFind` tab and the query builder's state; absent in the
    /// session of an earlier release, and while the tab is what a new one is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mongo_query: Option<crate::mongo_query::SavedMongoQuery>,
    /// The schema object a `source` tab shows (its text is fetched again).
    pub source: Option<engine_driver_api::sql::SchemaObjectRef>,
}

/// What an Aggregate tab persists: the enabled pipeline text, the editor
/// mode and toggle, options (disabled stages included) and saved identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionAggregate {
    pub mode: crate::aggregate::EditorMode,
    pub preview: bool,
    pub text: String,
    pub options: crate::aggregate::AggregateOptions,
    pub name: Option<String>,
    pub saved_id: Option<String>,
}

impl Default for SessionAggregate {
    fn default() -> Self {
        Self {
            mode: crate::aggregate::EditorMode::Text,
            preview: true,
            text: "[]".into(),
            options: Default::default(),
            name: None,
            saved_id: None,
        }
    }
}

impl Default for SessionTab {
    fn default() -> Self {
        Self {
            kind: "query".into(),
            title: String::new(),
            connection_id: String::new(),
            database: String::new(),
            schema: None,
            collection: String::new(),
            query_mode: None,
            is_pinned: false,
            sql: String::new(),
            output_limit: crate::query::DEFAULT_OUTPUT_LIMIT,
            table_where: String::new(),
            table_order_by: String::new(),
            table_where_draft: None,
            table_order_by_draft: None,
            table_filter_rules: Vec::new(),
            table_filter_where: None,
            table_hidden_columns: Vec::new(),
            pinned_columns: Vec::new(),
            file_path: None,
            file_saved: None,
            aggregate: None,
            mongo_query: None,
            source: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionGroup {
    pub connection_id: String,
    pub database: String,
}

/// The nodes one connection's tree had open. Each node is kept as plain JSON and decoded one by
/// one, so a node a later version no longer knows is skipped instead of making the session unusable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionTree {
    pub connection_id: String,
    pub nodes: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GpuiSession {
    pub version: u32,
    /// Tabs in bar order.
    pub tabs: Vec<SessionTab>,
    /// Index into `tabs` of the active tab (of the focused pane).
    pub active: Option<usize>,
    pub collapsed_groups: Vec<SessionGroup>,
    /// Pane layout (tabs by index into `tabs`, split ratios, per-pane active
    /// tab and collapsed groups). Absent for one pane and in sessions that
    /// predate panes: every tab then lives in a single pane, `active` and
    /// `collapsed_groups` apply to it.
    pub panes: Option<crate::panes::PaneLayoutSpec>,
    /// Open nodes of the connection tree, per connection (filled by the app, not by the workspace).
    pub tree: Vec<SessionTree>,
}

impl Default for GpuiSession {
    fn default() -> Self {
        Self {
            version: SESSION_VERSION,
            tabs: Vec::new(),
            active: None,
            collapsed_groups: Vec::new(),
            panes: None,
            tree: Vec::new(),
        }
    }
}

/// What reading the session file produced.
#[derive(Debug)]
pub enum LoadOutcome {
    /// No session: callers fall back to the Swift import.
    Missing,
    Loaded(GpuiSession),
    /// The session is stored but cannot be used (damaged, or from a newer version); the message
    /// is user-facing. [`quarantine`] moves it aside.
    Unusable(String),
    /// The database could not be read (damaged, from a newer tablex, an old session file that
    /// could not be moved in); the message is user-facing. Nothing is moved aside.
    Failed(String),
}

/// The app database, `<data dir>/tablex/tablex.db`: where the session lives.
pub fn default_path() -> Option<PathBuf> {
    Some(engine_storage::app_db::default_path())
}

/// The session stored in the database at `path`.
pub fn load(path: &Path) -> LoadOutcome {
    let text = match documents::get(path, SESSION, SESSION_NAME) {
        Ok(Some(text)) => text,
        Ok(None) => return LoadOutcome::Missing,
        Err(error) => {
            return LoadOutcome::Failed(format!("Could not read the saved workspace: {error}"))
        }
    };
    match serde_json::from_str::<GpuiSession>(&text) {
        Ok(session) if session.version > SESSION_VERSION => LoadOutcome::Unusable(format!(
            "Saved workspace was written by a newer version (format {})",
            session.version
        )),
        Ok(session) => LoadOutcome::Loaded(session),
        Err(error) => LoadOutcome::Unusable(format!(
            "Saved workspace is corrupted and was ignored: {error}"
        )),
    }
}

/// Moves an unusable file aside so the next save does not destroy it silently, and says where it
/// went (`<name>.corrupt`, or `<name>.<unix seconds>-<n>.corrupt` when an earlier one is there:
/// never over it). `Err`: it could not be moved and is still in place. For files
/// (`settings.json`); the session has [`quarantine_session`].
pub fn quarantine(path: &Path) -> std::io::Result<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let with = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let mut target = with(".corrupt");
    let mut attempt = 0;
    while target.exists() {
        target = with(&format!(".{stamp}-{attempt}.corrupt"));
        attempt += 1;
    }
    std::fs::rename(path, &target)?;
    Ok(target)
}

/// Moves an unusable session aside (best effort, under another name in the same table) so the
/// next save does not destroy it silently.
pub fn quarantine_session(path: &Path) {
    let _ = documents::rename(path, SESSION, SESSION_NAME, CORRUPT_NAME);
}

/// Stores the encoded session in the database at `path` (one transaction).
pub fn save(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let text = std::str::from_utf8(bytes).map_err(std::io::Error::other)?;
    documents::put(path, SESSION, SESSION_NAME, text).map_err(std::io::Error::other)
}

/// Serializes once; the caller may hand the bytes to a background thread.
pub fn encode(session: &GpuiSession) -> Result<Vec<u8>, String> {
    serde_json::to_vec_pretty(session).map_err(|error| error.to_string())
}

/// Distinguishes the temp files of concurrent writes inside one process (`write_atomic`).
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomic file write: temp file next to the target, flushed, then renamed over it.
/// The temp name is unique per call (pid + monotonic counter), so concurrent
/// writers never share or truncate each other's temp file. For a file the user chose.
#[cfg(test)]
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_in(path, bytes, false)
}

/// [`write_atomic`] for what tablex keeps in its own folders (`settings.json`, the session): the
/// folder is created 0700 and the file 0600 from its creation on (Unix).
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_in(path, bytes, true)
}

fn write_atomic_in(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if private {
        engine_storage::private_fs::ensure_private_dir(dir)?;
    } else {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = dir.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file"),
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = if private {
            engine_storage::private_fs::private_file_options()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?
        } else {
            std::fs::File::create(&tmp)?
        };
        file.write_all(bytes)?;
        file.sync_all()?;
        replace_file(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// `std::fs::rename` over an existing file. On Windows two renames over one file at once refuse each
/// other with "access denied", again and again under load, so this process does them one at a time.
/// What another process or a scanner holds is retried for at most a second, then the error is the
/// caller's.
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
    const BUSY: [i32; 3] = [5, 32, 33];
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let mut first_refusal = None;
    loop {
        let result = {
            let _turn = cfg!(windows).then(|| locked(&ONE_AT_A_TIME));
            std::fs::rename(from, to)
        };
        match result {
            Err(error)
                if cfg!(windows)
                    && error.raw_os_error().is_some_and(|code| BUSY.contains(&code))
                    && first_refusal.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(1) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a [`SessionWriter`] write did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Written,
    /// Nothing to do: the file already holds these bytes, or a newer
    /// snapshot was written first (an older one must never overwrite it).
    Skipped,
}

#[derive(Default)]
struct Submitted {
    ticket: u64,
    /// Latest snapshot handed to a writer and not known to have failed.
    bytes: Option<Vec<u8>>,
}

#[derive(Default)]
struct OnDisk {
    /// Ticket of the snapshot currently on disk.
    ticket: u64,
    /// Bytes last written successfully.
    bytes: Option<Vec<u8>>,
}

/// Single ordered writer for the session. Every snapshot gets a ticket;
/// the stored session is only ever replaced by a snapshot newer than the one on disk,
/// and writes run one at a time, so a debounce write that finishes after a
/// quit-time write can no longer clobber it, and the "already saved" memory
/// is only set once the bytes really are on disk.
#[derive(Default)]
pub struct SessionWriter {
    /// The snapshots are rows of the app database (the session) instead of files
    /// (`settings.json`).
    database: bool,
    next_ticket: AtomicU64,
    submitted: Mutex<Submitted>,
    io: Mutex<OnDisk>,
}

impl SessionWriter {
    /// A writer of the session: [`save`] to the app database at the path it is given. (`default()`
    /// writes files atomically: `settings.json` uses that.)
    pub fn in_database() -> Self {
        Self {
            database: true,
            ..Self::default()
        }
    }

    fn persist(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if self.database {
            save(path, bytes)
        } else {
            write_private_atomic(path, bytes)
        }
    }

    /// Reserves the next ticket for `bytes`. `None` when identical bytes were
    /// already submitted and have not failed (nothing new to write).
    pub fn submit(&self, bytes: &[u8]) -> Option<u64> {
        let mut submitted = locked(&self.submitted);
        if submitted.bytes.as_deref() == Some(bytes) {
            return None;
        }
        let ticket = self.next_ticket.fetch_add(1, Ordering::SeqCst) + 1;
        submitted.ticket = ticket;
        submitted.bytes = Some(bytes.to_vec());
        Some(ticket)
    }

    /// Writes the snapshot of `ticket` (background path). Serialized with all
    /// other writes; skipped when a newer snapshot is already on disk. A
    /// failure forgets the submission so identical bytes are retried.
    pub fn write(&self, path: &Path, ticket: u64, bytes: &[u8]) -> std::io::Result<WriteOutcome> {
        let mut disk = locked(&self.io);
        if ticket < disk.ticket {
            return Ok(WriteOutcome::Skipped);
        }
        match self.persist(path, bytes) {
            Ok(()) => {
                disk.ticket = ticket;
                disk.bytes = Some(bytes.to_vec());
                Ok(WriteOutcome::Written)
            }
            Err(error) => {
                drop(disk);
                let mut submitted = locked(&self.submitted);
                if submitted.ticket == ticket {
                    submitted.bytes = None;
                }
                Err(error)
            }
        }
    }

    /// Quit-time write: blocks behind any in-flight write, then writes
    /// synchronously unless the file already holds exactly these bytes. Takes
    /// a ticket newer than every queued write, so those become no-ops.
    pub fn write_now(&self, path: &Path, bytes: &[u8]) -> std::io::Result<WriteOutcome> {
        let ticket = self.next_ticket.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut submitted = locked(&self.submitted);
            submitted.ticket = ticket;
            submitted.bytes = Some(bytes.to_vec());
        }
        let mut disk = locked(&self.io);
        if disk.bytes.as_deref() == Some(bytes) {
            disk.ticket = disk.ticket.max(ticket);
            return Ok(WriteOutcome::Skipped);
        }
        drop(disk);
        self.write(path, ticket, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_private_atomic_write_makes_a_0700_folder_and_a_0600_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tablex/settings.json");
        write_private_atomic(&path, b"{}").unwrap();
        write_private_atomic(&path, b"{\"a\":1}").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"a\":1}");
    }
    use engine_storage::app_db::FILE_NAME;

    /// A session text put straight into the database (a hand-edited or damaged one).
    fn plant(path: &Path, text: &str) {
        documents::put(path, SESSION, SESSION_NAME, text).unwrap();
    }

    /// What the database holds as the session.
    fn stored(path: &Path) -> Option<Vec<u8>> {
        documents::get(path, SESSION, SESSION_NAME).unwrap().map(String::into_bytes)
    }

    fn temp_dir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tablex-gpui-session-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample() -> GpuiSession {
        GpuiSession {
            tabs: vec![
                SessionTab {
                    kind: "query".into(),
                    title: "Report".into(),
                    connection_id: "c1".into(),
                    database: "app".into(),
                    is_pinned: true,
                    sql: "SELECT 1".into(),
                    output_limit: 50,
                    ..Default::default()
                },
                SessionTab {
                    kind: "query".into(),
                    title: "orders".into(),
                    collection: "orders".into(),
                    query_mode: Some(QueryMode::SqlTable),
                    table_where: "id > 3".into(),
                    table_order_by: "id DESC".into(),
                    ..Default::default()
                },
            ],
            active: Some(1),
            collapsed_groups: vec![SessionGroup {
                connection_id: "c1".into(),
                database: String::new(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn concurrent_atomic_writes_never_corrupt_or_mix_the_file() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        let payloads: Vec<Vec<u8>> = (0..8u8).map(|n| vec![b'a' + n; 256 * 1024]).collect();
        std::thread::scope(|scope| {
            for payload in &payloads {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..25 {
                        write_atomic(path, payload).expect("concurrent write succeeds");
                    }
                });
            }
        });
        let contents = std::fs::read(&path).unwrap();
        assert!(
            payloads.contains(&contents),
            "file is exactly one writer's payload, never a mix"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "no temp files left behind: {leftovers:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_target_that_cannot_be_replaced_fails_soon_and_leaves_no_temp_file() {
        let dir = temp_dir();
        // A folder where the file should be: Windows refuses the rename with "access denied" every time.
        let path = dir.join(FILE_NAME);
        std::fs::create_dir(&path).unwrap();
        let started = Instant::now();
        assert!(write_atomic(&path, b"state").is_err());
        assert!(started.elapsed() < Duration::from_secs(10), "the retry ends");
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, [FILE_NAME], "no temp file left behind");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_default_writer_writes_plain_files_the_database_writer_rows() {
        let dir = temp_dir();
        let file = dir.join("settings.json");
        SessionWriter::default().write_now(&file, b"{}").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"{}", "settings.json stays a file");
        let db = dir.join(FILE_NAME);
        SessionWriter::in_database().write_now(&db, b"{}").unwrap();
        assert_eq!(stored(&db).unwrap(), b"{}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_late_background_write_never_overwrites_the_quit_time_write() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        let writer = SessionWriter::in_database();
        let older = writer.submit(b"older").unwrap();
        // Quit-time write of a newer snapshot lands first...
        assert_eq!(writer.write_now(&path, b"newer").unwrap(), WriteOutcome::Written);
        // ...then the queued older write runs and is skipped.
        assert_eq!(writer.write(&path, older, b"older").unwrap(), WriteOutcome::Skipped);
        assert_eq!(stored(&path).unwrap(), b"newer");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quit_write_happens_even_when_identical_bytes_are_still_in_flight() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        let writer = SessionWriter::in_database();
        let ticket = writer.submit(b"state").unwrap();
        assert!(writer.submit(b"state").is_none(), "debounce path dedups");
        assert_eq!(stored(&path), None);
        assert_eq!(writer.write_now(&path, b"state").unwrap(), WriteOutcome::Written);
        assert_eq!(stored(&path).unwrap(), b"state");
        // The in-flight write is now a no-op and a second quit write is too.
        assert_eq!(writer.write(&path, ticket, b"state").unwrap(), WriteOutcome::Skipped);
        assert_eq!(writer.write_now(&path, b"state").unwrap(), WriteOutcome::Skipped);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_write_is_not_remembered_as_saved() {
        let dir = temp_dir();
        // The "directory" of the target is a regular file: every write fails.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let path = blocker.join(FILE_NAME);
        let writer = SessionWriter::in_database();
        let ticket = writer.submit(b"state").unwrap();
        assert!(writer.write(&path, ticket, b"state").is_err());
        assert!(
            writer.submit(b"state").is_some(),
            "identical bytes are retried after a failure"
        );
        // Quit-time write also still tries (and reports the failure).
        assert!(writer.write_now(&path, b"state").is_err());
        // Once the target is writable the very same bytes land.
        let good = dir.join("good").join(FILE_NAME);
        assert_eq!(writer.write_now(&good, b"state").unwrap(), WriteOutcome::Written);
        assert_eq!(stored(&good).unwrap(), b"state");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_background_and_quit_writes_leave_one_complete_snapshot() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        let writer = std::sync::Arc::new(SessionWriter::in_database());
        let snapshots: Vec<Vec<u8>> = (0..6u8).map(|n| vec![b'a' + n; 128 * 1024]).collect();
        std::thread::scope(|scope| {
            for snapshot in &snapshots {
                let (writer, path) = (writer.clone(), &path);
                scope.spawn(move || {
                    if let Some(ticket) = writer.submit(snapshot) {
                        writer.write(path, ticket, snapshot).unwrap();
                    }
                });
            }
        });
        let latest = vec![b'z'; 128 * 1024];
        writer.write_now(&path, &latest).unwrap();
        assert_eq!(stored(&path).unwrap(), latest, "quit snapshot wins");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn round_trips_through_the_database_and_leaves_one_file_family_only() {
        let dir = temp_dir();
        let path = dir.join("nested").join(FILE_NAME);
        let session = sample();
        let writer = SessionWriter::in_database();
        let bytes = encode(&session).unwrap();
        writer.write_now(&path, &bytes).unwrap();
        match load(&path) {
            LoadOutcome::Loaded(loaded) => assert_eq!(loaded, session),
            other => panic!("expected Loaded, got {other:?}"),
        }
        let mut names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.retain(|name| !name.starts_with(FILE_NAME));
        assert!(names.is_empty(), "no stray file next to the database: {names:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_corrupt_newer_and_unreadable_sessions_are_distinguished() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        assert!(matches!(load(&path), LoadOutcome::Missing));
        plant(&path, "{ not json");
        assert!(matches!(load(&path), LoadOutcome::Unusable(_)));
        plant(&path, r#"{"version": 99, "tabs": []}"#);
        assert!(matches!(load(&path), LoadOutcome::Unusable(message) if message.contains("newer")));
        quarantine_session(&path);
        assert!(matches!(load(&path), LoadOutcome::Missing));
        let kept = documents::get(&path, SESSION, CORRUPT_NAME).unwrap();
        assert_eq!(kept.as_deref(), Some(r#"{"version": 99, "tabs": []}"#), "moved aside, not destroyed");
        // A file that is not a database is a failure of the storage, not a damaged session: it is
        // reported and left alone.
        let broken = dir.join("broken").join(FILE_NAME);
        std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
        std::fs::write(&broken, vec![0xA5u8; 4096]).unwrap();
        assert!(matches!(load(&broken), LoadOutcome::Failed(message) if message.contains("left untouched")));
        quarantine_session(&broken);
        assert_eq!(std::fs::read(&broken).unwrap(), vec![0xA5u8; 4096]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_old_session_file_is_moved_in_once_and_left_as_it_was() {
        let dir = temp_dir();
        let old = dir.join("gpui-workspace-session.json");
        let text = serde_json::to_string(&sample()).unwrap();
        std::fs::write(&old, &text).unwrap();
        let db = dir.join(FILE_NAME);
        match load(&db) {
            LoadOutcome::Loaded(loaded) => assert_eq!(loaded, sample()),
            other => panic!("expected Loaded, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&old).unwrap(), text, "the old file is not touched");
        // A later save wins over the old file on every following start.
        let mut newer = sample();
        newer.active = Some(0);
        SessionWriter::in_database().write_now(&db, &encode(&newer).unwrap()).unwrap();
        match load(&db) {
            LoadOutcome::Loaded(loaded) => assert_eq!(loaded.active, Some(0)),
            other => panic!("expected Loaded, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&old).unwrap(), text);
        // A damaged old file is moved in as it is and reported where the session is read.
        let damaged = temp_dir();
        std::fs::write(damaged.join("gpui-workspace-session.json"), "{ not json").unwrap();
        assert!(matches!(load(&damaged.join(FILE_NAME)), LoadOutcome::Unusable(_)));
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(damaged).unwrap();
    }

    #[test]
    fn unknown_and_missing_fields_degrade_gracefully() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        plant(&path, r#"{"tabs":[{"title":"A","future_field":1}],"active":0,"extra":{}}"#);
        let LoadOutcome::Loaded(session) = load(&path) else {
            panic!("tolerant load");
        };
        assert_eq!(session.version, SESSION_VERSION);
        assert_eq!(session.tabs[0].title, "A");
        assert_eq!(session.tabs[0].kind, "query");
        assert_eq!(
            session.tabs[0].output_limit,
            crate::query::DEFAULT_OUTPUT_LIMIT
        );
        // Files written before the filter builder existed have no rule fields.
        assert!(session.tabs[0].table_filter_rules.is_empty());
        assert_eq!(session.tabs[0].table_filter_where, None);
        assert!(session.tabs[0].table_hidden_columns.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn filter_builder_rules_round_trip_and_tolerate_partial_rules() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        // A hand-trimmed / older rule: only some fields, an unknown extra one.
        plant(
            &path,
            r#"{"tabs":[{"title":"orders","query_mode":"sqlTable",
                "table_filter_rules":[{"id":4,"column":"id","mode":"between","value":"1","end_value":"9","future":true},
                                      {"column":"name","conjunction":"or","disabled":true}],
                "table_filter_where":"\"id\" BETWEEN 1 AND 9",
                "table_hidden_columns":["name","payload"]}]}"#,
        );
        let LoadOutcome::Loaded(session) = load(&path) else {
            panic!("tolerant load");
        };
        let rules = &session.tabs[0].table_filter_rules;
        assert_eq!(session.tabs[0].table_hidden_columns, ["name", "payload"]);
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].mode, crate::sql_filter::SqlFilterMode::Between);
        assert_eq!(rules[0].end_value, "9");
        assert_eq!(rules[1].mode, crate::sql_filter::SqlFilterMode::Equals);
        assert!(rules[1].disabled);
        assert_eq!(rules[1].conjunction, crate::sql_filter::SqlFilterConjunction::Or);
        plant(&path, &String::from_utf8(encode(&session).unwrap()).unwrap());
        let LoadOutcome::Loaded(again) = load(&path) else {
            panic!("reload");
        };
        assert_eq!(again, session);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Every value of `old` is at the same place in `new` (which may hold more).
    fn holds(new: &serde_json::Value, old: &serde_json::Value) -> bool {
        use serde_json::Value;
        match (new, old) {
            (Value::Object(new), Value::Object(old)) => old.iter().all(|(key, old)| new.get(key).is_some_and(|new| holds(new, old))),
            (Value::Array(new), Value::Array(old)) => new.len() == old.len() && new.iter().zip(old).all(|(new, old)| holds(new, old)),
            (new, old) => new == old,
        }
    }

    #[test]
    fn a_find_tab_keeps_its_query_and_the_session_of_an_earlier_release_loads() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);

        // The session 0.1.21 wrote: a find tab with no query of its own.
        plant(&path, include_str!("../../../fixtures/compat/mongo-find-query/session-v0.1.21.json"));
        let LoadOutcome::Loaded(old) = load(&path) else { panic!("0.1.21 session") };
        assert_eq!(old.tabs[0].mongo_query, None);
        assert_eq!(old.tabs[0].query_mode, Some(crate::query_mode::QueryMode::MongoFind));
        assert_eq!(old.tabs[1].table_filter_rules.len(), 1, "the rest of the file reads as before");
        // What a find tab starts with comes from the restore, and is what a new tab has.
        let mut state = crate::mongo_result::MongoResultState::new();
        assert_eq!(state.saved_query(), None);
        if let Some(query) = &old.tabs[0].mongo_query {
            state.restore_query(query);
        }
        assert_eq!((state.filter.as_str(), state.sort.as_str(), state.project.as_str()), ("{}", r#"{"_id":1}"#, ""));

        // The session 0.1.22 writes: the rules, groups, sort, projection and window come back, and what the file holds is still there
        // when the current code writes it again.
        let text = include_str!("../../../fixtures/compat/mongo-find-query/session-v0.1.22.json");
        plant(&path, text);
        let LoadOutcome::Loaded(session) = load(&path) else { panic!("0.1.22 session") };
        let query = session.tabs[0].mongo_query.clone().expect("the query of the find tab");
        assert_eq!(query.rules.len(), 3);
        assert_eq!(query.rules[1].children[0].field, "sku");
        assert_eq!(query.rules[2].children.len(), 2);
        assert_eq!(query.sort_keys[0].field, "total");
        assert_eq!(query.window, crate::mongo_query::MongoWindow { skip: 5, limit: Some(50) });
        state.restore_query(&query);
        assert_eq!(state.saved_query(), Some(query));
        let written: serde_json::Value = serde_json::from_slice(&encode(&session).unwrap()).unwrap();
        let fixture: serde_json::Value = serde_json::from_str(text).unwrap();
        assert!(holds(&written, &fixture), "{written:#}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn persisted_query_mode_strings_are_unchanged() {
        let modes = [
            "mongoFind",
            "mongoScript",
            "mongoAggregate",
            "sqlTable",
            "postgresTable",
            "sqliteTable",
            "someFutureMode",
        ];
        let tabs = modes
            .iter()
            .map(|mode| format!(r#"{{"title":"t","query_mode":"{mode}"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        plant(&path, &format!(r#"{{"tabs":[{tabs}]}}"#));
        let LoadOutcome::Loaded(session) = load(&path) else {
            panic!("load");
        };
        for (tab, expected) in session.tabs.iter().zip(modes) {
            assert_eq!(tab.query_mode.as_ref().map(QueryMode::as_str), Some(expected));
        }
        assert_eq!(session.tabs[6].query_mode, Some(QueryMode::Unknown("someFutureMode".into())));
        // Saved JSON carries exactly the same strings.
        let saved: serde_json::Value = serde_json::from_slice(&encode(&session).unwrap()).unwrap();
        for (tab, expected) in saved["tabs"].as_array().unwrap().iter().zip(modes) {
            assert_eq!(tab["query_mode"], expected);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn default_path_is_the_app_database_never_the_swift_session() {
        let path = default_path().expect("a data dir exists");
        assert!(path.ends_with("tablex/tablex.db"));
        assert_eq!(path, engine_storage::app_db::default_path());
    }
}
