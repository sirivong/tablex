// Connection presets (TiDB, YugabyteDB, CockroachDB, TimescaleDB, Dolt, Valkey, Dragonfly, KeyDB, FerretDB, Materialize, QuestDB,
// StarRocks, Apache Doris, OceanBase, Databend, PGlite, openGauss) against a live server of
// each. They reuse the generic live helpers of the driver they ride on (navigator, edit and
// Properties, Process List, the Redis and MongoDB tabs), with the connection marked as the preset
// so its quirks apply. Every test is `#[ignore]`d and needs its own URI:
//
//   TABLEX_TEST_TIDB_URI         mysql://root@127.0.0.1:4000/tablex
//   TABLEX_TEST_YUGABYTE_URI     postgresql://yugabyte:yugabyte@127.0.0.1:5433/tablex
//   TABLEX_TEST_COCKROACH_URI    postgresql://root@127.0.0.1:26257/tablex
//   TABLEX_TEST_TIMESCALE_URI    postgresql://postgres:<password>@127.0.0.1:5432/tablex
//   TABLEX_TEST_DOLT_URI         mysql://root@127.0.0.1:3306/tablex
//   TABLEX_TEST_VALKEY_URI       redis://127.0.0.1:6379
//   TABLEX_TEST_DRAGONFLY_URI    redis://127.0.0.1:6379
//   TABLEX_TEST_KEYDB_URI        redis://127.0.0.1:6379
//   TABLEX_TEST_FERRET_URI       mongodb://127.0.0.1:27017
//   TABLEX_TEST_MATERIALIZE_URI  postgresql://materialize@127.0.0.1:6875/materialize
//   TABLEX_TEST_QUESTDB_URI      postgresql://admin:<password>@127.0.0.1:8812/qdb
//   TABLEX_TEST_STARROCKS_URI    mysql://root@127.0.0.1:9030/tablex
//   TABLEX_TEST_DORIS_URI        mysql://root@127.0.0.1:9030/tablex
//   TABLEX_TEST_OCEANBASE_URI    mysql://root%40test@127.0.0.1:2881/tablex
//   TABLEX_TEST_DATABEND_URI     mysql://<user>:<password>@127.0.0.1:3307/tablex
//   TABLEX_TEST_PGLITE_URI       postgresql://postgres@127.0.0.1:5432/postgres?sslmode=disable
//   TABLEX_TEST_OPENGAUSS_URI    postgresql://gaussdb:<password>@127.0.0.1:5432/tablex?sslmode=disable
//
// The databases (`tablex` on the SQL ones, `tablex_seed` with one collection on FerretDB) must exist. Run them with `--run-ignored only` and the
// exact test names; a container per preset is all they need.

use engine_connect::preset::{self, Preset};

thread_local! {
    static PRESET_UNDER_TEST: std::cell::Cell<Option<&'static Preset>> = const { std::cell::Cell::new(None) };
}

/// What the rigs of the generic live helpers put in their saved connection.
fn tested_preset() -> Option<&'static Preset> {
    PRESET_UNDER_TEST.get()
}

fn use_preset(id: &str) {
    PRESET_UNDER_TEST.set(Some(preset::by_id(id).expect("a known preset")));
}

const PG_DRIVER: (&str, &str) = ("dbengine-postgres", "abi-v2");
const MYSQL_DRIVER: (&str, &str) = ("dbengine-mysql", "abi-v2");

/// The tables of the Properties check; the child goes first when they are dropped.
const PRESET_PARENT: &str = "tablex_preset_parent";
const PRESET_CHILD: &str = "tablex_preset_child";

/// A table with a key, a foreign key and an index: open it, then Properties shows each of them and
/// the DDL view builds a `CREATE TABLE`. No error may reach the log.
fn live_preset_views(
    cx: &mut TestAppContext,
    id: &str,
    (kind, driver): (ConnectionKind, (&'static str, &'static str)),
    env: &str,
    schema: Option<&str>,
) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated test server URI");
        return;
    };
    use_preset(id);
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let mut rig = SqlRig::new(cx, kind, driver, &uri);
    let _parent = DropScratchTable(rig.session.clone(), PRESET_PARENT);
    let _child = DropScratchTable(rig.session.clone(), PRESET_CHILD);
    for table in [PRESET_CHILD, PRESET_PARENT] {
        exec_confirmed(&rig.session, &format!("DROP TABLE IF EXISTS {table}"));
    }
    exec_confirmed(&rig.session, &format!("CREATE TABLE {PRESET_PARENT} (id integer PRIMARY KEY, name varchar(30))"));
    exec_confirmed(
        &rig.session,
        &format!(
            "CREATE TABLE {PRESET_CHILD} (id integer PRIMARY KEY, parent_id integer, note varchar(30), \
             CONSTRAINT tablex_preset_fk FOREIGN KEY (parent_id) REFERENCES {PRESET_PARENT} (id))"
        ),
    );
    exec_confirmed(&rig.session, &format!("CREATE INDEX tablex_preset_note_idx ON {PRESET_CHILD} (note)"));
    exec_confirmed(&rig.session, &format!("INSERT INTO {PRESET_PARENT} (id, name) VALUES (1, 'p')"));
    exec_confirmed(&rig.session, &format!("INSERT INTO {PRESET_CHILD} (id, parent_id, note) VALUES (1, 1, 'a'), (2, 1, 'b')"));
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));

    rig.open_table_in(&database, schema, PRESET_CHILD);
    assert_eq!(rig.rows(), 2);
    let (app, tab) = (rig.app.clone(), rig.tab);
    properties_open(rig.visual);
    wait_until(rig.visual, "the properties fetch", |visual| {
        app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().columns_panel.props.status != LoadStatus::Loading)
    });
    settle(rig.visual);
    assert_eq!(properties_snapshot(&app, rig.visual).1, LoadStatus::Loaded);

    properties_click_tab(rig.visual, PropertiesTab::Keys);
    let (_, keys, ..) = properties_table(&app, rig.visual, PropertiesTab::Keys);
    assert!(keys.iter().any(|key| key[1] == "PK" && key[2].contains("id")), "{keys:?}");
    properties_click_tab(rig.visual, PropertiesTab::ForeignKeys);
    let (_, fks, ..) = properties_table(&app, rig.visual, PropertiesTab::ForeignKeys);
    assert!(fks.iter().any(|row| row.iter().any(|cell| cell.contains(PRESET_PARENT))), "{fks:?}");
    properties_click_tab(rig.visual, PropertiesTab::Indexes);
    let (_, indexes, ..) = properties_table(&app, rig.visual, PropertiesTab::Indexes);
    assert!(indexes.iter().any(|row| row[0] == "tablex_preset_note_idx"), "{indexes:?}");
    properties_click_tab(rig.visual, PropertiesTab::Ddl);
    app.read_with(rig.visual, |this, cx| {
        let editor = this.workspace.runtime(tab).unwrap().columns_panel.props.ddl.as_ref().expect("DDL editor");
        let text = editor.state.read(cx).value();
        assert!(text.contains("CREATE TABLE") && text.contains(PRESET_CHILD), "{text}");
    });
    assert!(rig.log().is_empty(), "{:?}", rig.log());
}

// ---- TiDB (MySQL driver) ------------------------------------------------------------------------

const TIDB: (ConnectionKind, (&str, &str)) = (ConnectionKind::Mysql, MYSQL_DRIVER);

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIDB_URI (a TiDB server)"]
fn live_tidb_navigator_and_create_database(cx: &mut TestAppContext) {
    use_preset("tidb");
    live_navigator_smoke(cx, TIDB.0, TIDB.1, "TABLEX_TEST_TIDB_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIDB_URI (a TiDB server)"]
fn live_tidb_query_edit_and_properties(cx: &mut TestAppContext) {
    use_preset("tidb");
    live_edit_smoke(cx, TIDB.0, TIDB.1, "TABLEX_TEST_TIDB_URI", None);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIDB_URI (a TiDB server)"]
fn live_tidb_table_views_and_ddl(cx: &mut TestAppContext) {
    live_preset_views(cx, "tidb", TIDB, "TABLEX_TEST_TIDB_URI", None);
}

// ---- YugabyteDB (PostgreSQL driver) -------------------------------------------------------------

const YUGABYTE: (ConnectionKind, (&str, &str)) = (ConnectionKind::Postgres, PG_DRIVER);

#[gpui::test]
#[ignore = "needs TABLEX_TEST_YUGABYTE_URI (a YugabyteDB server)"]
fn live_yugabytedb_navigator_and_create_database(cx: &mut TestAppContext) {
    use_preset("yugabytedb");
    live_navigator_smoke(cx, YUGABYTE.0, YUGABYTE.1, "TABLEX_TEST_YUGABYTE_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_YUGABYTE_URI (a YugabyteDB server)"]
fn live_yugabytedb_query_edit_and_properties(cx: &mut TestAppContext) {
    use_preset("yugabytedb");
    live_edit_smoke(cx, YUGABYTE.0, YUGABYTE.1, "TABLEX_TEST_YUGABYTE_URI", Some("public"));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_YUGABYTE_URI (a YugabyteDB server)"]
fn live_yugabytedb_table_views_and_ddl(cx: &mut TestAppContext) {
    live_preset_views(cx, "yugabytedb", YUGABYTE, "TABLEX_TEST_YUGABYTE_URI", Some("public"));
}

// ---- CockroachDB (PostgreSQL driver) ------------------------------------------------------------

const COCKROACH: (ConnectionKind, (&str, &str)) = (ConnectionKind::Postgres, PG_DRIVER);

#[gpui::test]
#[ignore = "needs TABLEX_TEST_COCKROACH_URI (a CockroachDB server)"]
fn live_cockroachdb_navigator_and_create_database(cx: &mut TestAppContext) {
    use_preset("cockroachdb");
    live_navigator_smoke(cx, COCKROACH.0, COCKROACH.1, "TABLEX_TEST_COCKROACH_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_COCKROACH_URI (a CockroachDB server)"]
fn live_cockroachdb_query_edit_and_properties(cx: &mut TestAppContext) {
    use_preset("cockroachdb");
    live_edit_smoke(cx, COCKROACH.0, COCKROACH.1, "TABLEX_TEST_COCKROACH_URI", Some("public"));
}

/// CockroachDB has no `pg_blocking_pids` or `pg_terminate_backend`: its Process List is not offered
/// (the quirk), and the connection menu has no entry for it.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_COCKROACH_URI (a CockroachDB server)"]
fn live_cockroachdb_has_no_process_list(cx: &mut TestAppContext) {
    use_preset("cockroachdb");
    let Ok(uri) = std::env::var("TABLEX_TEST_COCKROACH_URI") else {
        eprintln!("skipped: set TABLEX_TEST_COCKROACH_URI to a dedicated CockroachDB URI");
        return;
    };
    let rig = nav_rig(cx, COCKROACH.0, COCKROACH.1, &uri);
    let key = rig.key.clone();
    rig.app.read_with(rig.visual, |this, _| {
        assert!(!this.process_list_supported(&key), "the preset turns the Process List off");
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_COCKROACH_URI (a CockroachDB server)"]
fn live_cockroachdb_table_views_and_ddl(cx: &mut TestAppContext) {
    live_preset_views(cx, "cockroachdb", COCKROACH, "TABLEX_TEST_COCKROACH_URI", Some("public"));
}

// ---- The same three checks for the other SQL presets -----------------------------------------------

/// Navigator + Create Database, query + edit + Properties, and the Keys / Foreign Keys / Indexes / DDL views of a
/// preset on a PostgreSQL or MySQL driver; `$schema` is the schema its tables live in (`None` on MySQL).
/// A server that cannot pass them as they are (no foreign keys, bound `LIMIT`, a catalog without roles) is not a preset.
macro_rules! sql_preset_tests {
    ($id:literal, $env:literal, $reason:literal, $target:expr, $schema:expr, $nav:ident, $edit:ident, $views:ident) => {
        #[gpui::test]
        #[ignore = $reason]
        fn $nav(cx: &mut TestAppContext) {
            use_preset($id);
            live_navigator_smoke(cx, $target.0, $target.1, $env);
        }

        #[gpui::test]
        #[ignore = $reason]
        fn $edit(cx: &mut TestAppContext) {
            use_preset($id);
            live_edit_smoke(cx, $target.0, $target.1, $env, $schema);
        }

        #[gpui::test]
        #[ignore = $reason]
        fn $views(cx: &mut TestAppContext) {
            live_preset_views(cx, $id, $target, $env, $schema);
        }
    };
}

const PG_TARGET: (ConnectionKind, (&str, &str)) = (ConnectionKind::Postgres, PG_DRIVER);
const MYSQL_TARGET: (ConnectionKind, (&str, &str)) = (ConnectionKind::Mysql, MYSQL_DRIVER);

sql_preset_tests!("timescaledb", "TABLEX_TEST_TIMESCALE_URI", "needs TABLEX_TEST_TIMESCALE_URI (a TimescaleDB server)", PG_TARGET, Some("public"), live_timescaledb_navigator_and_create_database, live_timescaledb_query_edit_and_properties, live_timescaledb_table_views_and_ddl);
sql_preset_tests!("dolt", "TABLEX_TEST_DOLT_URI", "needs TABLEX_TEST_DOLT_URI (a Dolt server)", MYSQL_TARGET, None, live_dolt_navigator_and_create_database, live_dolt_query_edit_and_properties, live_dolt_table_views_and_ddl);

/// Dolt lists its sessions but ignores `KILL` and `KILL QUERY` for a statement that is running: its Process List is not
/// offered (the quirk), and the connection menu has no entry for it.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DOLT_URI (a Dolt server)"]
fn live_dolt_has_no_process_list(cx: &mut TestAppContext) {
    use_preset("dolt");
    let Ok(uri) = std::env::var("TABLEX_TEST_DOLT_URI") else {
        eprintln!("skipped: set TABLEX_TEST_DOLT_URI to a dedicated Dolt URI");
        return;
    };
    let rig = nav_rig(cx, MYSQL_TARGET.0, MYSQL_TARGET.1, &uri);
    let key = rig.key.clone();
    rig.app.read_with(rig.visual, |this, _| {
        assert!(!this.process_list_supported(&key), "the preset turns the Process List off");
    });
}

// ---- Valkey and the other Redis presets (Redis driver) ----------------------------------------------------------------------

/// The Redis live tests read `TABLEX_TEST_REDIS_URI`; the preset's own variable is copied there.
fn redis_preset_env(id: &str, env: &str) -> bool {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated test server URI");
        return false;
    };
    std::env::set_var("TABLEX_TEST_REDIS_URI", uri);
    use_preset(id);
    true
}

/// The two Redis live tests for a preset: connect, list databases and load keys; open every value type.
macro_rules! redis_preset_tests {
    ($id:literal, $env:literal, $reason:literal, $connects:ident, $types:ident) => {
        #[gpui::test]
        #[ignore = $reason]
        fn $connects(cx: &mut TestAppContext) {
            if redis_preset_env($id, $env) {
                redis_connects_lists_databases_and_loads_keys(cx);
            }
        }

        #[gpui::test]
        #[ignore = $reason]
        fn $types(cx: &mut TestAppContext) {
            if redis_preset_env($id, $env) {
                redis_opens_every_value_type(cx);
            }
        }
    };
}

redis_preset_tests!("valkey", "TABLEX_TEST_VALKEY_URI", "needs TABLEX_TEST_VALKEY_URI (a Valkey server)", live_valkey_connects_lists_databases_and_loads_keys, live_valkey_opens_every_value_type);
redis_preset_tests!("dragonfly", "TABLEX_TEST_DRAGONFLY_URI", "needs TABLEX_TEST_DRAGONFLY_URI (a Dragonfly server)", live_dragonfly_connects_lists_databases_and_loads_keys, live_dragonfly_opens_every_value_type);
redis_preset_tests!("keydb", "TABLEX_TEST_KEYDB_URI", "needs TABLEX_TEST_KEYDB_URI (a KeyDB server)", live_keydb_connects_lists_databases_and_loads_keys, live_keydb_opens_every_value_type);

// ---- FerretDB (MongoDB driver) ------------------------------------------------------------------

/// The MongoDB live tests read `TABLEX_TEST_MONGO_URI` and the built driver in
/// `TABLEX_TEST_MONGO_DYLIB`.
fn ferretdb_env() -> bool {
    let Ok(uri) = std::env::var("TABLEX_TEST_FERRET_URI") else {
        eprintln!("skipped: set TABLEX_TEST_FERRET_URI to a dedicated FerretDB server URI");
        return false;
    };
    std::env::set_var("TABLEX_TEST_MONGO_URI", uri);
    std::env::set_var("TABLEX_TEST_MONGO_DYLIB", built_driver("dbengine-mongo", "abi-v2"));
    // FerretDB lists only databases that hold a collection: the one the setup seeded.
    std::env::set_var("TABLEX_TEST_MONGO_FIRST_DATABASE", "tablex_seed");
    use_preset("ferretdb");
    true
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FERRET_URI (a FerretDB server)"]
fn live_ferretdb_indexes_folder(cx: &mut TestAppContext) {
    if ferretdb_env() {
        // FerretDB rejects `expireAfterSeconds`: the preset's New Index form has no TTL field.
        mongodb_indexes_folder_with(cx, false);
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FERRET_URI (a FerretDB server)"]
fn live_ferretdb_document_edit_keeps_bson_types(cx: &mut TestAppContext) {
    if ferretdb_env() {
        mongo_document_edit_commits_set_and_unset(cx);
    }
}

// ---- Servers whose tables are not made with `id integer primary key` ----------------------------------------------------

/// A live server of a preset that has its own way to create a table (a distribution clause, a designated timestamp) or no key.
struct LiveServer {
    id: &'static str,
    target: (ConnectionKind, (&'static str, &'static str)),
    env: &'static str,
    /// The schema of the tables (`None`: the database again, as on MySQL).
    schema: Option<&'static str>,
    /// Creates `PRESET_LIVE_TABLE (id, name)`; the rows are inserted by `insert`.
    create: &'static str,
    insert: &'static str,
    /// The table has a key the grid edits by (a table without one says so).
    editable: bool,
}

const PRESET_LIVE_TABLE: &str = "tablex_preset_live";

/// Connect, walk the sidebar to the table and each of its folders, run a query, open the table, edit a cell when the server has a
/// key to edit by, and read Properties and the DDL. The Process List is offered exactly when the preset has no quirk against it.
/// No error may reach the log.
fn live_server_smoke(cx: &mut TestAppContext, server: LiveServer) {
    let Ok(uri) = std::env::var(server.env) else {
        eprintln!("skipped: set {} to a dedicated test server URI", server.env);
        return;
    };
    use_preset(server.id);
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let schema = server.schema.map_or_else(|| database.clone(), str::to_string);
    let mut rig = nav_rig(cx, server.target.0, server.target.1, &uri);
    let key = rig.key.clone();
    let _table = DropScratchTable(rig.session.clone(), PRESET_LIVE_TABLE);
    exec_confirmed(&rig.session, &format!("DROP TABLE IF EXISTS {PRESET_LIVE_TABLE}"));
    exec_confirmed(&rig.session, server.create);
    exec_confirmed(&rig.session, server.insert);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));

    // The sidebar: connection -> database -> schema -> Tables -> the table -> each of its folders. A node that fails to load says why.
    fn load_node(rig: &mut SqlRig<'_>, id: &NavigatorNodeId, part: &str) {
        rig.click_node(id, part);
        let (app, node) = (rig.app.clone(), id.clone());
        wait_until(rig.visual, "a node to load", |visual| {
            app.read_with(visual, |this, _| this.navigator.load_state(&node).is_some_and(|state| *state != crate::navigator::NodeLoadState::Loading))
        });
        let state = rig.app.read_with(rig.visual, |this, _| this.navigator.load_state(id).cloned());
        assert_eq!(state, Some(crate::navigator::NodeLoadState::Loaded), "{id:?} {:?}", rig.log_text());
        settle(rig.visual);
    }
    load_node(&mut rig, &connection_node(&key), "sidebar-row");
    let databases = rig.tree_children(&connection_node(&key));
    assert!(databases.contains(&database), "{database} in {databases:?} {:?}", rig.log_text());
    load_node(&mut rig, &database_node(&key, &database), "nav-disclosure");
    let schemas = rig.tree_children(&database_node(&key, &database));
    assert!(schemas.contains(&schema), "{schema} in {schemas:?} {:?}", rig.log_text());
    load_node(&mut rig, &schema_node(&key, &database, &schema), "nav-disclosure");
    let tables = group_node(&key, &database, &schema, ObjectGroup::Tables);
    load_node(&mut rig, &tables, "nav-disclosure");
    assert!(rig.tree_children(&tables).contains(&PRESET_LIVE_TABLE.to_string()), "{:?} {:?}", rig.tree_children(&tables), rig.log_text());
    let object = object_node(&key, &database, &schema, PRESET_LIVE_TABLE);
    rig.expand(&object);
    for folder in crate::navigator::TableFolder::for_kind(Some(server.target.0), false) {
        load_node(&mut rig, &object.table_folder(*folder).expect("a table"), "nav-disclosure");
    }
    let columns = object.table_folder(crate::navigator::TableFolder::Columns).expect("a table");
    assert_eq!(rig.tree_children(&columns)[..2], ["id", "name"]);
    assert!(rig.log().is_empty(), "the sidebar: {:?}", rig.log_text());

    // A query.
    run_confirmed(&mut rig, &format!("SELECT count(*) FROM {PRESET_LIVE_TABLE}"));
    assert_eq!(rig.rows(), 1, "{:?} {:?}", rig.status(), rig.log_text());
    // A read of several pages: the second one is a re-run at an offset.
    rig.set_page_size(2);
    rig.run(&format!("SELECT id FROM {PRESET_LIVE_TABLE} ORDER BY id"));
    rig.wait_status("page 1", |status| matches!(status, crate::query::QueryStatus::Ready { rows: 2 }));
    assert_eq!(rig.paging(), (0, true), "{:?}", rig.log_text());
    rig.app.update(rig.visual, |this, cx| this.next_query_page(cx));
    rig.wait_status("page 2", |status| matches!(status, crate::query::QueryStatus::Ready { rows: 1 }));
    assert_eq!(rig.paging(), (1, false), "{:?}", rig.log_text());
    rig.set_page_size(200);

    // Open the table; edit a cell where the server has a key.
    rig.open_table_in(&database, server.schema, PRESET_LIVE_TABLE);
    rig.rerun_table("", "id");
    assert_eq!(rig.rows(), 3);
    if server.editable {
        rig.wait_structure();
        rig.edit_cell(1, 1, "edited");
        assert_eq!(rig.staged(), (1, 0));
        rig.apply();
        rig.wait_apply_finished();
        rig.wait_not_running("the reload after Apply");
        assert_eq!(rig.grid_rows()[1], ["2", "edited"], "{:?}", rig.log_text());
    } else {
        // No key to edit by: the grid says so and stays read-only, with no error.
        rig.wait_structure();
        rig.double_click_cell(0, 1);
        assert_eq!(rig.editing(), None);
        assert_eq!(rig.detail_error().as_deref(), Some("A single primary key is required"));
    }

    // Properties: every sub-tab the driver reports loads, and the DDL view builds a CREATE TABLE.
    let (app, tab) = (rig.app.clone(), rig.tab);
    properties_open(rig.visual);
    wait_until(rig.visual, "the properties fetch", |visual| {
        app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().columns_panel.props.status != LoadStatus::Loading)
    });
    settle(rig.visual);
    let (_, status, _, tabs) = properties_snapshot(&app, rig.visual);
    assert_eq!(status, LoadStatus::Loaded, "{:?}", rig.log_text());
    for sub in tabs {
        properties_click_tab(rig.visual, sub);
    }
    properties_click_tab(rig.visual, PropertiesTab::Ddl);
    app.read_with(rig.visual, |this, cx| {
        let editor = this.workspace.runtime(tab).unwrap().columns_panel.props.ddl.as_ref().expect("DDL editor");
        let text = editor.state.read(cx).value();
        assert!(text.to_uppercase().contains("CREATE TABLE") && text.contains(PRESET_LIVE_TABLE), "{text}");
    });
    assert!(rig.log().is_empty(), "{:?}", rig.log_text());

    // The Process List is there unless the preset says the server has none.
    let quirk = preset::by_id(server.id).is_some_and(|preset| preset.has(preset::Quirk::NoProcessList));
    rig.app.read_with(rig.visual, |this, _| assert_eq!(this.process_list_supported(&key), !quirk));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MATERIALIZE_URI (a Materialize server)"]
fn live_materialize_sidebar_query_properties_and_ddl(cx: &mut TestAppContext) {
    live_server_smoke(cx, LiveServer {
        id: "materialize",
        target: PG_TARGET,
        env: "TABLEX_TEST_MATERIALIZE_URI",
        schema: Some("public"),
        create: "CREATE TABLE tablex_preset_live (id integer, name text)",
        insert: "INSERT INTO tablex_preset_live VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        editable: false,
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_QUESTDB_URI (a QuestDB server)"]
fn live_questdb_sidebar_query_properties_and_ddl(cx: &mut TestAppContext) {
    live_server_smoke(cx, LiveServer {
        id: "questdb",
        target: PG_TARGET,
        env: "TABLEX_TEST_QUESTDB_URI",
        schema: Some("public"),
        create: "CREATE TABLE tablex_preset_live (id int, name varchar, ts timestamp) timestamp(ts) PARTITION BY DAY",
        insert: "INSERT INTO tablex_preset_live VALUES (1, 'a', '2024-01-01T00:00:00.000000Z'), (2, 'b', '2024-01-02T00:00:00.000000Z'), (3, 'c', '2024-01-03T00:00:00.000000Z')",
        editable: false,
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_STARROCKS_URI (a StarRocks server)"]
fn live_starrocks_sidebar_query_edit_properties_and_ddl(cx: &mut TestAppContext) {
    live_server_smoke(cx, LiveServer {
        id: "starrocks",
        target: MYSQL_TARGET,
        env: "TABLEX_TEST_STARROCKS_URI",
        schema: None,
        create: "CREATE TABLE tablex_preset_live (id int, name varchar(30)) PRIMARY KEY (id) DISTRIBUTED BY HASH (id) PROPERTIES (\"replication_num\" = \"1\")",
        insert: "INSERT INTO tablex_preset_live VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        editable: true,
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_DORIS_URI (an Apache Doris server)"]
fn live_doris_sidebar_query_edit_properties_and_ddl(cx: &mut TestAppContext) {
    live_server_smoke(cx, LiveServer {
        id: "doris",
        target: MYSQL_TARGET,
        env: "TABLEX_TEST_DORIS_URI",
        schema: None,
        create: "CREATE TABLE tablex_preset_live (id int, name varchar(30)) UNIQUE KEY (id) DISTRIBUTED BY HASH (id) BUCKETS 1 PROPERTIES (\"replication_num\" = \"1\")",
        insert: "INSERT INTO tablex_preset_live VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        editable: true,
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_OCEANBASE_URI (an OceanBase server in MySQL mode)"]
fn live_oceanbase_sidebar_query_edit_properties_and_ddl(cx: &mut TestAppContext) {
    live_server_smoke(cx, LiveServer {
        id: "oceanbase",
        target: MYSQL_TARGET,
        env: "TABLEX_TEST_OCEANBASE_URI",
        schema: None,
        create: "CREATE TABLE tablex_preset_live (id int PRIMARY KEY, name varchar(30))",
        insert: "INSERT INTO tablex_preset_live VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        editable: true,
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_DATABEND_URI (a Databend server)"]
fn live_databend_sidebar_query_properties_and_ddl(cx: &mut TestAppContext) {
    // Databend has no primary keys: the grid says so and stays read-only.
    live_server_smoke(cx, LiveServer {
        id: "databend",
        target: MYSQL_TARGET,
        env: "TABLEX_TEST_DATABEND_URI",
        schema: None,
        create: "CREATE TABLE tablex_preset_live (id int, name varchar(30))",
        insert: "INSERT INTO tablex_preset_live VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        editable: false,
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PGLITE_URI (a PGlite socket server)"]
fn live_pglite_sidebar_query_edit_properties_and_ddl(cx: &mut TestAppContext) {
    live_server_smoke(cx, LiveServer {
        id: "pglite",
        target: PG_TARGET,
        env: "TABLEX_TEST_PGLITE_URI",
        schema: Some("public"),
        create: "CREATE TABLE tablex_preset_live (id integer PRIMARY KEY, name text)",
        insert: "INSERT INTO tablex_preset_live VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        editable: true,
    });
}

// openGauss: the database `tablex` must exist (`CREATE DATABASE tablex DBCOMPATIBILITY 'PG'`); its tables are in `public`. Only the database
// `postgres` has the schema `gaussdb` that the user gets, and the tests that need `tablex` cannot run there.
sql_preset_tests!("opengauss", "TABLEX_TEST_OPENGAUSS_URI", "needs TABLEX_TEST_OPENGAUSS_URI (an openGauss server)", PG_TARGET, Some("public"), live_opengauss_navigator_and_create_database, live_opengauss_query_edit_and_properties, live_opengauss_table_views_and_ddl);

#[gpui::test]
#[ignore = "needs TABLEX_TEST_OPENGAUSS_URI (an openGauss server)"]
fn live_opengauss_sidebar_query_edit_properties_and_ddl(cx: &mut TestAppContext) {
    live_server_smoke(cx, LiveServer {
        id: "opengauss",
        target: PG_TARGET,
        env: "TABLEX_TEST_OPENGAUSS_URI",
        schema: Some("public"),
        create: "CREATE TABLE tablex_preset_live (id integer PRIMARY KEY, name text)",
        insert: "INSERT INTO tablex_preset_live VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        editable: true,
    });
}

// ---- What a preset turns off, and the reason it gives (no server needed) ------------------------------------------------

/// OceanBase and Databend print a plan the execution plan view cannot read: Explain is refused as the tab's inline error, naming the
/// database, and nothing reaches the driver. Plain MySQL still hands the driver the statement.
#[gpui::test]
fn explain_is_refused_with_the_reason_where_the_plan_is_not_in_the_kinds_format(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    for (id, label) in [("oceanbase", "OceanBase"), ("databend", "Databend")] {
        let tab = rig.tab(ConnectionKind::Mysql, "SELECT id FROM items");
        rig.app.update(rig.visual, |this, _| this.saved_connections.last_mut().unwrap().preset = preset::by_id(id));
        rig.click("explain-query");
        settle(rig.visual);
        match rig.status(tab) {
            crate::query::QueryStatus::Failed(message) => assert!(message.contains(label) && message.contains("Explain is off"), "{id}: {message}"),
            other => panic!("{id}: {other:?}"),
        }
        assert!(!rig.app.read_with(rig.visual, |this, _| this.query_tasks.pending_runs.contains_key(&tab)), "{id}: nothing reached a driver");
    }
    let tab = rig.tab(ConnectionKind::Mysql, "SELECT id FROM items");
    rig.click("explain-query");
    rig.wait_failed(tab);
    assert!(rig.failed_sql(tab).is_some_and(|sql| sql.to_uppercase().starts_with("EXPLAIN")), "plain MySQL runs the EXPLAIN");
}
