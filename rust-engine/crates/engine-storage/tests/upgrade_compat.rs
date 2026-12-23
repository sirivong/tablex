//! Upgrade compatibility of the app database file itself: the `tablex.db` of every earlier release
//! (`fixtures/compat/<version>/tablex/tablex.db`, made-up data, see `fixtures/compat/README.md`)
//! is opened by this build and must come out with every row it had, a schema that only grew, and
//! a `min_reader_version` that leaves the release that wrote it able to read it again (a user who
//! goes back). What the rows mean to the stores and the app is checked where those live
//! (`engine-connect/tests/upgrade_compat.rs`, `tablex-gpui`'s `upgrade_compat`).

use engine_storage::app_db::{self, AppDbError};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The releases whose fixture sets are checked. Append the version when its fixtures are added.
const VERSIONS: &[&str] = &["v0.1.10", "v0.1.11", "v0.1.12", "v0.1.13", "v0.1.14", "v0.1.15", "v0.1.16", "v0.1.17", "v0.1.18", "v0.1.19", "v0.1.20", "v0.1.21", "v0.1.22", "v0.1.23", "v0.1.24", "v0.1.25", "v0.1.26"];

/// Whether a set was written by `first` or later.
fn since(version: &str, first: &str) -> bool {
    VERSIONS.iter().position(|known| *known == version) >= VERSIONS.iter().position(|known| *known == first)
}

/// The sets written before 0.1.16, which have none of the tables of migrations 9 to 11.
fn before_0_1_16() -> impl Iterator<Item = &'static &'static str> {
    VERSIONS.iter().filter(|version| !since(version, "v0.1.16"))
}

fn fixture_db(version: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/compat")
        .join(version)
        .join("tablex")
        .join(app_db::FILE_NAME)
}

/// A private copy of the fixture (opening migrates and writes the log files beside it).
fn copy_of(version: &str) -> (tempfile::TempDir, PathBuf) {
    let source = fixture_db(version);
    assert!(source.is_file(), "{version}: missing fixture {}", source.display());
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join(app_db::FILE_NAME);
    std::fs::copy(&source, &copy).unwrap();
    (dir, copy)
}

type Rows = Vec<Vec<String>>;

/// The column names of every table, in order.
fn columns(path: &Path) -> BTreeMap<String, Vec<String>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    names
        .into_iter()
        .map(|name| {
            let found = conn
                .prepare(&format!("SELECT name FROM pragma_table_info('{name}') ORDER BY cid"))
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            (name, found)
        })
        .collect()
}

/// Every row of every table, as text, in primary-key order of the table's own scan.
fn dump(path: &Path) -> BTreeMap<String, Rows> {
    dump_columns(path, None)
}

/// [`dump`], reading only the columns `only` lists for a table (the columns it had before a
/// migration added some).
fn dump_columns(path: &Path, only: Option<&BTreeMap<String, Vec<String>>>) -> BTreeMap<String, Rows> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    names
        .into_iter()
        .map(|name| {
            let selected = only
                .and_then(|only| only.get(&name))
                .map_or("*".to_owned(), |columns| columns.iter().map(|column| format!("\"{column}\"")).collect::<Vec<_>>().join(", "));
            let mut statement = conn.prepare(&format!("SELECT {selected} FROM \"{name}\"")).unwrap();
            let columns = statement.column_count();
            let mut rows: Rows = statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|index| row.get::<_, Value>(index).map(|value| format!("{value:?}")))
                        .collect()
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            rows.sort();
            (name, rows)
        })
        .collect()
}

/// `(type, name) -> sql` of the schema objects a migration created.
fn schema(path: &Path) -> BTreeMap<(String, String), String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut statement = conn
        .prepare("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'")
        .unwrap();
    let objects = statement
        .query_map([], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    objects
}

fn user_version(path: &Path) -> u32 {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap()
}

fn min_reader_version(path: &Path) -> u32 {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.query_row("SELECT value FROM meta WHERE key = 'min_reader_version'", [], |row| row.get::<_, String>(0))
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn the_fixtures_hold_every_kind_of_row_they_are_meant_to() {
    for version in VERSIONS {
        let (_dir, path) = copy_of(version);
        let rows = dump(&path);
        for table in [
            "secrets",
            "saved_connections",
            "projects",
            "project_connection_memberships",
            "query_history",
            "saved_aggregates",
            "connection_view_state",
            "pinned_nodes",
            "documents",
            "assistant_conversations",
            "imports",
            "meta",
        ] {
            let count = rows.get(table).map_or(0, Vec::len);
            assert!(count > 0, "{version}: the fixture has no row in `{table}`");
        }
        // What 0.1.16 added (migrations 9 to 11): its set holds a row in each, the earlier sets have no such table.
        for table in ["ssh_profiles", "tasks", "task_runs", "virtual_keys"] {
            let count = rows.get(table).map(Vec::len);
            assert_eq!(count.is_some_and(|count| count > 0), since(version, "v0.1.16"), "{version}: `{table}`");
            assert_eq!(count.is_some(), since(version, "v0.1.16"), "{version}: `{table}` exists");
        }
    }
}

#[test]
fn opening_an_earlier_database_keeps_every_row_and_only_adds_schema() {
    for version in VERSIONS {
        let (_dir, path) = copy_of(version);
        let before = dump(&path);
        let columns_before = columns(&path);
        let schema_before = schema(&path);
        let written_by = user_version(&path);
        assert!(written_by <= app_db::SCHEMA_VERSION, "{version}: written by a newer schema ({written_by})");

        drop(app_db::open(&path).unwrap_or_else(|error| panic!("{version}: {error}")));

        assert_eq!(user_version(&path), app_db::SCHEMA_VERSION, "{version}: migrated to the current schema");
        // A migration may add (nullable) columns to a table; the columns it had keep every value.
        let after = dump_columns(&path, Some(&columns_before));
        for (table, rows) in &before {
            assert_eq!(after.get(table), Some(rows), "{version}: the rows of `{table}` changed on open");
        }
        // Where columns came in, they are empty: nothing was made up for a row of an older release
        // (but the kind, which is read from the statement).
        let grown = columns(&path);
        for (table, was) in &columns_before {
            assert!(grown[table].starts_with(was), "{version}: `{table}` lost or moved a column");
        }
        // A shipped migration is never edited: what the earlier release created is still created
        // the same way by a fresh database of this build.
        let fresh_dir = tempfile::tempdir().unwrap();
        let fresh = fresh_dir.path().join(app_db::FILE_NAME);
        drop(app_db::open(&fresh).unwrap());
        let fresh_schema = schema(&fresh);
        for (object, sql) in &schema_before {
            let fresh = fresh_schema.get(object).unwrap_or_else(|| panic!("{version}: {object:?} is gone"));
            if object.0 == "table" && columns_before.contains_key(&object.1) && columns(&fresh_dir.path().join(app_db::FILE_NAME))[&object.1].len() > columns_before[&object.1].len() {
                // A table a later migration added columns to: its text is the old one, grown at the end.
                let old_body = sql.trim_end().trim_end_matches(')');
                assert!(fresh.starts_with(old_body), "{version}: {object:?} is not created as it was");
            } else {
                assert_eq!(fresh, sql, "{version}: {object:?} is not created as it was");
            }
        }
        // Opened again nothing moves.
        let settled = dump(&path);
        drop(app_db::open(&path).unwrap());
        assert_eq!(dump(&path), settled, "{version}: a second open changed rows");
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let check: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0)).unwrap();
        assert_eq!(check, "ok", "{version}");
    }
}

/// The way back: a user who goes back to the release that wrote the file must still be able to
/// open it after this build has been at it. The release reads a database whose `user_version` is
/// above its own when `meta.min_reader_version` is at most its own schema version. A migration
/// that raises it above the previous release's version fails here: raise it on purpose only (and
/// say so in the release notes).
#[test]
fn the_release_that_wrote_the_database_can_still_read_it_after_this_build_opened_it() {
    for version in VERSIONS {
        let (_dir, path) = copy_of(version);
        let written_by = user_version(&path);
        let minimum_before = min_reader_version(&path);
        drop(app_db::open(&path).unwrap());
        let minimum_after = min_reader_version(&path);
        assert_eq!(minimum_after, minimum_before, "{version}: opening raised min_reader_version");
        assert!(minimum_after <= written_by, "{version}: {version} could not read the database any more ({minimum_after} > {written_by})");
    }
}

#[test]
fn a_database_from_a_newer_release_is_refused_untouched_and_a_damaged_one_is_not_replaced() {
    let (_dir, path) = copy_of(VERSIONS[0]);
    // A newer release that the older code cannot work with.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute("UPDATE meta SET value = ?1 WHERE key = 'min_reader_version'", [(app_db::SCHEMA_VERSION + 1).to_string()]).unwrap();
        conn.pragma_update(None, "user_version", app_db::SCHEMA_VERSION + 1).unwrap();
    }
    let before = dump(&path);
    assert!(matches!(app_db::open(&path), Err(AppDbError::Newer { found, .. }) if found == app_db::SCHEMA_VERSION + 1));
    assert_eq!(dump(&path), before);

    let damaged = path.with_file_name("damaged.db");
    std::fs::write(&damaged, vec![0xA5u8; 8192]).unwrap();
    assert!(app_db::open(&damaged).is_err());
    assert_eq!(std::fs::read(&damaged).unwrap(), vec![0xA5u8; 8192], "a file that is not a database is left as it is");
}

/// The query history of an earlier release after the migration that gave it a status, an error, a
/// duration and a kind: every old row loads, as a run that worked with nothing made up, and the
/// manager's searches find it.
#[test]
fn the_query_history_of_an_earlier_release_loads_and_is_searched_after_the_migration() {
    use engine_storage::history::{self, HistoryFilter, StatusFilter};
    for version in VERSIONS {
        let (_dir, path) = copy_of(version);
        let before = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let total: i64 = before.query_row("SELECT COUNT(*) FROM query_history", [], |row| row.get(0)).unwrap();
        assert!(total > 0, "{version}");
        drop(before);

        let conn = app_db::open(&path).unwrap();
        let all = history::search_in(&conn, &HistoryFilter::default(), None, 1000).unwrap();
        assert_eq!(all.len() as i64, total, "{version}: every row loads");
        // v0.1.12 on wrote the status, the duration and the kind itself (a failed run keeps its error).
        let writes_status = VERSIONS.iter().position(|known| known == version) >= VERSIONS.iter().position(|known| *known == "v0.1.12");
        // v0.1.15 on keeps the name of the connection with a run (three runs in its set).
        let named_rows = VERSIONS.iter().position(|known| known == version) >= VERSIONS.iter().position(|known| *known == "v0.1.15");
        assert_eq!(all.iter().filter(|entry| entry.conn_name.is_some()).count(), if named_rows { 3 } else { 0 }, "{version}");
        for entry in &all {
            if !named_rows {
                assert_eq!(entry.conn_name, None, "{version}: no connection name is made up for an old row");
            }
            assert!(entry.kind.is_some(), "{version}: the kind is read from the statement");
            if writes_status {
                assert!(matches!(entry.status.as_deref(), Some("ok" | "failed")), "{version}: {entry:?}");
                assert_eq!(entry.failed(), entry.error.is_some(), "{version}: {entry:?}");
                continue;
            }
            assert_eq!(entry.status, None, "{version}: an old row has no status made up");
            assert_eq!((entry.error.as_deref(), entry.duration_ms), (None, None), "{version}");
            assert!(!entry.failed(), "{version}");
        }
        // An old row counts as a run that worked; a failed run of a later release does not.
        let failed_rows = all.iter().filter(|entry| entry.failed()).count() as i64;
        assert_eq!(failed_rows > 0, writes_status, "{version}");
        let ok = HistoryFilter { status: StatusFilter::Ok, ..Default::default() };
        assert_eq!(history::search_in(&conn, &ok, None, 1000).unwrap().len() as i64, total - failed_rows, "{version}");
        let failed = HistoryFilter { status: StatusFilter::Failed, ..Default::default() };
        assert_eq!(history::search_in(&conn, &failed, None, 1000).unwrap().len() as i64, failed_rows, "{version}");
        // The text search works on the old statements, and a new run lands beside them.
        let word = all[0].filter.split_whitespace().next().unwrap_or("").to_owned();
        let found = history::search_in(&conn, &HistoryFilter { text: word, ..Default::default() }, None, 1000).unwrap();
        assert!(found.iter().any(|entry| entry.id == all[0].id), "{version}");
        history::record_in(
            &conn,
            &history::Record {
                conn_uuid: "c",
                database: "d",
                collection: "",
                filter: "SELECT 1",
                project: "",
                sort: "",
                skip: 0,
                limit: 10,
                max_time_ms: 0,
                result_count: 1,
                error: Some("boom"),
                duration_ms: Some(3),
                kind: history::KIND_QUERY,
                conn_name: Some("Shop"),
            },
            4_000_000_000.0,
        )
        .unwrap();
        let newest = history::search_in(&conn, &HistoryFilter::default(), None, 1).unwrap();
        assert!(newest[0].failed() && newest[0].error.as_deref() == Some("boom"), "{version}");
        assert_eq!(history::stored_connection_name_in(&conn, "c").unwrap().as_deref(), Some("Shop"), "{version}: the name a new run keeps");
        assert_eq!(history::search_in(&conn, &HistoryFilter::default(), None, 1000).unwrap().len() as i64, total + 1, "{version}");
    }
}

/// What 0.1.15 adds to the database (migration 8): `query_history.conn_name`, nullable, at the end of the
/// table. The v0.1.14 set is at schema 7 and keeps its `min_reader_version`, so 0.1.14 still opens the
/// file 0.1.15 migrated, and its statements (which name their columns) read and write the table as before.
#[test]
fn the_history_connection_name_of_0_1_15_is_an_empty_last_column_that_0_1_14_ignores() {
    let (_dir, path) = copy_of("v0.1.14");
    assert_eq!(user_version(&path), 7);
    let before = columns(&path)["query_history"].clone();
    assert!(!before.iter().any(|name| name == "conn_name"));
    let minimum = min_reader_version(&path);

    drop(app_db::open(&path).unwrap());

    assert_eq!(user_version(&path), app_db::SCHEMA_VERSION, "migration 8 is part of the current schema");
    assert_eq!(min_reader_version(&path), minimum, "0.1.14 reads the file: the minimum stays at its own schema or below");
    assert!(minimum <= 7);
    let after = columns(&path)["query_history"].clone();
    assert_eq!(after.last().map(String::as_str), Some("conn_name"));
    assert_eq!(&after[..after.len() - 1], &before[..]);
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    let named: i64 = conn.query_row("SELECT COUNT(*) FROM query_history WHERE conn_name IS NOT NULL", [], |row| row.get(0)).unwrap();
    assert_eq!(named, 0, "no name is made up for the rows 0.1.14 wrote");
    // What 0.1.14 does to the table: its insert and select name the columns it knows.
    conn.execute(
        "INSERT INTO query_history (conn_uuid, database, collection, filter, project, sort, skip, \"limit\", max_time_ms, result_count, timestamp, status, error, duration_ms, kind) \
         VALUES ('c', 'd', 'x', 'SELECT 1', '', '', 0, 0, 0, 1, 4000000000.0, 'ok', NULL, 2, 'query')",
        [],
    )
    .unwrap();
    let filter: String = conn
        .query_row("SELECT filter FROM query_history WHERE conn_uuid = 'c' AND timestamp = 4000000000.0", [], |row| row.get(0))
        .unwrap();
    assert_eq!(filter, "SELECT 1");
}

/// What 0.1.16 adds to the database (migration 9): the `ssh_profiles` table, empty. Every set of an earlier
/// release opens with it, keeps its connections as they were (the inline SSH settings are not touched: a
/// connection only links to a profile when the user saves one from it), and `min_reader_version` stays, so
/// the release that wrote the file opens it again.
#[test]
fn the_ssh_profiles_table_of_0_1_16_comes_in_empty_and_touches_no_connection() {
    for version in before_0_1_16() {
        let (_dir, path) = copy_of(version);
        let before = dump(&path);
        let minimum = min_reader_version(&path);
        assert!(!columns(&path).contains_key("ssh_profiles"), "{version}");

        drop(app_db::open(&path).unwrap());

        let columns = columns(&path);
        assert_eq!(
            columns["ssh_profiles"],
            ["id", "name", "settings_json", "created_at", "updated_at"],
            "{version}"
        );
        let after = dump(&path);
        assert_eq!(after["ssh_profiles"].len(), 0, "{version}: no profile is made up");
        assert_eq!(after["saved_connections"], before["saved_connections"], "{version}: no connection is rewritten");
        assert_eq!(min_reader_version(&path), minimum, "{version}: the release that wrote the file still opens it");
        assert!(engine_storage::ssh_profiles::list(&path).unwrap().is_empty(), "{version}");
        assert!(engine_storage::ssh_profiles::link_counts(&path).unwrap().is_empty(), "{version}: no connection links to a profile");
    }
}

/// What 0.1.16 adds to the database (migration 10): the `tasks` and `task_runs` tables, empty. Every set of an
/// earlier release opens with them and nothing else changes: every table that was there keeps its rows
/// (`dump` of each, compared before and after), and `min_reader_version` stays, so the release that wrote the
/// file opens it again.
#[test]
fn the_task_tables_of_0_1_16_come_in_empty_and_change_nothing_else() {
    for version in before_0_1_16() {
        let (_dir, path) = copy_of(version);
        let before = dump(&path);
        let before_columns = columns(&path);
        let minimum = min_reader_version(&path);
        assert!(!before_columns.contains_key("tasks") && !before_columns.contains_key("task_runs"), "{version}");

        drop(app_db::open(&path).unwrap());

        let columns = columns(&path);
        assert_eq!(
            columns["tasks"],
            ["id", "name", "kind", "connection_id", "settings_json", "schedule_json", "enabled", "run_missed", "notify_success", "created_at", "updated_at"],
            "{version}"
        );
        assert_eq!(
            columns["task_runs"],
            ["id", "task_id", "started_at", "duration_ms", "outcome", "started_by", "row_count", "bytes", "message", "log", "output_path"],
            "{version}"
        );
        // The columns an earlier migration added to a table (query_history) are left out of the comparison.
        let after = dump_columns(&path, Some(&before_columns));
        assert_eq!((after["tasks"].len(), after["task_runs"].len()), (0, 0), "{version}: no task is made up");
        for (table, rows) in &before {
            assert_eq!(&after[table], rows, "{version}: {table} is as it was");
        }
        assert_eq!(min_reader_version(&path), minimum, "{version}: the release that wrote the file still opens it");
        assert!(engine_storage::tasks::list(&path).unwrap().is_empty(), "{version}");
        assert!(engine_storage::tasks::last_runs(&path).unwrap().is_empty(), "{version}");
    }
}

/// What 0.1.16 adds to the database (migration 11): the `virtual_keys` table, empty. Every set of an earlier
/// release opens with it and nothing else changes (every table that was there keeps its rows), and
/// `min_reader_version` stays, so the release that wrote the file opens it again. A key declared afterwards
/// does not touch what an older build reads.
#[test]
fn the_virtual_keys_table_of_0_1_16_comes_in_empty_and_changes_nothing_else() {
    for version in before_0_1_16() {
        let (_dir, path) = copy_of(version);
        let before = dump(&path);
        let before_columns = columns(&path);
        let minimum = min_reader_version(&path);
        assert!(!before_columns.contains_key("virtual_keys"), "{version}");

        drop(app_db::open(&path).unwrap());

        let columns = columns(&path);
        assert_eq!(
            columns["virtual_keys"],
            ["id", "connection_id", "database", "schema_name", "table_name", "kind", "name", "columns_json", "ref_database", "ref_schema", "ref_table", "ref_columns_json", "created_at"],
            "{version}"
        );
        let after = dump_columns(&path, Some(&before_columns));
        assert_eq!(after["virtual_keys"].len(), 0, "{version}: no key is made up");
        for (table, rows) in &before {
            assert_eq!(&after[table], rows, "{version}: {table} is as it was");
        }
        assert_eq!(min_reader_version(&path), minimum, "{version}: the release that wrote the file still opens it");
        assert!(engine_storage::virtual_keys::list_all(&path).unwrap().is_empty(), "{version}");

        // A key declared on a connection of the set is stored and read back; the rows of the tables
        // an older release reads stay as they were.
        let connection = before["saved_connections"].first().map(|row| row[0].clone()).unwrap_or_else(|| "c".into());
        let key = engine_storage::virtual_keys::VirtualKey {
            id: 0,
            database: String::new(),
            schema: "public".into(),
            table: "t".into(),
            kind: engine_storage::virtual_keys::Kind::Primary,
            name: "vk".into(),
            columns: vec!["a".into()],
            ref_database: String::new(),
            ref_schema: String::new(),
            ref_table: String::new(),
            ref_columns: Vec::new(),
        };
        engine_storage::virtual_keys::add(&path, &connection, &key, 1.0).unwrap();
        assert_eq!(engine_storage::virtual_keys::list(&path, &connection).unwrap().len(), 1, "{version}");
        let again = dump_columns(&path, Some(&before_columns));
        for (table, rows) in &before {
            assert_eq!(&again[table], rows, "{version}: {table} is as it was after a key was declared");
        }
        assert_eq!(min_reader_version(&path), minimum, "{version}");
    }
}

/// The v0.1.16 set holds rows in the tables of migrations 9 to 11 (an SSH profile, a task with two runs, three virtual
/// keys). It is at the current schema, opening it changes nothing, `min_reader_version` stays what the release wrote (so the
/// release before, which ignores the three tables, still opens the file), and each store reads its rows back.
#[test]
fn the_v0_1_16_set_holds_rows_in_the_tables_of_migrations_9_to_11_and_opens_unchanged() {
    use engine_storage::virtual_keys::{Kind, VirtualKey};
    let (_dir, path) = copy_of("v0.1.16");
    assert_eq!(user_version(&path), app_db::SCHEMA_VERSION);
    assert_eq!(min_reader_version(&path), 5, "an additive migration leaves the minimum where it was");
    let before = dump(&path);
    assert_eq!([before["ssh_profiles"].len(), before["tasks"].len(), before["task_runs"].len(), before["virtual_keys"].len()], [1, 1, 2, 3]);

    drop(app_db::open(&path).unwrap());
    assert_eq!(dump(&path), before, "opening the set changed rows");
    assert_eq!(min_reader_version(&path), 5);

    let profiles = engine_storage::ssh_profiles::list(&path).unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!((profiles[0].id.as_str(), profiles[0].name.as_str(), profiles[0].created_at), ("shared-bastion", "Shared bastion (via gate)", 1_700_000_000.0));
    let route: serde_json::Value = serde_json::from_str(&profiles[0].settings_json).unwrap();
    assert!(route["ssh"]["host"] == "bastion.example.com" && route["ssh"]["port"] == "2200" && route["ssh"]["authMethod"] == "key", "{route}");
    assert_eq!(route["ssh"]["jumps"][0]["host"], "gate.example.com");
    assert!(route["ssh"].get("profileId").is_none(), "a profile holds the route, not a link");
    assert_eq!(engine_storage::ssh_profiles::link_counts(&path).unwrap().get("shared-bastion"), Some(&1), "one connection links to it");

    let tasks = engine_storage::tasks::list(&path).unwrap();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!((task.name.as_str(), task.kind.as_str(), task.connection_id.as_str()), ("Nightly cleanup", "run_script", "aaaaaaaa-0000-4000-8000-000000000001"));
    assert_eq!((task.enabled, task.run_missed, task.notify_success), (true, true, false));
    let (settings, schedule): (serde_json::Value, serde_json::Value) = (serde_json::from_str(&task.settings_json).unwrap(), serde_json::from_str(&task.schedule_json).unwrap());
    assert!(settings["v"] == 1 && settings["allow_production"] == false, "{settings}");
    assert_eq!(schedule, serde_json::json!({"v": 1, "kind": "daily", "time": "02:30"}));
    let runs = engine_storage::tasks::runs(&path, &task.id).unwrap();
    assert_eq!(runs.iter().map(|run| (run.outcome.as_str(), run.started_by.as_str(), run.row_count)).collect::<Vec<_>>(), [("failed", "manual", None), ("ok", "schedule", Some(12))], "newest first");
    assert_eq!(engine_storage::tasks::last_runs(&path).unwrap()[&task.id].outcome, "failed");

    let key = |id, kind, database: &str, schema: &str, table: &str, name: &str, columns: &[&str], target: (&str, &str, &str, &[&str])| VirtualKey {
        id,
        database: database.into(),
        schema: schema.into(),
        table: table.into(),
        kind,
        name: name.into(),
        columns: columns.iter().map(|column| (*column).to_owned()).collect(),
        ref_database: target.0.into(),
        ref_schema: target.1.into(),
        ref_table: target.2.into(),
        ref_columns: target.3.iter().map(|column| (*column).to_owned()).collect(),
    };
    let shop = "AAAAAAAA-0000-4000-8000-000000000001".to_owned();
    let analytics = "AAAAAAAA-0000-4000-8000-000000000003".to_owned();
    assert_eq!(
        engine_storage::virtual_keys::list_all(&path).unwrap(),
        [
            (shop.clone(), key(1, Kind::Primary, "shop", "public", "order_exports", "order_exports_pk", &["id"], ("", "", "", &[]))),
            (shop, key(2, Kind::Foreign, "shop", "public", "order_exports", "order_exports_customer", &["customer_id"], ("shop", "public", "customers", &["id"]))),
            (analytics, key(3, Kind::Unique, "analytics", "", "daily_totals", "daily_totals_uq", &["day", "metric"], ("", "", "", &[]))),
        ]
    );
}

/// 0.1.17 added no migration: its set has the tables and columns of the v0.1.16 one, is at the current schema, opens unchanged and
/// keeps `min_reader_version` where it was (so 0.1.16 opens it again). What is new in it is rows: six more connections (five
/// presets and an Oracle one with a wallet) and one more sealed secret, the wallet password.
#[test]
fn the_v0_1_17_set_is_at_the_schema_of_v0_1_16_and_only_holds_more_rows() {
    let (_old_dir, old_path) = copy_of("v0.1.16");
    let (_dir, path) = copy_of("v0.1.17");
    assert_eq!((user_version(&path), user_version(&old_path)), (app_db::SCHEMA_VERSION, app_db::SCHEMA_VERSION));
    assert_eq!((min_reader_version(&path), min_reader_version(&old_path)), (5, 5), "no migration of 0.1.17 raised the minimum");
    assert_eq!(columns(&path), columns(&old_path));
    assert_eq!(schema(&path), schema(&old_path));
    let before = dump(&path);
    drop(app_db::open(&path).unwrap());
    assert_eq!(dump(&path), before, "opening the set changed rows");
    assert_eq!(min_reader_version(&path), 5);

    let old = dump(&old_path);
    assert_eq!(before["saved_connections"].len(), old["saved_connections"].len() + 6);
    assert_eq!(before["secrets"].len(), old["secrets"].len() + 1, "the wallet password is one more item of the same table");
    // Every row of the v0.1.16 connections is in it as it was.
    for row in &old["saved_connections"] {
        assert!(before["saved_connections"].contains(row), "{row:?}");
    }
    // The tables of migrations 9 to 11 hold what the v0.1.16 set held (no new profile, task or key).
    for table in ["ssh_profiles", "tasks", "task_runs", "virtual_keys"] {
        assert_eq!(before[table].len(), old[table].len(), "`{table}`");
    }
}

/// The Kind filter of the manager (v0.1.13): a read also finds the rows of the releases before, that
/// have no kind (before v0.1.12) or filed a Redis command as `redis_command` (v0.1.12), and the Redis
/// runs of v0.1.13 are a read or a data change like SQL. The v0.1.13 set holds the three forms.
#[test]
fn the_kind_filter_finds_the_rows_of_earlier_releases_as_reads() {
    use engine_storage::history::{self, HistoryFilter, KIND_DATA_CHANGE, KIND_QUERY};
    let kind_of = |kind: &str| HistoryFilter { kind: Some(kind.into()), ..Default::default() };
    for version in VERSIONS {
        let (_dir, path) = copy_of(version);
        let conn = app_db::open(&path).unwrap();
        let all = history::search_in(&conn, &HistoryFilter::default(), None, 1000).unwrap();
        let reads = history::search_in(&conn, &kind_of(KIND_QUERY), None, 1000).unwrap();
        let changes = history::search_in(&conn, &kind_of(KIND_DATA_CHANGE), None, 1000).unwrap();
        // Every row of the set is in one of them or in the schema changes: none is lost to the filter.
        let schema_changes = history::search_in(&conn, &kind_of(history::KIND_SCHEMA_CHANGE), None, 1000).unwrap();
        assert_eq!(reads.len() + changes.len() + schema_changes.len(), all.len(), "{version}");
        assert!(reads.iter().any(|entry| entry.filter == r#"{"open":true}"#), "{version}: a Mongo run of the first releases is a read");
        if VERSIONS.iter().position(|known| known == version) >= VERSIONS.iter().position(|known| *known == "v0.1.12") {
            let redis = reads.iter().find(|entry| entry.filter == "GET session:abc").unwrap_or_else(|| panic!("{version}: the Redis run of v0.1.12"));
            assert_eq!(redis.kind.as_deref(), Some(history::KIND_REDIS_COMMAND), "{version}: kept as it was written");
        }
        if VERSIONS.iter().position(|known| known == version) >= VERSIONS.iter().position(|known| *known == "v0.1.13") {
            let kind = |text: &str, rows: &[history::HistoryEntry]| rows.iter().find(|entry| entry.filter == text).map(|entry| entry.kind.clone());
            assert_eq!(kind("GET session:def", &reads), Some(Some("query".to_owned())), "{version}");
            assert_eq!(kind("SET session:def 1", &changes), Some(Some("data_change".to_owned())), "{version}");
            let masked = reads.iter().find(|entry| entry.filter.contains("dblink_connect")).unwrap();
            assert!(masked.filter.contains("password=***"), "{version}: {}", masked.filter);
        }
    }
}

/// 0.1.18 added no migration either: its set has the tables and columns of the v0.1.17 one, is at the current schema (still 11), opens
/// unchanged and keeps `min_reader_version` at 5. What is new in it is rows: two more connections (an IBM Db2 one and one with a
/// generated name), the Db2 password as one more sealed secret, and two pins of rows with a parent-scoped provider id.
#[test]
fn the_v0_1_18_set_is_at_the_schema_of_v0_1_17_and_only_holds_more_rows() {
    let (_old_dir, old_path) = copy_of("v0.1.17");
    let (_dir, path) = copy_of("v0.1.18");
    assert_eq!((user_version(&path), user_version(&old_path)), (app_db::SCHEMA_VERSION, app_db::SCHEMA_VERSION));
    assert_eq!((min_reader_version(&path), min_reader_version(&old_path)), (5, 5), "no migration of 0.1.18 raised the minimum");
    assert_eq!(columns(&path), columns(&old_path));
    assert_eq!(schema(&path), schema(&old_path));
    let before = dump(&path);
    drop(app_db::open(&path).unwrap());
    assert_eq!(dump(&path), before, "opening the set changed rows");
    assert_eq!(min_reader_version(&path), 5);

    let old = dump(&old_path);
    assert_eq!(before["saved_connections"].len(), old["saved_connections"].len() + 2);
    assert_eq!(before["secrets"].len(), old["secrets"].len() + 1, "the Db2 password is one more item of the same table");
    assert_eq!(before["pinned_nodes"].len(), old["pinned_nodes"].len() + 2);
    for table in ["saved_connections", "pinned_nodes"] {
        for row in &old[table] {
            assert!(before[table].contains(row), "`{table}`: {row:?}");
        }
    }
}

/// 0.1.19 added no migration either (`SCHEMA_VERSION` is still 11, `min_reader_version` still 5): its set has the tables and columns of the
/// v0.1.18 one, opens unchanged, and what is new in it is rows: three more connections (Redis behind Sentinels, a Redis cluster, and a
/// PostgreSQL one whose overrides hold the agent's level of asking and its production databases) and two more sealed secrets (the
/// Sentinels' password, a kind of its own, and the data nodes' password of that connection).
#[test]
fn the_v0_1_19_set_is_at_the_schema_of_v0_1_18_and_only_holds_more_rows() {
    let (_old_dir, old_path) = copy_of("v0.1.18");
    let (_dir, path) = copy_of("v0.1.19");
    assert_eq!((user_version(&path), user_version(&old_path)), (app_db::SCHEMA_VERSION, app_db::SCHEMA_VERSION));
    assert_eq!(app_db::SCHEMA_VERSION, 11, "a migration of 0.1.19 needs a test of its own: the set says it added none");
    assert_eq!((min_reader_version(&path), min_reader_version(&old_path)), (5, 5), "no migration of 0.1.19 raised the minimum");
    assert_eq!(columns(&path), columns(&old_path));
    assert_eq!(schema(&path), schema(&old_path));
    let before = dump(&path);
    drop(app_db::open(&path).unwrap());
    assert_eq!(dump(&path), before, "opening the set changed rows");
    assert_eq!(min_reader_version(&path), 5);

    let old = dump(&old_path);
    assert_eq!(before["saved_connections"].len(), old["saved_connections"].len() + 3);
    assert_eq!(before["secrets"].len(), old["secrets"].len() + 2, "the Sentinel password is one more item of the same table");
    assert_eq!(before["pinned_nodes"].len(), old["pinned_nodes"].len());
    for table in ["saved_connections", "pinned_nodes"] {
        for row in &old[table] {
            assert!(before[table].contains(row), "`{table}`: {row:?}");
        }
    }
    // The agent's level and production databases are keys of a connection's own `overrides_json`, not columns.
    let guarded = before["saved_connections"].iter().find(|row| format!("{row:?}").contains("agent.production_databases"));
    assert!(guarded.is_some_and(|row| format!("{row:?}").contains("agent.changes")), "the overrides of the connection that sets them");
}

/// 0.1.20 is a Windows fix release: it added no migration (`SCHEMA_VERSION` is still 11, `min_reader_version` still 5) and no row. Its set has
/// the tables and columns of the v0.1.19 one and the same number of rows in each, the same saved connections and pinned rows (the sealed
/// secrets are random per set, so only their number is compared), and opens unchanged.
#[test]
fn the_v0_1_20_set_is_at_the_schema_of_v0_1_19_and_holds_the_same_rows() {
    let (_old_dir, old_path) = copy_of("v0.1.19");
    let (_dir, path) = copy_of("v0.1.20");
    assert_eq!((user_version(&path), user_version(&old_path)), (app_db::SCHEMA_VERSION, app_db::SCHEMA_VERSION));
    assert_eq!(app_db::SCHEMA_VERSION, 11, "a migration of 0.1.20 needs a test of its own: the set says it added none");
    assert_eq!((min_reader_version(&path), min_reader_version(&old_path)), (5, 5), "no migration of 0.1.20 raised the minimum");
    assert_eq!(columns(&path), columns(&old_path));
    assert_eq!(schema(&path), schema(&old_path));
    let before = dump(&path);
    drop(app_db::open(&path).unwrap());
    assert_eq!(dump(&path), before, "opening the set changed rows");
    assert_eq!(min_reader_version(&path), 5);

    let old = dump(&old_path);
    assert_eq!(before.keys().collect::<Vec<_>>(), old.keys().collect::<Vec<_>>(), "the same tables");
    for (table, rows) in &old {
        assert_eq!(before[table].len(), rows.len(), "`{table}`: the same number of rows");
    }
    for table in ["saved_connections", "pinned_nodes"] {
        for row in &old[table] {
            assert!(before[table].contains(row), "`{table}`: {row:?}");
        }
    }
}

/// 0.1.21 added no migration either (`SCHEMA_VERSION` is still 11, `min_reader_version` still 5): its set has the tables and columns of the
/// v0.1.20 one, opens unchanged, and what is new in it is rows: four more connections (a Firebird one and the presets OceanBase,
/// Databend and PGlite) and one more sealed secret (the Firebird password). Every saved connection and pinned row of v0.1.20 is in it.
#[test]
fn the_v0_1_21_set_is_at_the_schema_of_v0_1_20_and_only_holds_more_rows() {
    let (_old_dir, old_path) = copy_of("v0.1.20");
    let (_dir, path) = copy_of("v0.1.21");
    assert_eq!((user_version(&path), user_version(&old_path)), (app_db::SCHEMA_VERSION, app_db::SCHEMA_VERSION));
    assert_eq!(app_db::SCHEMA_VERSION, 11, "a migration of 0.1.21 needs a test of its own: the set says it added none");
    assert_eq!((min_reader_version(&path), min_reader_version(&old_path)), (5, 5), "no migration of 0.1.21 raised the minimum");
    assert_eq!(columns(&path), columns(&old_path));
    assert_eq!(schema(&path), schema(&old_path));
    let before = dump(&path);
    drop(app_db::open(&path).unwrap());
    assert_eq!(dump(&path), before, "opening the set changed rows");
    assert_eq!(min_reader_version(&path), 5);

    let old = dump(&old_path);
    assert_eq!(before.keys().collect::<Vec<_>>(), old.keys().collect::<Vec<_>>(), "the same tables");
    assert_eq!(before["saved_connections"].len(), old["saved_connections"].len() + 4);
    assert_eq!(before["secrets"].len(), old["secrets"].len() + 1, "the Firebird password is one more item of the same table");
    for (table, rows) in &old {
        if !["saved_connections", "secrets"].contains(&table.as_str()) {
            assert_eq!(before[table].len(), rows.len(), "`{table}`: the same number of rows");
        }
    }
    for table in ["saved_connections", "pinned_nodes"] {
        for row in &old[table] {
            assert!(before[table].contains(row), "`{table}`: {row:?}");
        }
    }
    // The Firebird kind is the text `firebird` in `db_type`, no new column.
    assert!(before["saved_connections"].iter().any(|row| format!("{row:?}").contains(r#"Text(\"firebird\")"#)), "the Firebird connection");
}

/// 0.1.24 added no migration (`SCHEMA_VERSION` is still 11, `min_reader_version` still 5): its set has the tables and columns of the
/// v0.1.23 one, opens unchanged, and what is new in it is rows: four more connections (Elasticsearch and OpenSearch) and three more
/// sealed secrets (two passwords and an API key). Every saved connection and pinned row of v0.1.23 is in it.
#[test]
fn the_v0_1_24_set_is_at_the_schema_of_v0_1_23_and_only_holds_more_rows() {
    let (_old_dir, old_path) = copy_of("v0.1.23");
    let (_dir, path) = copy_of("v0.1.24");
    assert_eq!((user_version(&path), user_version(&old_path)), (app_db::SCHEMA_VERSION, app_db::SCHEMA_VERSION));
    assert_eq!(app_db::SCHEMA_VERSION, 11, "a migration of 0.1.24 needs a test of its own: the set says it added none");
    assert_eq!((min_reader_version(&path), min_reader_version(&old_path)), (5, 5), "no migration of 0.1.24 raised the minimum");
    assert_eq!(columns(&path), columns(&old_path));
    assert_eq!(schema(&path), schema(&old_path));
    let before = dump(&path);
    drop(app_db::open(&path).unwrap());
    assert_eq!(dump(&path), before, "opening the set changed rows");
    assert_eq!(min_reader_version(&path), 5);

    let old = dump(&old_path);
    assert_eq!(before.keys().collect::<Vec<_>>(), old.keys().collect::<Vec<_>>(), "the same tables");
    assert_eq!(before["saved_connections"].len(), old["saved_connections"].len() + 4);
    assert_eq!(before["secrets"].len(), old["secrets"].len() + 3, "the two passwords and the API key are items of the same table");
    for (table, rows) in &old {
        if !["saved_connections", "secrets"].contains(&table.as_str()) {
            assert_eq!(before[table].len(), rows.len(), "`{table}`: the same number of rows");
        }
    }
    for table in ["saved_connections", "pinned_nodes"] {
        for row in &old[table] {
            assert!(before[table].contains(row), "`{table}`: {row:?}");
        }
    }
    // The kind is the text `elasticsearch` in `db_type`, for OpenSearch too: no new column.
    let search = before["saved_connections"].iter().filter(|row| format!("{row:?}").contains(r#"Text(\"elasticsearch\")"#)).count();
    assert_eq!(search, 4, "the Elasticsearch and OpenSearch connections");
}

/// A release that added no migration: its set has the tables and columns of the one before, opens unchanged, and what is new in it
/// is rows, as many in each table of `added` as it says. Every saved connection and pinned row of the set before is in it.
fn assert_only_more_rows(older: &str, newer: &str, added: &[(&str, usize)]) -> BTreeMap<String, Rows> {
    let (_old_dir, old_path) = copy_of(older);
    let (_dir, path) = copy_of(newer);
    assert_eq!((user_version(&path), user_version(&old_path)), (app_db::SCHEMA_VERSION, app_db::SCHEMA_VERSION));
    assert_eq!(app_db::SCHEMA_VERSION, 11, "a migration of {newer} needs a test of its own: the set says it added none");
    assert_eq!((min_reader_version(&path), min_reader_version(&old_path)), (5, 5), "no migration of {newer} raised the minimum");
    assert_eq!(columns(&path), columns(&old_path));
    assert_eq!(schema(&path), schema(&old_path));
    let new = dump(&path);
    drop(app_db::open(&path).unwrap());
    assert_eq!(dump(&path), new, "opening the set changed rows");
    assert_eq!(min_reader_version(&path), 5);

    let old = dump(&old_path);
    assert_eq!(new.keys().collect::<Vec<_>>(), old.keys().collect::<Vec<_>>(), "the same tables");
    for (table, rows) in &old {
        let more = added.iter().find(|(name, _)| name == table).map_or(0, |(_, count)| *count);
        assert_eq!(new[table].len(), rows.len() + more, "`{table}`: the number of rows");
    }
    for table in ["saved_connections", "pinned_nodes"] {
        for row in &old[table] {
            assert!(new[table].contains(row), "`{table}`: {row:?}");
        }
    }
    new
}

/// How many saved connections hold the text `db_type` in a column.
fn connections_of(rows: &BTreeMap<String, Rows>, db_type: &str) -> usize {
    let cell = format!("{:?}", Value::Text(db_type.into()));
    rows["saved_connections"].iter().filter(|row| row.contains(&cell)).count()
}

/// 0.1.25: eleven more connections (Kafka and NATS, one for each way to sign in) and six more sealed secrets.
#[test]
fn the_v0_1_25_set_is_at_the_schema_of_v0_1_24_and_only_holds_more_rows() {
    let rows = assert_only_more_rows("v0.1.24", "v0.1.25", &[("saved_connections", 11), ("secrets", 6)]);
    assert_eq!((connections_of(&rows, "kafka"), connections_of(&rows, "nats")), (5, 6));
}

/// 0.1.26: four more connections (DynamoDB), four more sealed secrets (three secret access keys and one session token, a new kind
/// of item in the same table) and one more assistant conversation.
#[test]
fn the_v0_1_26_set_is_at_the_schema_of_v0_1_25_and_only_holds_more_rows() {
    let rows = assert_only_more_rows("v0.1.25", "v0.1.26", &[("saved_connections", 4), ("secrets", 4), ("assistant_conversations", 1)]);
    assert_eq!(connections_of(&rows, "dynamodb"), 4);
}
