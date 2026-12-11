// User dashboards on real servers (included in the module of `user_dashboard.rs`, whose helpers it uses). Every test is `#[ignore]`d and
// needs its own server:
//
//   TABLEX_TEST_PG_URI        postgresql://postgres:<password>@127.0.0.1:5432/postgres
//   TABLEX_TEST_MYSQL_URI     mysql://root:<password>@127.0.0.1:3306/<database>
//   TABLEX_TEST_MARIADB_URI   mysql://root:<password>@127.0.0.1:3306/<database>
//   TABLEX_TEST_MONGO_URI     mongodb://127.0.0.1:27017
//   TABLEX_TEST_REDIS_URI     redis://127.0.0.1:6379
//
// SQLite needs no server (a scratch file). Each test opens a dashboard on the real connection with the real runner (the driver, a
// session of its own, the read guard) and checks that widgets return rows, that a filter is bound as data, and that a write is refused.
//
//   cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 -E 'test(live_dashboard)'

fn live_uri(env: &str) -> Option<String> {
    let uri = std::env::var(env).ok();
    if uri.is_none() {
        eprintln!("skipped: set {env} to a dedicated test server URI");
    }
    uri
}

/// The table widget's rows as text.
fn live_cells(view: &gpui::Entity<UserDashboardView>, visual: &mut gpui::VisualTestContext, id: &str) -> Vec<Vec<String>> {
    let data = view.read_with(visual, |view, _| view.data_of(id)).unwrap_or_else(|| panic!("widget {id} has data: {:?}", view.read_with(visual, |view, _| view.status_text(id))));
    crate::user_dashboard::spec::table_cells(&data.batches, 100)
}

/// A dashboard with three widgets (rows, a filter bound as data, a write) and its filters, opened on `connection`.
#[allow(clippy::too_many_arguments)]
fn live_open(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    connection: &str,
    database: &str,
    (rows, bound, write): (&str, &str, &str),
    default_who: &str,
) -> (gpui::Entity<UserDashboardView>, [String; 3]) {
    let mut dashboard = Dashboard::new("Live dashboard");
    let mut who = Filter::new("who", FilterKind::Text);
    who.default = default_who.into();
    dashboard.filters.push(who);
    let mut n = Filter::new("n", FilterKind::Number);
    n.default = "2".into();
    dashboard.filters.push(n);
    for (index, (title, query)) in [("Rows", rows), ("Bound", bound), ("Write", write)].into_iter().enumerate() {
        let mut widget = widget(title, query, "table", (index as u32 % 2) * 6, (index as u32 / 2) * 4);
        widget.connection = connection.into();
        widget.database = database.into();
        dashboard.widgets.push(widget);
    }
    let (view, _, _) = open_dashboard(app, visual, &dashboard);
    let ids: Vec<String> = view.read_with(visual, |view, _| view.dashboard().widgets.iter().map(|widget| widget.id.clone()).collect());
    (view, [ids[0].clone(), ids[1].clone(), ids[2].clone()])
}

#[allow(clippy::too_many_arguments)] // what one live check is made of
fn live_check_sql(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), uri: &str, database: &str, rows: &str, bound: &str, write: &str) {
    let rig = SqlRig::new(cx, kind, driver, uri);
    let (app, visual, key) = (rig.app.clone(), rig.visual, rig.key.clone());
    let who = "x'y; DROP TABLE t; --";
    let (view, [rows_id, bound_id, write_id]) = live_open(&app, visual, &key, database, (rows, bound, write), who);
    let status = |view: &gpui::Entity<UserDashboardView>, visual: &mut gpui::VisualTestContext, id: &str| view.read_with(visual, |view, _| view.status_text(id));
    // Rows come back, typed, and are bounded by the widget's limit.
    let cells = live_cells(&view, visual, &rows_id);
    assert_eq!(cells.len(), 3, "{cells:?}");
    assert_eq!(cells[1][0], "2", "{cells:?}");
    // The filters are written as data: what comes back is what was typed, and nothing it said ran.
    let cells = live_cells(&view, visual, &bound_id);
    assert_eq!(cells[0][0], who, "{cells:?}");
    assert_eq!(cells[0][1], "2", "{cells:?}");
    // A write is refused before it is sent, with the widget saying so.
    let refused = status(&view, visual, &write_id);
    assert!(refused.starts_with("failed:") && !refused.contains("rows"), "the write was refused: {refused}");
    // A changed filter runs the widgets that use it again.
    view.update(visual, |view, cx| view.filter_changed("n", "3".into(), cx));
    wait_ready(visual, &view);
    assert_eq!(live_cells(&view, visual, &bound_id)[0][1], "3");
}

const LIVE_ROWS: &str = "SELECT 1 AS n, 10 AS v UNION ALL SELECT 2, 20 UNION ALL SELECT 3, 30";

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI"]
fn live_dashboard_postgresql_returns_rows_binds_filters_and_refuses_writes(cx: &mut TestAppContext) {
    let Some(uri) = live_uri("TABLEX_TEST_PG_URI") else { return };
    live_check_sql(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri, "", LIVE_ROWS, "SELECT :who::text AS who, :n::int AS n", "DROP TABLE tablex_dash_missing");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI"]
fn live_dashboard_mysql_returns_rows_binds_filters_and_refuses_writes(cx: &mut TestAppContext) {
    let Some(uri) = live_uri("TABLEX_TEST_MYSQL_URI") else { return };
    live_check_sql(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), &uri, "", LIVE_ROWS, "SELECT :who AS who, :n AS n", "DELETE FROM tablex_dash_missing");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI"]
fn live_dashboard_mariadb_returns_rows_binds_filters_and_refuses_writes(cx: &mut TestAppContext) {
    let Some(uri) = live_uri("TABLEX_TEST_MARIADB_URI") else { return };
    live_check_sql(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), &uri, "", LIVE_ROWS, "SELECT :who AS who, :n AS n", "DELETE FROM tablex_dash_missing");
}

#[gpui::test]
#[ignore = "runs the SQLite driver on a scratch file"]
fn live_dashboard_sqlite_returns_rows_binds_filters_and_refuses_writes(cx: &mut TestAppContext) {
    let db = SqliteDb::new("create table t(a int); insert into t values (1);");
    live_check_sql(cx, ConnectionKind::Sqlite, ("dbengine-sqlite", ""), &db.uri(), "", LIVE_ROWS, "SELECT :who AS who, :n AS n", "UPDATE t SET a = 2");
    assert_eq!(db.sql("select a from t;").trim(), "1", "the refused write changed nothing");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MONGO_URI"]
fn live_dashboard_mongodb_runs_a_find_and_an_aggregate_binds_filters_and_refuses_writes(cx: &mut TestAppContext) {
    let Some(uri) = live_uri("TABLEX_TEST_MONGO_URI") else { return };
    let rig = SqlRig::new(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let (app, visual, key) = (rig.app.clone(), rig.visual, rig.key.clone());
    // Seed `admin.<collection>` through a second session (the driver's admin command runs on `admin`).
    let collection = format!("tablex_dash_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
    let mut seed = rig.handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map(crate::app::accounts::DriverCatalog::of_session).expect("a second connection");
    let docs = serde_json::json!([{"n": 1, "tag": "a"}, {"n": 2, "tag": "x'y\"z"}, {"n": 3, "tag": "c"}]);
    seed.mongo_admin_command(serde_json::json!({"insert": collection, "documents": docs}), false, None).expect("seeded");
    let who = "x'y\"z";
    let find = format!("db.{collection}.find({{n: {{$gte: ${{n}}}}}}).sort({{n: 1}})");
    let bound = format!("db.{collection}.find({{tag: ${{who}}}})");
    let write = format!("db.{collection}.deleteMany({{}})");
    let (view, [rows_id, bound_id, write_id]) = live_open(&app, visual, &key, "admin", (&find, &bound, &write), who);
    let rows = live_cells(&view, visual, &rows_id);
    assert_eq!(rows.len(), 2, "n >= 2: {rows:?}");
    let found = live_cells(&view, visual, &bound_id);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].iter().any(|cell| cell == who), "{found:?}");
    let refused = view.read_with(visual, |view, _| view.status_text(&write_id));
    assert!(refused.starts_with("failed:"), "{refused}");
    // The documents are all still there, and an aggregate runs too.
    let count = seed.mongo_admin_command(serde_json::json!({"count": collection}), true, None).expect("counted");
    assert_eq!(count["n"]["$numberInt"].as_str(), Some("3"), "{count}");
    let pipeline = format!("db.{collection}.aggregate([{{$group: {{_id: null, total: {{$sum: \"$n\"}}}}}}])");
    view.update(visual, |view, cx| {
        let mut widget = view.dashboard().widgets[0].clone();
        widget.query = pipeline.clone();
        view.apply_widget(widget, cx);
    });
    wait_ready(visual, &view);
    let total = live_cells(&view, visual, &rows_id);
    assert!(total[0].iter().any(|cell| cell == "6"), "{total:?}");
    let _ = seed.mongo_admin_command(serde_json::json!({"drop": collection}), false, None);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REDIS_URI"]
fn live_dashboard_redis_shows_a_reply_as_a_number_or_a_table_binds_filters_and_refuses_writes(cx: &mut TestAppContext) {
    let Some(uri) = live_uri("TABLEX_TEST_REDIS_URI") else { return };
    let rig = SqlRig::new(cx, ConnectionKind::Redis, ("dbengine-redis", "abi-v2"), &uri);
    let (app, visual, key) = (rig.app.clone(), rig.visual, rig.key.clone());
    let name = format!("tablex_dash_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
    let mut seed = crate::app::redis_session::DriverRedisSession(rig.handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map(crate::app::accounts::DriverCatalog::of_session).expect("a second connection"));
    seed.query("redis.command", crate::redis::command_payload(&format!("SET {name} hello"), true), 0).expect("seeded");
    let (view, [rows_id, bound_id, write_id]) = live_open(&app, visual, &key, "", (&format!("SCAN 0 MATCH {name}* COUNT 1000"), "GET ${who}", "SET tablex_dash_refused 1"), &name);
    let rows = live_cells(&view, visual, &rows_id);
    assert!(rows.iter().flatten().any(|cell| cell.contains(&name)), "{rows:?}");
    let got = live_cells(&view, visual, &bound_id);
    assert!(got.iter().flatten().any(|cell| cell == "hello"), "{got:?}");
    let refused = view.read_with(visual, |view, _| view.status_text(&write_id));
    assert!(refused.starts_with("failed:"), "{refused}");
    let missing = seed.query("redis.command", crate::redis::command_payload("EXISTS tablex_dash_refused", false), 0).expect("asked");
    assert_eq!(arrow_array::cast::AsArray::as_primitive::<arrow_array::types::Int64Type>(missing.column(0)).value(0), 0, "the refused write never reached the server");
    // A number: DBSIZE as a number widget.
    view.update(visual, |view, cx| {
        let mut widget = view.dashboard().widgets[0].clone();
        widget.query = "DBSIZE".into();
        widget.view = "number".into();
        view.apply_widget(widget, cx);
    });
    wait_ready(visual, &view);
    let shown = view.read_with(visual, |view, _| view.status_text(&rows_id));
    assert!(shown.starts_with("number:"), "{shown}");
    let _ = seed.query("redis.command", crate::redis::command_payload(&format!("DEL {name}"), true), 0);
}
