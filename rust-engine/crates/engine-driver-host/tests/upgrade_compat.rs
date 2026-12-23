//! Upgrade compatibility of the driver store (`<data dir>/tablex/Drivers/v2/`): the files an earlier
//! release wrote (`fixtures/compat/<version>/tablex/Drivers/v2/`, made-up records, see
//! `fixtures/compat/README.md`) are read by this build, every record and marker survives the store's
//! own writes, and the one-version-back rollback still works on them. The store is only touched
//! through its public API, in temporary copies.

use engine_driver_host::{InstallSource, InstalledDriverRecord, InstalledDriverStore, LegacyMigration};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

/// The releases whose fixture sets are checked. Append the version when its fixtures are added.
const VERSIONS: &[&str] = &["v0.1.10", "v0.1.11", "v0.1.12", "v0.1.13", "v0.1.14", "v0.1.15", "v0.1.16", "v0.1.17", "v0.1.18", "v0.1.19", "v0.1.20", "v0.1.21", "v0.1.22", "v0.1.23", "v0.1.24", "v0.1.25", "v0.1.26"];

/// The releases whose records say how the install was accepted (`source`, `previousSource`).
const WRITES_SOURCE: &[&str] = &["v0.1.12", "v0.1.13", "v0.1.14", "v0.1.15", "v0.1.16", "v0.1.17", "v0.1.18", "v0.1.19", "v0.1.20", "v0.1.21", "v0.1.22", "v0.1.23", "v0.1.24", "v0.1.25", "v0.1.26"];

/// The MongoDB record of a set: `(version, previous version, previous source)`. The v0.1.18 to v0.1.21 sets hold 0.2.8, a catalog install over
/// 0.2.0 (a catalog install too); the sets before hold 0.2.0 over a developer-installed 0.1.0.
fn mongodb_of(version: &str) -> (&'static str, &'static str, InstallSource) {
    if matches!(version, "v0.1.18" | "v0.1.19" | "v0.1.20" | "v0.1.21" | "v0.1.22" | "v0.1.23" | "v0.1.24" | "v0.1.25" | "v0.1.26") {
        ("0.2.8", "0.2.0", InstallSource::Catalog)
    } else {
        ("0.2.0", "0.1.0", InstallSource::Developer)
    }
}

/// The folder the fixture's absolute record paths are under (a made-up user's data dir); the test
/// replaces it with its temporary directory.
const FIXTURE_BASE: &str = "/Users/example/Library/Application Support/tablex";

fn fixture_v2(version: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/compat")
        .join(version)
        .join("tablex/Drivers/v2")
}

/// A temporary data dir (`base`) holding the fixture's `Drivers/v2`, with the record paths moved
/// under `base` and an (empty) file at every path a record names.
fn rig(version: &str, at: impl Fn(&Path) -> PathBuf) -> (tempfile::TempDir, PathBuf, Value) {
    let temp = tempfile::tempdir().unwrap();
    let base = at(temp.path());
    let v2 = base.join("Drivers/v2");
    fs::create_dir_all(&v2).unwrap();
    for entry in fs::read_dir(fixture_v2(version)).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let mut text = fs::read_to_string(entry.path()).unwrap();
        if name == "installed-drivers.json" {
            // The base goes into JSON strings: escaped, so a Windows path's backslashes stay valid.
            let escaped = serde_json::to_string(base.to_str().unwrap()).unwrap();
            text = text.replace(FIXTURE_BASE, &escaped[1..escaped.len() - 1]);
        }
        fs::write(v2.join(name), text).unwrap();
    }
    let records: Value = serde_json::from_str(&fs::read_to_string(v2.join("installed-drivers.json")).unwrap()).unwrap();
    for record in records.as_array().unwrap() {
        for key in ["path", "previousPath"] {
            if let Some(path) = record[key].as_str() {
                fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
                fs::write(path, b"stub").unwrap();
            }
        }
    }
    (temp, base, records)
}

/// Every value of `old` is in `new` at the same place (new may hold more).
fn assert_survives(what: &str, path: &str, old: &Value, new: &Value) {
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => {
            for (key, value) in old {
                let here = format!("{path}.{key}");
                let found = new.get(key).unwrap_or_else(|| panic!("{what}: `{here}` is gone"));
                assert_survives(what, &here, value, found);
            }
        }
        (Value::Array(old), Value::Array(new)) if old.len() == new.len() => {
            for (index, (old, new)) in old.iter().zip(new).enumerate() {
                assert_survives(what, &format!("{path}[{index}]"), old, new);
            }
        }
        _ => assert_eq!(old, new, "{what}: `{path}` changed"),
    }
}

fn written(store: &InstalledDriverStore) -> Value {
    serde_json::from_str(&fs::read_to_string(store.store_path()).unwrap()).unwrap()
}

#[test]
fn the_driver_store_of_every_release_loads_and_every_record_survives_the_stores_own_writes() {
    for version in VERSIONS {
        let (_temp, base, old) = rig(version, |temp| temp.join("tablex"));
        let store = InstalledDriverStore::new(&base);
        let records = store.load_all().unwrap_or_else(|error| panic!("{version}: {error}"));
        assert_eq!(records.len(), old.as_array().unwrap().len(), "{version}");

        let mongo = &records["mongodb"];
        let (mongo_version, mongo_previous, _) = mongodb_of(version);
        assert_eq!((mongo.version.as_str(), mongo.app_abi_version, mongo.disabled), (mongo_version, 2, false), "{version}");
        assert_eq!(mongo.uri_schemes, ["mongodb", "mongodb+srv"], "{version}");
        assert_eq!(mongo.previous_version.as_deref(), Some(mongo_previous), "{version}");
        assert!(mongo.path.starts_with(&base) && mongo.previous_path.as_ref().unwrap().starts_with(&base));
        assert!(records["sqlite"].disabled && records["sqlite"].previous_version.is_none(), "{version}");

        // A write that touches one record (any install, enable or disable does) keeps all the
        // others and every field of the file as it was.
        assert!(store.set_disabled("sqlite", false).unwrap());
        assert!(store.set_disabled("sqlite", true).unwrap());
        store.save(records["mongodb"].clone()).unwrap();
        assert_survives(&format!("{version}: installed-drivers.json"), "", &old_with_base(&old, &base), &written(&store));
        assert_eq!(store.load_all().unwrap(), records, "{version}: save then load");

        // The previous version is still the way back.
        let rolled = store.rollback("mongodb").unwrap();
        assert_eq!(rolled.version, mongo_previous, "{version}");
        assert!(rolled.previous_version.is_none());

        // A new install keeps the then-current one as the previous version.
        let mut next: InstalledDriverRecord = records["sqlite"].clone();
        next.version = "0.4.0".into();
        next.path = base.join("Drivers/v2/sqlite/0.4.0/libdbengine_sqlite.dylib");
        store.save_installed(next).unwrap();
        let sqlite = store.record("sqlite").unwrap().unwrap();
        assert_eq!(sqlite.previous_version.as_deref(), Some("0.3.0"), "{version}");
    }
}

/// The fixture's records with their paths under `base`.
fn old_with_base(old: &Value, base: &Path) -> Value {
    serde_json::from_str(&old.to_string().replace(FIXTURE_BASE, base.to_str().unwrap())).unwrap()
}

#[test]
fn the_manifest_watermark_and_the_update_check_marker_of_every_release_still_count() {
    for version in VERSIONS {
        let (_temp, base, _) = rig(version, |temp| temp.join("tablex"));
        let store = InstalledDriverStore::new(&base);
        let watermark: i64 = fs::read_to_string(store.manifest_watermark_path()).unwrap().trim().parse().unwrap();
        // A manifest older than the one this install accepted is still a replay.
        assert!(!store.accept_manifest_time(watermark - 1).unwrap(), "{version}");
        assert!(store.accept_manifest_time(watermark).unwrap(), "{version}");
        assert!(store.accept_manifest_time(watermark + 1).unwrap(), "{version}");
        assert!(!store.accept_manifest_time(watermark).unwrap(), "{version}: the watermark moved forward");
        // The marker is a file the app reads as seconds; this build must not have to rewrite it.
        let marker: i64 = fs::read_to_string(store.store_path().with_file_name("last-update-check")).unwrap().trim().parse().unwrap();
        assert!(marker > 0, "{version}");
    }
}

#[test]
fn a_store_of_every_release_at_the_legacy_location_moves_and_keeps_its_records() {
    for version in VERSIONS {
        // `<platform data dir>/Drivers` as the first releases kept it, next to `tablex/`.
        let (temp, legacy_base, old) = rig(version, |temp| temp.join("Application Support"));
        let new_base = legacy_base.join("tablex");
        // The fixture's paths are under `<base>/Drivers`: rebuilt below the legacy root.
        let store = InstalledDriverStore::new(&new_base);
        match store.migrate_legacy_location(&legacy_base).unwrap() {
            LegacyMigration::Moved { to, paths_rewritten, .. } => {
                assert_eq!(to, new_base.join("Drivers"), "{version}");
                let named = old.as_array().unwrap().iter().flat_map(|record| ["path", "previousPath"].map(|key| &record[key])).filter(|path| path.is_string()).count();
                assert_eq!(paths_rewritten, named, "{version}: every absolute path of a record (mongodb has two, sqlite one)");
            }
            other => panic!("{version}: {other:?}"),
        }
        let records = store.load_all().unwrap();
        assert_eq!(records.len(), old.as_array().unwrap().len(), "{version}");
        for record in records.values() {
            assert!(record.path.starts_with(new_base.join("Drivers")) && record.path.is_file(), "{version}: {}", record.path.display());
        }
        assert!(!legacy_base.join("Drivers").exists(), "{version}");
        drop(temp);
    }
}

/// How an install was accepted is a field the records of the earlier releases do not have: they read
/// as unknown, are written back without it (nothing is added to a record that never had it), and a
/// record that has it is written in the same camelCase as the rest, with the previous version's kept
/// for the rollback. A reader that does not know the field (an older `tablex-mcp` sharing the store)
/// ignores it: the record has no `deny_unknown_fields`.
#[test]
fn the_install_source_is_new_to_old_records_and_written_in_the_stores_own_style() {
    for version in VERSIONS {
        let (_temp, base, old) = rig(version, |temp| temp.join("tablex"));
        let store = InstalledDriverStore::new(&base);
        let records = store.load_all().unwrap();
        let with_source = WRITES_SOURCE.contains(version);
        if with_source {
            // As the release wrote them: the install source and, for the one it replaced, the previous one.
            assert_eq!((records["mongodb"].source, records["mongodb"].previous_source), (Some(InstallSource::Catalog), Some(mongodb_of(version).2)), "{version}");
            assert_eq!((records["sqlite"].source, records["sqlite"].previous_source), (Some(InstallSource::Catalog), None), "{version}");
            // An untouched round trip keeps what is there and adds nothing.
            store.save(records["sqlite"].clone()).unwrap();
            let sqlite = written(&store).as_array().unwrap().iter().find(|record| record["id"] == "sqlite").cloned().unwrap();
            assert!(sqlite["source"] == "catalog" && sqlite.get("previousSource").is_none(), "{version}: {sqlite}");
        } else {
            assert!(records.values().all(|record| record.source.is_none() && record.previous_source.is_none()), "{version}");
            // An untouched round trip does not invent the field.
            store.save(records["sqlite"].clone()).unwrap();
            for record in written(&store).as_array().unwrap() {
                assert!(record.get("source").is_none() && record.get("previousSource").is_none(), "{version}: {record}");
            }
        }

        // A new install over the old one records its source and the old record's (none): the old
        // record's other fields are still all there.
        let mut next = records["sqlite"].clone();
        next.version = "0.4.0".into();
        next.path = base.join("Drivers/v2/sqlite/0.4.0/libdbengine_sqlite.dylib");
        next.source = Some(InstallSource::Catalog);
        store.save_installed(next).unwrap();
        let sqlite = written(&store).as_array().unwrap().iter().find(|record| record["id"] == "sqlite").cloned().unwrap();
        assert_eq!(sqlite["source"], "catalog", "{version}");
        if with_source {
            assert_eq!(sqlite["previousSource"], "catalog", "{version}: the replaced install's source is kept for the rollback");
        } else {
            assert!(sqlite.get("previousSource").is_none(), "{version}: the previous version had none");
        }
        assert_eq!(sqlite["previousVersion"], "0.3.0", "{version}");
        let store_again = InstalledDriverStore::new(&base);
        assert_eq!(store_again.record("sqlite").unwrap().unwrap().source, Some(InstallSource::Catalog), "{version}");
        // Every other record is exactly what the release wrote.
        let others: Vec<Value> = old.as_array().unwrap().iter().filter(|record| record["id"] != "sqlite").cloned().collect();
        let now: Vec<Value> = written(&store).as_array().unwrap().iter().filter(|record| record["id"] != "sqlite").cloned().collect();
        assert_survives(&format!("{version}: the other records"), "", &old_with_base(&Value::Array(others), &base), &Value::Array(now));

        // The other way: a record with both fields reads back, and the rollback gives the previous one.
        let mut mongo = store.record("mongodb").unwrap().unwrap();
        (mongo.source, mongo.previous_source) = (Some(InstallSource::Catalog), Some(InstallSource::Developer));
        store.save(mongo).unwrap();
        let text = fs::read_to_string(store.store_path()).unwrap();
        assert!(text.contains("\"source\": \"catalog\"") && text.contains("\"previousSource\": \"developer\""), "{version}: {text}");
        assert_eq!(store.rollback("mongodb").unwrap().source, Some(InstallSource::Developer), "{version}");
    }
}

/// What tablex 0.1.12 and tablex-mcp 0.1.8 know of the install source: they read the whole record
/// list in one step, so a value outside these two fails the store and loses them every driver.
#[derive(serde::Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
enum SourceOf0112 {
    Catalog,
    Developer,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordOf0112 {
    id: String,
    #[serde(default)]
    source: Option<SourceOf0112>,
    #[serde(default)]
    previous_source: Option<SourceOf0112>,
}

/// A store this build writes, an imported file included, is read by the 0.1.12 reader. An import
/// is a developer install to it; a store a development build wrote with `local` still reads here.
#[test]
fn a_store_written_now_is_read_by_the_0112_reader_and_a_local_source_still_reads() {
    let (_temp, base, _old) = rig("v0.1.12", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let mut records = store.load_all().unwrap();
    let mut imported = records.remove("sqlite").unwrap();
    imported.source = Some(InstallSource::Developer);
    imported.previous_source = Some(InstallSource::Catalog);
    store.save(imported).unwrap();

    let text = fs::read_to_string(store.store_path()).unwrap();
    assert!(!text.contains("\"source\": \"local\""), "{text}");
    let read: Vec<RecordOf0112> = serde_json::from_str(&text).unwrap();
    let sqlite = read.iter().find(|record| record.id == "sqlite").unwrap();
    assert_eq!((&sqlite.source, &sqlite.previous_source), (&Some(SourceOf0112::Developer), &Some(SourceOf0112::Catalog)));

    let written = text.replace("\"source\": \"developer\"", "\"source\": \"local\"");
    assert_ne!(written, text);
    fs::write(store.store_path(), written).unwrap();
    assert_eq!(store.record("sqlite").unwrap().unwrap().source, Some(InstallSource::Developer));
}

/// An imported driver is a developer install in the store (v0.1.13 writes `developer`, never a value of
/// its own, so 0.1.12 and `tablex-mcp` 0.1.8 still read the whole store). The v0.1.13 set holds one: it
/// loads with that source and no previous one, a round trip keeps it as written, the store as a whole
/// is what the 0.1.12 reader takes, and a rollback of another driver leaves it alone.
#[test]
fn an_imported_driver_of_v0_1_13_loads_as_a_developer_install_and_stays_one() {
    let (_temp, base, old) = rig("v0.1.13", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let records = store.load_all().unwrap();
    let duckdb = &records["duckdb"];
    assert_eq!((duckdb.source, duckdb.previous_source, duckdb.disabled), (Some(InstallSource::Developer), None, false));
    assert_eq!((duckdb.version.as_str(), duckdb.team_id.as_str(), duckdb.uri_schemes.as_slice()), ("0.1.0", "", ["duckdb".to_owned()].as_slice()));
    assert!(duckdb.path.starts_with(&base) && duckdb.path.is_file());

    // The 0.1.12 reader reads the store the fixture holds, and the one after the store has written it.
    let text = fs::read_to_string(store.store_path()).unwrap();
    let read_as_0112 = |text: &str| -> Vec<RecordOf0112> { serde_json::from_str(text).unwrap() };
    assert_eq!(read_as_0112(&text).len(), 3);

    assert!(store.set_disabled("duckdb", true).unwrap());
    assert!(store.set_disabled("duckdb", false).unwrap());
    store.save(records["sqlite"].clone()).unwrap();
    assert_survives("v0.1.13: installed-drivers.json", "", &old_with_base(&old, &base), &written(&store));
    let after = fs::read_to_string(store.store_path()).unwrap();
    assert_eq!(read_as_0112(&after).iter().find(|record| record.id == "duckdb").unwrap().source, Some(SourceOf0112::Developer));
    assert_eq!(store.load_all().unwrap(), records);

    store.rollback("mongodb").unwrap();
    assert_eq!(store.record("duckdb").unwrap().unwrap(), *duckdb);
}

/// The installed tools (`<data dir>/tools/<id>/installed.json` and the executable beside it, v0.1.13 set:
/// `tablex-mcp` 0.1.9) are read as installed while the executable is the file the record names, and a
/// changed executable reads as not installed rather than as an error.
#[test]
fn the_installed_tool_of_v0_1_13_is_read_and_a_changed_executable_is_not_trusted() {
    use engine_driver_host::{ToolStore};
    let temp = tempfile::tempdir().unwrap();
    let tools = temp.path().join("tablex").join("tools");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat/v0.1.13/tablex/tools/tablex-mcp");
    fs::create_dir_all(tools.join("tablex-mcp")).unwrap();
    let store = ToolStore::new(&tools);
    fs::copy(fixture.join("installed.json"), tools.join("tablex-mcp/installed.json")).unwrap();
    // The executable is `tablex-mcp.exe` on Windows: the stub is put where the store looks for it.
    let executable = store.executable_path("tablex-mcp").unwrap();
    fs::copy(fixture.join("tablex-mcp"), &executable).unwrap();

    let record = store.installed("tablex-mcp").unwrap().expect("the tool of 0.1.13 is installed");
    assert_eq!((record.id.as_str(), record.version.as_str(), record.size_bytes), ("tablex-mcp", "0.1.9", 55));
    assert_eq!(record.installed_at, "2026-11-20T09:20:00Z");
    assert!(record.requires.is_empty());
    assert!(store.installed("sql-formatter").unwrap().is_none(), "a tool that was never installed");

    fs::write(&executable, b"another file of another size").unwrap();
    assert!(store.installed("tablex-mcp").unwrap().is_none(), "the file is not the one the record names");
}

/// What the v0.1.15 set holds beside the earlier ones: the SQL Server driver 0.1.2 (a catalog install, under
/// its two URI schemes) in the driver store, and `tablex-mcp` 0.1.12 as the installed tool.
#[test]
fn the_sql_server_driver_and_the_mcp_tool_of_v0_1_15_are_read_as_installed() {
    use engine_driver_host::ToolStore;
    let (_temp, base, _old) = rig("v0.1.15", |temp| temp.join("tablex"));
    let records = InstalledDriverStore::new(&base).load_all().unwrap();
    let mssql = &records["mssql"];
    assert_eq!((mssql.version.as_str(), mssql.source, mssql.previous_source, mssql.disabled), ("0.1.2", Some(InstallSource::Catalog), None, false));
    assert_eq!(mssql.uri_schemes, ["sqlserver", "mssql"]);
    assert!(mssql.path.starts_with(&base) && mssql.path.is_file());

    let temp = tempfile::tempdir().unwrap();
    let tools = temp.path().join("tablex").join("tools");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat/v0.1.15/tablex/tools/tablex-mcp");
    fs::create_dir_all(tools.join("tablex-mcp")).unwrap();
    let store = ToolStore::new(&tools);
    fs::copy(fixture.join("installed.json"), tools.join("tablex-mcp/installed.json")).unwrap();
    fs::copy(fixture.join("tablex-mcp"), store.executable_path("tablex-mcp").unwrap()).unwrap();
    let record = store.installed("tablex-mcp").unwrap().expect("the tool of 0.1.15 is installed");
    assert_eq!((record.version.as_str(), record.size_bytes, record.installed_at.as_str()), ("0.1.12", 55, "2026-12-02T09:20:00Z"));
}

/// What the v0.1.16 set holds beside the earlier ones: the Oracle driver 0.1.0 (a catalog install, URI scheme `oracle`) in the
/// driver store next to the SQL Server one, and `tablex-mcp` 0.1.13 as the installed tool.
#[test]
fn the_oracle_driver_and_the_mcp_tool_of_v0_1_16_are_read_as_installed() {
    use engine_driver_host::ToolStore;
    let (_temp, base, _old) = rig("v0.1.16", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let records = store.load_all().unwrap();
    assert_eq!(records.keys().map(String::as_str).collect::<Vec<_>>(), ["duckdb", "mongodb", "mssql", "oracle", "sqlite"]);
    let oracle = &records["oracle"];
    assert_eq!((oracle.version.as_str(), oracle.source, oracle.previous_source, oracle.disabled, oracle.app_abi_version), ("0.1.0", Some(InstallSource::Catalog), None, false, 2));
    assert_eq!(oracle.uri_schemes, ["oracle"]);
    assert!(oracle.path.starts_with(&base) && oracle.path.is_file());
    assert_eq!(records["mssql"].version, "0.1.2", "the record of the release before is still there");
    // A write that touches another record keeps the Oracle one as it was.
    assert!(store.set_disabled("sqlite", false).unwrap());
    assert_eq!(store.load_all().unwrap()["oracle"], *oracle);

    let temp = tempfile::tempdir().unwrap();
    let tools = temp.path().join("tablex").join("tools");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat/v0.1.16/tablex/tools/tablex-mcp");
    fs::create_dir_all(tools.join("tablex-mcp")).unwrap();
    let store = ToolStore::new(&tools);
    fs::copy(fixture.join("installed.json"), tools.join("tablex-mcp/installed.json")).unwrap();
    fs::copy(fixture.join("tablex-mcp"), store.executable_path("tablex-mcp").unwrap()).unwrap();
    let record = store.installed("tablex-mcp").unwrap().expect("the tool of 0.1.16 is installed");
    assert_eq!((record.version.as_str(), record.size_bytes, record.installed_at.as_str()), ("0.1.13", 55, "2026-12-04T09:20:00Z"));
}

/// What the v0.1.17 set holds beside the earlier ones: the PostgreSQL driver 0.1.8 and the MySQL and MariaDB drivers 0.1.6 (catalog
/// installs, each under its URI scheme(s)) in the driver store, `tablex-mcp` still 0.1.13 as the installed tool. The format of a
/// record did not change; the records of the release before are all still there as they were.
#[test]
fn the_postgres_mysql_and_mariadb_drivers_and_the_mcp_tool_of_v0_1_17_are_read_as_installed() {
    use engine_driver_host::ToolStore;
    let (_temp, base, _old) = rig("v0.1.17", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let records = store.load_all().unwrap();
    assert_eq!(records.keys().map(String::as_str).collect::<Vec<_>>(), ["duckdb", "mariadb", "mongodb", "mssql", "mysql", "oracle", "postgres", "sqlite"]);
    for (id, version, schemes) in [("postgres", "0.1.8", &["postgres", "postgresql"][..]), ("mysql", "0.1.6", &["mysql"]), ("mariadb", "0.1.6", &["mariadb"])] {
        let record = &records[id];
        assert_eq!((record.version.as_str(), record.source, record.previous_source, record.disabled, record.app_abi_version), (version, Some(InstallSource::Catalog), None, false, 2), "{id}");
        assert_eq!(record.uri_schemes, schemes, "{id}");
        assert!(record.path.starts_with(&base) && record.path.is_file(), "{id}");
    }
    assert_eq!((records["oracle"].version.as_str(), records["mssql"].version.as_str()), ("0.1.0", "0.1.2"), "the records of the releases before are still there");
    // A write that touches another record keeps the new ones as they were.
    assert!(store.set_disabled("sqlite", false).unwrap());
    for id in ["postgres", "mysql", "mariadb"] {
        assert_eq!(store.load_all().unwrap()[id], records[id], "{id}");
    }
    // The install of a newer version keeps the then-current one for the way back.
    let mut next = records["postgres"].clone();
    next.version = "0.1.9".into();
    next.path = base.join("Drivers/v2/postgres/0.1.9/libdbengine_postgres.dylib");
    store.save_installed(next).unwrap();
    assert_eq!(store.record("postgres").unwrap().unwrap().previous_version.as_deref(), Some("0.1.8"));

    let temp = tempfile::tempdir().unwrap();
    let tools = temp.path().join("tablex").join("tools");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat/v0.1.17/tablex/tools/tablex-mcp");
    fs::create_dir_all(tools.join("tablex-mcp")).unwrap();
    let store = ToolStore::new(&tools);
    fs::copy(fixture.join("installed.json"), tools.join("tablex-mcp/installed.json")).unwrap();
    fs::copy(fixture.join("tablex-mcp"), store.executable_path("tablex-mcp").unwrap()).unwrap();
    let record = store.installed("tablex-mcp").unwrap().expect("the tool of 0.1.17 is installed");
    assert_eq!((record.version.as_str(), record.size_bytes, record.installed_at.as_str()), ("0.1.13", 55, "2026-12-04T09:20:00Z"));
}

/// What the v0.1.18 set holds beside the earlier ones: the PostgreSQL driver 0.1.9, the DuckDB driver 0.1.3 (a catalog update of the
/// developer-installed 0.1.0, which stays the way back), the MongoDB driver 0.2.8 (over 0.2.0) and the new IBM Db2 driver 0.1.0 (a
/// catalog install under the URI scheme `db2`). The format of a record did not change; `tablex-mcp` stays 0.1.13.
#[test]
fn the_drivers_and_the_mcp_tool_of_v0_1_18_are_read_as_installed() {
    use engine_driver_host::ToolStore;
    let (_temp, base, _old) = rig("v0.1.18", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let records = store.load_all().unwrap();
    assert_eq!(records.keys().map(String::as_str).collect::<Vec<_>>(), ["db2", "duckdb", "mariadb", "mongodb", "mssql", "mysql", "oracle", "postgres", "sqlite"]);
    for (id, version, previous, schemes) in [
        ("postgres", "0.1.9", Some("0.1.8"), &["postgres", "postgresql"][..]),
        ("duckdb", "0.1.3", Some("0.1.0"), &["duckdb"]),
        ("mongodb", "0.2.8", Some("0.2.0"), &["mongodb", "mongodb+srv"]),
        ("db2", "0.1.0", None, &["db2"]),
    ] {
        let record = &records[id];
        assert_eq!((record.version.as_str(), record.previous_version.as_deref(), record.source, record.disabled, record.app_abi_version), (version, previous, Some(InstallSource::Catalog), false, 2), "{id}");
        assert_eq!(record.uri_schemes, schemes, "{id}");
        assert!(record.path.starts_with(&base) && record.path.is_file(), "{id}");
        assert_eq!(record.previous_path.as_ref().is_some_and(|path| path.is_file()), previous.is_some(), "{id}");
    }
    assert_eq!(records["duckdb"].previous_source, Some(InstallSource::Developer), "the install the update replaced was an imported one");
    assert_eq!((records["mysql"].version.as_str(), records["mariadb"].version.as_str(), records["oracle"].version.as_str(), records["mssql"].version.as_str()), ("0.1.6", "0.1.6", "0.1.0", "0.1.2"), "the records of the releases before are still there");
    // A write that touches another record keeps the new ones as they were, and the rollback of one is the version it replaced.
    assert!(store.set_disabled("sqlite", false).unwrap());
    for id in ["postgres", "duckdb", "mongodb", "db2"] {
        assert_eq!(store.load_all().unwrap()[id], records[id], "{id}");
    }
    let rolled = store.rollback("duckdb").unwrap();
    assert_eq!((rolled.version.as_str(), rolled.source), ("0.1.0", Some(InstallSource::Developer)));

    let temp = tempfile::tempdir().unwrap();
    let tools = temp.path().join("tablex").join("tools");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat/v0.1.18/tablex/tools/tablex-mcp");
    fs::create_dir_all(tools.join("tablex-mcp")).unwrap();
    let store = ToolStore::new(&tools);
    fs::copy(fixture.join("installed.json"), tools.join("tablex-mcp/installed.json")).unwrap();
    fs::copy(fixture.join("tablex-mcp"), store.executable_path("tablex-mcp").unwrap()).unwrap();
    let record = store.installed("tablex-mcp").unwrap().expect("the tool of 0.1.18 is installed");
    assert_eq!((record.version.as_str(), record.size_bytes, record.installed_at.as_str()), ("0.1.13", 55, "2026-12-04T09:20:00Z"));
}

/// What the v0.1.19 set holds beside the earlier ones: the Redis driver 0.1.5 (a catalog update of 0.1.3, the release that connects to
/// Sentinels and clusters; its record is as any other: the capability it adds is read from the library, not stored). The other
/// records are the v0.1.18 ones, `tablex-mcp` stays 0.1.13, and the update-check marker of the app (`last-update-check-app`, the
/// version that made the check) sits beside the time, which an older build still reads as the seconds it always was.
#[test]
fn the_redis_driver_and_the_update_check_marker_of_v0_1_19_are_read_as_installed() {
    use engine_driver_host::ToolStore;
    let (_temp, base, old) = rig("v0.1.19", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let records = store.load_all().unwrap();
    assert_eq!(
        records.keys().map(String::as_str).collect::<Vec<_>>(),
        ["db2", "duckdb", "mariadb", "mongodb", "mssql", "mysql", "oracle", "postgres", "redis", "sqlite"]
    );
    let redis = &records["redis"];
    assert_eq!((redis.version.as_str(), redis.previous_version.as_deref(), redis.source, redis.previous_source), ("0.1.5", Some("0.1.3"), Some(InstallSource::Catalog), Some(InstallSource::Catalog)));
    assert_eq!((redis.disabled, redis.app_abi_version, redis.uri_schemes.as_slice()), (false, 2, ["redis".to_owned(), "rediss".to_owned()].as_slice()));
    assert!(redis.path.starts_with(&base) && redis.path.is_file() && redis.previous_path.as_ref().is_some_and(|path| path.is_file()));
    // The records of 0.1.18 are as they were, and a write that touches another one keeps the Redis record as it is.
    for (id, version) in [("postgres", "0.1.9"), ("duckdb", "0.1.3"), ("mongodb", "0.2.8"), ("db2", "0.1.0")] {
        assert_eq!(records[id].version, version, "{id}");
    }
    assert!(store.set_disabled("sqlite", false).unwrap());
    assert!(store.set_disabled("sqlite", true).unwrap());
    assert_eq!(store.load_all().unwrap()["redis"], records["redis"]);
    assert_survives("v0.1.19: installed-drivers.json", "", &old_with_base(&old, &base), &written(&store));
    let rolled = store.rollback("redis").unwrap();
    assert_eq!((rolled.version.as_str(), rolled.source), ("0.1.3", Some(InstallSource::Catalog)));

    // The marker: the seconds in the file an older build reads, and the app version next to it.
    let marker = store.store_path().with_file_name("last-update-check-app");
    assert_eq!(fs::read_to_string(marker).unwrap(), "0.1.19\n");
    assert!(fs::read_to_string(store.store_path().with_file_name("last-update-check")).unwrap().trim().parse::<i64>().unwrap() > 0);

    let temp = tempfile::tempdir().unwrap();
    let tools = temp.path().join("tablex").join("tools");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat/v0.1.19/tablex/tools/tablex-mcp");
    fs::create_dir_all(tools.join("tablex-mcp")).unwrap();
    let store = ToolStore::new(&tools);
    fs::copy(fixture.join("installed.json"), tools.join("tablex-mcp/installed.json")).unwrap();
    fs::copy(fixture.join("tablex-mcp"), store.executable_path("tablex-mcp").unwrap()).unwrap();
    let record = store.installed("tablex-mcp").unwrap().expect("the tool of 0.1.19 is installed");
    assert_eq!((record.version.as_str(), record.size_bytes, record.installed_at.as_str()), ("0.1.13", 55, "2026-12-04T09:20:00Z"));
}

/// 0.1.20 changed no driver and no tool: the v0.1.20 set holds the driver records and the installed tool of the v0.1.19 one byte for byte, and
/// only the two markers moved on, `last-update-check-app` (the version that made the check) now saying `0.1.20`.
#[test]
fn the_drivers_and_the_mcp_tool_of_v0_1_20_are_the_v0_1_19_ones_and_the_marker_names_0_1_20() {
    let name = "installed-drivers.json";
    assert_eq!(fs::read(fixture_v2("v0.1.19").join(name)).unwrap(), fs::read(fixture_v2("v0.1.20").join(name)).unwrap(), "{name}");
    let tool = |version: &str| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat").join(version).join("tablex/tools/tablex-mcp");
    for name in ["installed.json", "tablex-mcp"] {
        assert_eq!(fs::read(tool("v0.1.19").join(name)).unwrap(), fs::read(tool("v0.1.20").join(name)).unwrap(), "{name}");
    }
    let (_temp, base, _old) = rig("v0.1.20", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let (_old_temp, old_base, _) = rig("v0.1.19", |temp| temp.join("tablex"));
    let describe = |records: std::collections::BTreeMap<String, engine_driver_host::InstalledDriverRecord>| {
        records.into_iter().map(|(id, record)| (id, record.version, record.previous_version, record.source, record.previous_source, record.disabled, record.uri_schemes)).collect::<Vec<_>>()
    };
    assert_eq!(describe(store.load_all().unwrap()), describe(InstalledDriverStore::new(&old_base).load_all().unwrap()));
    let marker = |dir: &Path| fs::read_to_string(dir.join("Drivers/v2/last-update-check-app")).unwrap();
    assert_eq!((marker(&base).as_str(), marker(&old_base).as_str()), ("0.1.20\n", "0.1.19\n"));
    let seconds = |dir: &Path, file: &str| fs::read_to_string(dir.join("Drivers/v2").join(file)).unwrap().trim().parse::<i64>().unwrap();
    for file in ["last-update-check", "manifest-generated-at"] {
        assert!(seconds(&base, file) > seconds(&old_base, file), "{file}: moved on");
    }
}

/// 0.1.21 changed no driver store format and no tool record: the v0.1.21 set holds the driver records and the installed tool of the v0.1.20
/// one byte for byte, and only the two markers moved on, `last-update-check-app` (the version that made the check) now saying `0.1.21`.
#[test]
fn the_drivers_and_the_mcp_tool_of_v0_1_21_are_the_v0_1_20_ones_and_the_marker_names_0_1_21() {
    let name = "installed-drivers.json";
    assert_eq!(fs::read(fixture_v2("v0.1.20").join(name)).unwrap(), fs::read(fixture_v2("v0.1.21").join(name)).unwrap(), "{name}");
    let tool = |version: &str| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat").join(version).join("tablex/tools/tablex-mcp");
    for name in ["installed.json", "tablex-mcp"] {
        assert_eq!(fs::read(tool("v0.1.20").join(name)).unwrap(), fs::read(tool("v0.1.21").join(name)).unwrap(), "{name}");
    }
    let (_temp, base, _old) = rig("v0.1.21", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let (_old_temp, old_base, _) = rig("v0.1.20", |temp| temp.join("tablex"));
    let describe = |records: std::collections::BTreeMap<String, engine_driver_host::InstalledDriverRecord>| {
        records.into_iter().map(|(id, record)| (id, record.version, record.previous_version, record.source, record.previous_source, record.disabled, record.uri_schemes)).collect::<Vec<_>>()
    };
    assert_eq!(describe(store.load_all().unwrap()), describe(InstalledDriverStore::new(&old_base).load_all().unwrap()));
    let marker = |dir: &Path| fs::read_to_string(dir.join("Drivers/v2/last-update-check-app")).unwrap();
    assert_eq!((marker(&base).as_str(), marker(&old_base).as_str()), ("0.1.21\n", "0.1.20\n"));
    let seconds = |dir: &Path, file: &str| fs::read_to_string(dir.join("Drivers/v2").join(file)).unwrap().trim().parse::<i64>().unwrap();
    for file in ["last-update-check", "manifest-generated-at"] {
        assert!(seconds(&base, file) > seconds(&old_base, file), "{file}: moved on");
    }
}

/// What the v0.1.23 set holds beside the v0.1.22 one: the Trino and Cassandra drivers 0.1.0 (catalog installs, one URI scheme each; the
/// ScyllaDB preset runs on the Cassandra driver). The format of a record did not change and the other records and the installed tool are the
/// v0.1.22 ones; the update-check marker of the app (`last-update-check-app`) says `0.1.23`.
#[test]
fn the_trino_and_cassandra_drivers_of_v0_1_23_are_read_as_installed_and_the_rest_is_the_v0_1_22_set() {
    let (_temp, base, _old) = rig("v0.1.23", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let records = store.load_all().unwrap();
    assert_eq!(
        records.keys().map(String::as_str).collect::<Vec<_>>(),
        ["cassandra", "db2", "duckdb", "mariadb", "mongodb", "mssql", "mysql", "oracle", "postgres", "redis", "sqlite", "trino"]
    );
    for (id, scheme) in [("trino", "trino"), ("cassandra", "cassandra")] {
        let record = &records[id];
        assert_eq!((record.version.as_str(), record.previous_version.as_deref(), record.source, record.disabled, record.app_abi_version), ("0.1.0", None, Some(InstallSource::Catalog), false, 2), "{id}");
        assert_eq!(record.uri_schemes, [scheme], "{id}");
        assert!(record.path.starts_with(&base) && record.path.is_file(), "{id}");
    }
    // The records of the release before are as they were, and a write that touches another record keeps the new ones.
    let (_old_temp, old_base, _) = rig("v0.1.22", |temp| temp.join("tablex"));
    let before = InstalledDriverStore::new(&old_base).load_all().unwrap();
    for (id, old) in &before {
        let (new, old) = (&records[id], old);
        assert_eq!((&new.version, &new.previous_version, new.source, new.previous_source, new.disabled, &new.uri_schemes), (&old.version, &old.previous_version, old.source, old.previous_source, old.disabled, &old.uri_schemes), "{id}");
    }
    assert!(store.set_disabled("sqlite", false).unwrap());
    assert!(store.set_disabled("sqlite", true).unwrap());
    for id in ["trino", "cassandra"] {
        assert_eq!(store.load_all().unwrap()[id], records[id], "{id}");
    }
    let marker = |dir: &Path| fs::read_to_string(dir.join("Drivers/v2/last-update-check-app")).unwrap();
    assert_eq!((marker(&base).as_str(), marker(&old_base).as_str()), ("0.1.23\n", "0.1.22\n"));
    let tool = |version: &str| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat").join(version).join("tablex/tools/tablex-mcp");
    for name in ["installed.json", "tablex-mcp"] {
        assert_eq!(fs::read(tool("v0.1.22").join(name)).unwrap(), fs::read(tool("v0.1.23").join(name)).unwrap(), "{name}");
    }
}

/// What the v0.1.24 set holds beside the v0.1.23 one: the Elasticsearch driver 0.1.0 (a catalog install under the URI schemes of both
/// servers) and `tablex-mcp` 0.1.19 as the installed tool. The format of the records did not change and the other drivers are the
/// v0.1.23 ones; the update-check marker of the app (`last-update-check-app`) says `0.1.24`.
#[test]
fn the_elasticsearch_driver_and_the_mcp_tool_of_v0_1_24_are_read_as_installed_and_the_rest_is_the_v0_1_23_set() {
    let (_temp, base, _old) = rig("v0.1.24", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let records = store.load_all().unwrap();
    assert_eq!(
        records.keys().map(String::as_str).collect::<Vec<_>>(),
        ["cassandra", "db2", "duckdb", "elasticsearch", "mariadb", "mongodb", "mssql", "mysql", "oracle", "postgres", "redis", "sqlite", "trino"]
    );
    let record = &records["elasticsearch"];
    assert_eq!((record.version.as_str(), record.previous_version.as_deref(), record.source, record.disabled, record.app_abi_version), ("0.1.0", None, Some(InstallSource::Catalog), false, 2));
    assert_eq!(record.uri_schemes, ["elasticsearch", "opensearch"]);
    assert!(record.path.starts_with(&base) && record.path.is_file());
    // The records of the release before are as they were, and a write that touches another record keeps the new one.
    let (_old_temp, old_base, _) = rig("v0.1.23", |temp| temp.join("tablex"));
    let before = InstalledDriverStore::new(&old_base).load_all().unwrap();
    for (id, old) in &before {
        let new = &records[id];
        assert_eq!((&new.version, &new.previous_version, new.source, new.previous_source, new.disabled, &new.uri_schemes), (&old.version, &old.previous_version, old.source, old.previous_source, old.disabled, &old.uri_schemes), "{id}");
    }
    assert!(store.set_disabled("sqlite", false).unwrap());
    assert!(store.set_disabled("sqlite", true).unwrap());
    assert_eq!(store.load_all().unwrap()["elasticsearch"], records["elasticsearch"]);
    let marker = |dir: &Path| fs::read_to_string(dir.join("Drivers/v2/last-update-check-app")).unwrap();
    assert_eq!((marker(&base).as_str(), marker(&old_base).as_str()), ("0.1.24\n", "0.1.23\n"));

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat/v0.1.24/tablex/tools/tablex-mcp");
    let temp = tempfile::tempdir().unwrap();
    let tools = temp.path().join("tools");
    fs::create_dir_all(tools.join("tablex-mcp")).unwrap();
    let store = engine_driver_host::ToolStore::new(&tools);
    fs::copy(fixture.join("installed.json"), tools.join("tablex-mcp/installed.json")).unwrap();
    // The executable is `tablex-mcp.exe` on Windows: the stub is put where the store looks for it.
    fs::copy(fixture.join("tablex-mcp"), store.executable_path("tablex-mcp").unwrap()).unwrap();
    let record = store.installed("tablex-mcp").unwrap().expect("the tool of 0.1.24 is installed");
    assert_eq!((record.version.as_str(), record.size_bytes, record.installed_at.as_str()), ("0.1.19", 55, "2026-12-22T09:20:00Z"));
}

/// What the v0.1.25 set holds beside the v0.1.24 one: the Kafka and NATS drivers 0.1.0, the SQL Server driver updated to 0.1.3 (the
/// 0.1.2 of the sets before is the way back) and `tablex-mcp` 0.1.20 as the installed tool. The format of the records did not change
/// and the other drivers are the v0.1.24 ones; the update-check marker of the app says `0.1.25`.
#[test]
fn the_kafka_and_nats_drivers_of_v0_1_25_are_read_as_installed_and_the_rest_is_the_v0_1_24_set() {
    let (_temp, base, _old) = rig("v0.1.25", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let records = store.load_all().unwrap();
    let (_old_temp, old_base, _) = rig("v0.1.24", |temp| temp.join("tablex"));
    let before = InstalledDriverStore::new(&old_base).load_all().unwrap();
    assert_eq!(records.keys().filter(|id| !before.contains_key(*id)).map(String::as_str).collect::<Vec<_>>(), ["kafka", "nats"]);
    for id in ["kafka", "nats"] {
        let record = &records[id];
        assert_eq!((record.version.as_str(), record.previous_version.as_deref(), record.source, record.disabled, record.app_abi_version), ("0.1.0", None, Some(InstallSource::Catalog), false, 2), "{id}");
        assert_eq!(record.uri_schemes, [id]);
        assert!(record.path.starts_with(&base) && record.path.is_file());
    }
    let mssql = &records["mssql"];
    assert_eq!((mssql.version.as_str(), mssql.previous_version.as_deref(), mssql.source, mssql.previous_source), ("0.1.3", Some("0.1.2"), Some(InstallSource::Catalog), Some(InstallSource::Catalog)));
    for (id, old) in before.iter().filter(|(id, _)| *id != "mssql") {
        let new = &records[id];
        assert_eq!((&new.version, &new.previous_version, new.source, new.previous_source, new.disabled, &new.uri_schemes), (&old.version, &old.previous_version, old.source, old.previous_source, old.disabled, &old.uri_schemes), "{id}");
    }
    // The update of SQL Server can be undone, and a write that touches one record keeps the new ones.
    let rolled_back = store.rollback("mssql").unwrap();
    assert_eq!(rolled_back.version, "0.1.2");
    let after = store.load_all().unwrap();
    assert_eq!((&after["kafka"], &after["nats"]), (&records["kafka"], &records["nats"]));
    assert_marker_and_tool("v0.1.25", &base, "0.1.20", "2026-12-23T09:20:00Z");
}

/// What the v0.1.26 set holds beside the v0.1.25 one: the DynamoDB driver 0.1.0 and `tablex-mcp` 0.1.21 as the installed tool. The
/// other drivers are the v0.1.25 ones; the update-check marker of the app says `0.1.26`.
#[test]
fn the_dynamodb_driver_and_the_mcp_tool_of_v0_1_26_are_read_as_installed_and_the_rest_is_the_v0_1_25_set() {
    let (_temp, base, _old) = rig("v0.1.26", |temp| temp.join("tablex"));
    let store = InstalledDriverStore::new(&base);
    let records = store.load_all().unwrap();
    let (_old_temp, old_base, _) = rig("v0.1.25", |temp| temp.join("tablex"));
    let before = InstalledDriverStore::new(&old_base).load_all().unwrap();
    assert_eq!(records.keys().filter(|id| !before.contains_key(*id)).map(String::as_str).collect::<Vec<_>>(), ["dynamodb"]);
    let record = &records["dynamodb"];
    assert_eq!((record.version.as_str(), record.previous_version.as_deref(), record.source, record.disabled, record.app_abi_version), ("0.1.0", None, Some(InstallSource::Catalog), false, 2));
    assert_eq!(record.uri_schemes, ["dynamodb"]);
    assert!(record.path.starts_with(&base) && record.path.is_file());
    for (id, old) in &before {
        let new = &records[id];
        assert_eq!((&new.version, &new.previous_version, new.source, new.previous_source, new.disabled, &new.uri_schemes), (&old.version, &old.previous_version, old.source, old.previous_source, old.disabled, &old.uri_schemes), "{id}");
    }
    assert!(store.set_disabled("sqlite", false).unwrap());
    assert!(store.set_disabled("sqlite", true).unwrap());
    assert_eq!(store.load_all().unwrap()["dynamodb"], records["dynamodb"]);
    assert_marker_and_tool("v0.1.26", &base, "0.1.21", "2026-12-24T09:20:00Z");
}

/// The update-check marker of the app and the installed `tablex-mcp` of a set.
fn assert_marker_and_tool(version: &str, base: &Path, tool_version: &str, installed_at: &str) {
    assert_eq!(fs::read_to_string(base.join("Drivers/v2/last-update-check-app")).unwrap(), format!("{}\n", &version[1..]));
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat").join(version).join("tablex/tools/tablex-mcp");
    let temp = tempfile::tempdir().unwrap();
    let tools = temp.path().join("tools");
    fs::create_dir_all(tools.join("tablex-mcp")).unwrap();
    let store = engine_driver_host::ToolStore::new(&tools);
    fs::copy(fixture.join("installed.json"), tools.join("tablex-mcp/installed.json")).unwrap();
    // The executable is `tablex-mcp.exe` on Windows: the stub is put where the store looks for it.
    fs::copy(fixture.join("tablex-mcp"), store.executable_path("tablex-mcp").unwrap()).unwrap();
    let record = store.installed("tablex-mcp").unwrap().expect("the tool of the set is installed");
    assert_eq!((record.version.as_str(), record.size_bytes, record.installed_at.as_str()), (tool_version, 55, installed_at));
}
