// Server Dashboard: the real tab, opened from the real connection menu and the command palette, against a scripted server (a fake
// session that answers each statement from numbers the tests move, with a clock of the tests' own), and, at the end, `#[ignore]`d live
// tests against PostgreSQL, MySQL and Redis containers (load is generated on a second connection and the rates must move).

use std::time::Duration;

use crate::app::command_palette::StaticAction;
use crate::app::dashboard::{DashSession, DashboardView, Injected, Snapshot, TopQuery, TOOLTIP};
use crate::sql_account::catalog::{ReadError, TextRows};

#[derive(Default)]
struct DbServer {
    /// Seconds on the dashboard's clock: the tests move it with the counters.
    now: f64,
    pg: Vec<f64>,
    /// MySQL / MariaDB: `SHOW GLOBAL STATUS`; ClickHouse: its metrics and events.
    status: Vec<(String, String)>,
    info: String,
    /// MongoDB: what `serverStatus` answers.
    mongo: serde_json::Value,
    /// SQL Server: what its counters statement answers (object, counter, value).
    mssql: TextRows,
    /// Firebird: the one row of its counters statement, and the record waits (`None`: the server has no such column).
    firebird: Vec<f64>,
    firebird_waits: Option<f64>,
    /// `pg_stat_statements` is created, and what it holds.
    extension: bool,
    top: TextRows,
    /// The Replication section: what a statement that has the word answers (first match; it is looked at before the counters'), what a
    /// `SHOW` answers with its column names, and what a MongoDB command (by its name) answers. A reply of `Err` is the server's refusal.
    repl: Vec<(&'static str, Result<TextRows, ReadError>)>,
    repl_named: Vec<(&'static str, (Vec<String>, TextRows))>,
    repl_mongo: Vec<(&'static str, serde_json::Value)>,
    /// Every statement fails with this message.
    fail: Option<String>,
    /// A statement waits (a server that does not answer) until the test lets it go.
    hold: bool,
    statements: Vec<String>,
    opened: usize,
    closed: usize,
}

type DbState = std::sync::Arc<std::sync::Mutex<DbServer>>;

struct DbSession(DbState);

impl DbSession {
    fn answer(&self, sql: &str) -> Result<TextRows, ReadError> {
        loop {
            {
                let mut state = self.0.lock().unwrap();
                if !state.hold {
                    state.statements.push(sql.to_owned());
                    if let Some(message) = &state.fail {
                        return Err(ReadError::from_server(message.clone()));
                    }
                    let row = |cells: Vec<String>| -> Vec<Option<String>> { cells.into_iter().map(Some).collect() };
                    if let Some((_, answer)) = state.repl.iter().find(|(needle, _)| sql.contains(needle)) {
                        return answer.clone();
                    }
                    return Ok(if sql.contains("SELECT a.active") {
                        vec![row(state.pg.iter().map(|value| value.to_string()).collect())]
                    } else if sql.starts_with("SELECT a.att_active") {
                        vec![row(state.firebird.iter().map(|value| value.to_string()).collect())]
                    } else if sql.contains("RDB$RELATION_FIELDS") {
                        vec![row(vec![if state.firebird_waits.is_some() { "1" } else { "0" }.into()])]
                    } else if sql.contains("SUM(MON$RECORD_WAITS)") {
                        vec![row(vec![state.firebird_waits.unwrap_or(0.0).to_string()])]
                    } else if sql.contains("sys.dm_os_performance_counters") {
                        state.mssql.clone()
                    } else if sql.contains("server_version_num") {
                        vec![row(vec!["150004".into(), if state.extension { "1" } else { "0" }.into()])]
                    } else if sql.contains("FROM pg_stat_statements") {
                        state.top.clone()
                    } else {
                        state.status.iter().map(|(name, value)| row(vec![name.clone(), value.clone()])).collect()
                    });
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl DashSession for DbSession {
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
        self.answer(sql)
    }

    fn redis_info(&mut self) -> Result<String, ReadError> {
        let mut state = self.0.lock().unwrap();
        state.statements.push("INFO".into());
        match &state.fail {
            Some(message) => Err(ReadError::from_server(message.clone())),
            None => Ok(state.info.clone()),
        }
    }

    fn named_rows(&mut self, sql: &str) -> Result<(Vec<String>, TextRows), ReadError> {
        // Only what it answers is a statement the tests count: a server that is not scripted for the section has none of it.
        let mut state = self.0.lock().unwrap();
        let Some((_, answer)) = state.repl_named.iter().find(|(needle, _)| sql.contains(needle)).cloned() else { return Err(ReadError::Failed(format!("no answer for {sql}"))) };
        state.statements.push(sql.to_owned());
        Ok(answer)
    }

    fn mongo_command(&mut self, database: &str, command: serde_json::Value) -> Result<serde_json::Value, ReadError> {
        let mut state = self.0.lock().unwrap();
        let name = command.as_object().and_then(|object| object.keys().next().cloned()).unwrap_or_default();
        let Some((_, reply)) = state.repl_mongo.iter().find(|(wanted, _)| *wanted == name).cloned() else { return Err(ReadError::Failed(format!("no answer for {name}"))) };
        state.statements.push(format!("{database}.{name}"));
        Ok(reply)
    }

    fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
        let mut state = self.0.lock().unwrap();
        state.statements.push("serverStatus".into());
        match &state.fail {
            Some(message) => Err(ReadError::from_server(message.clone())),
            None => Ok(state.mongo.clone()),
        }
    }
}

impl Drop for DbSession {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
}

fn pg_server() -> DbState {
    std::sync::Arc::new(std::sync::Mutex::new(DbServer {
        // active, idle, idle in transaction, longest query, commits, rollbacks, returned, fetched, inserted, updated, deleted, hits, reads, size, waiting
        pg: vec![2.0, 5.0, 1.0, 12.5, 1000.0, 10.0, 50_000.0, 4_000.0, 500.0, 200.0, 50.0, 90_000.0, 1_000.0, 5.0e9, 3.0],
        ..DbServer::default()
    }))
}

fn mysql_status(questions: u64, requests: u64, reads: u64, slow: u64) -> Vec<(String, String)> {
    [
        ("Threads_connected", 7),
        ("Threads_running", 2),
        ("Questions", questions),
        ("Innodb_buffer_pool_read_requests", requests),
        ("Innodb_buffer_pool_reads", reads),
        ("Innodb_rows_read", questions * 3),
        ("Innodb_rows_inserted", questions / 10),
        ("Innodb_rows_updated", 0),
        ("Innodb_rows_deleted", 0),
        ("Slow_queries", slow),
        ("Innodb_row_lock_waits", 0),
        ("Bytes_received", questions * 100),
        ("Bytes_sent", questions * 1000),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_string()))
    .collect()
}

fn redis_info(commands: u64, hits: u64, misses: u64) -> String {
    format!("# Clients\r\nconnected_clients:4\r\n# Memory\r\nused_memory:2097152\r\n# Stats\r\ntotal_commands_processed:{commands}\r\nkeyspace_hits:{hits}\r\nkeyspace_misses:{misses}\r\n# Keyspace\r\ndb0:keys=10,expires=0,avg_ttl=0\r\n")
}

struct DbRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    server: DbState,
}

fn db_wire(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, server: &DbState) {
    let (make, clock) = (server.clone(), server.clone());
    app.update(visual, |this, _| {
        this.dashboard_injected = Some(std::sync::Arc::new(Injected {
            make: Box::new(move || {
                make.lock().unwrap().opened += 1;
                Box::new(DbSession(make.clone())) as Box<dyn DashSession>
            }),
            clock: std::sync::Arc::new(move || clock.lock().unwrap().now),
        }));
    });
}

fn pg_rig(cx: &mut TestAppContext) -> DbRig<'_> {
    let (app, visual, _, _) = oa_pg(cx);
    let server = pg_server();
    db_wire(&app, visual, &server);
    DbRig { app, visual, server }
}

/// A MySQL / MariaDB / ClickHouse fixture connection on top of the PostgreSQL fixture app.
fn other_rig(cx: &mut TestAppContext, kind: ConnectionKind, server: DbState) -> (DbRig<'_>, String) {
    let (app, visual, _, _) = oa_pg(cx);
    db_wire(&app, visual, &server);
    let id = uuid::Uuid::new_v4();
    app.update(visual, |this, cx| {
        this.saved_connections.push(SavedConnection {
            id,
            name: "Other fixture".into(),
            uri: "mysql://root@127.0.0.1:3306/shop".into(),
            kind,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: tested_preset(),
        });
        cx.notify();
    });
    settle(visual);
    (DbRig { app, visual, server }, id.to_string())
}

fn redis_rig(cx: &mut TestAppContext) -> DbRig<'_> {
    cx.dispatcher.allow_parking();
    let (app, visual) = redis_scenario_app(cx);
    let server = std::sync::Arc::new(std::sync::Mutex::new(DbServer { info: redis_info(1000, 900, 100), ..DbServer::default() }));
    db_wire(&app, visual, &server);
    DbRig { app, visual, server }
}

impl DbRig<'_> {
    fn view(&mut self) -> gpui::Entity<DashboardView> {
        self.app.read_with(self.visual, |this, _| this.dashboards.values().next().cloned().expect("a Server Dashboard tab is open"))
    }

    fn snapshot(&mut self) -> Snapshot {
        let view = self.view();
        view.read_with(self.visual, |view, _| view.snapshot())
    }

    /// Waits until `count` samples (good or failed) were taken and none is running.
    fn wait_samples(&mut self, count: usize) {
        let view = self.view();
        wait_until(self.visual, "the samples to be taken", |visual| {
            view.read_with(visual, |view, _| {
                let snapshot = view.snapshot();
                snapshot.samples >= count && !snapshot.loading
            })
        });
        settle(self.visual);
    }

    fn open(&mut self, connection: &str) {
        let connection = connection.to_owned();
        self.visual.update(|window, cx| self.app.update(cx, |this, cx| this.open_dashboard(&connection, window, cx)));
        settle(self.visual);
        self.wait_samples(1);
    }

    fn open_pg_from_the_menu(&mut self) {
        oa_menu_on(&self.app, self.visual, &NavigatorNodeId::Connection { connection: OA_PG.into() }, "connection-menu-dashboard");
        self.wait_samples(1);
    }

    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    /// Moves the server's clock by `seconds`, lets `change` move its counters, and runs the tab's clock for one interval:
    /// exactly one sample follows, and it sees `seconds` of server time since the last one.
    fn tick(&mut self, seconds: u64, change: impl FnOnce(&mut DbServer)) {
        let Snapshot { samples: before, interval, .. } = self.snapshot();
        {
            let mut server = self.server.lock().unwrap();
            server.now += seconds as f64;
            change(&mut server);
        }
        // The tab's step is its own interval, not `seconds`: a longer step passes a second deadline, which starts a second
        // sample at the same server time (no rate: its interval is 0) when the first one has answered by then, and is skipped
        // when it has not. Which of the two happens is a race with the first sample's thread, lost on a loaded machine.
        self.visual.cx.executor().advance_clock(Duration::from_secs(interval));
        self.wait_samples(before + 1);
        assert_eq!(self.snapshot().samples, before + 1, "one deadline, one sample");
    }

    /// The statements of the counters. The Replication section rides on every sample with statements of its own (PostgreSQL: three
    /// more), which its own tests count.
    fn statements(&self) -> usize {
        self.server.lock().unwrap().statements.iter().filter(|sql| !["pg_is_in_recovery", "pg_stat_replication", "pg_replication_slots", "pg_stat_wal_receiver"].iter().any(|word| sql.contains(word))).count()
    }
}

fn chart<'a>(snapshot: &'a Snapshot, id: &str) -> &'a crate::app::dashboard::ChartSnapshot {
    snapshot.charts.iter().find(|chart| chart.id == id).unwrap_or_else(|| panic!("a chart {id}"))
}

fn menu_has(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId, selector: &'static str) -> bool {
    settle(visual);
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    right_click_row(visual, index);
    settle(visual);
    let found = visual.debug_bounds(selector).is_some();
    visual.simulate_keystrokes("escape");
    settle(visual);
    found
}

// ---- offering it -----------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_connection_menu_opens_one_dashboard_tab_and_servers_without_one_are_refused(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    assert!(menu_has(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() }, "connection-menu-dashboard"));
    rig.open_pg_from_the_menu();
    let (kind, title, connection) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.title.clone(), tab.connection_id.clone())
    });
    assert_eq!((kind, title.as_str(), connection.as_str()), (TabKind::Dashboard, "Server Dashboard", OA_PG));
    for selector in ["dashboard-view", "dashboard-title", "dashboard-interval", "dashboard-pause"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // One card per chart of PostgreSQL, each with its value (or legend) and its plot.
    for id in ["sessions", "tps", "rows_read", "rows_written", "cache_hit", "blocks_read", "locks_waiting", "longest_query", "db_size"] {
        for part in ["card", "plot", "range"] {
            let selector = format!("dashboard-{part}-{id}");
            assert!(rig.visual.debug_bounds(Box::leak(selector.into_boxed_str())).is_some(), "{part} of {id}");
        }
    }
    // The statement is the PostgreSQL one: the three views, the app's own backend left out, tagged as the dashboard's.
    let sql = rig.server.lock().unwrap().statements[0].clone();
    for needle in ["pg_stat_activity", "pg_stat_database", "pg_locks", "pid <> pg_backend_pid()", "tablex dashboard"] {
        assert!(sql.contains(needle), "{needle} in {sql}");
    }
    // Asking again activates the same tab.
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: OA_PG.into() }, "connection-menu-dashboard");
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::Dashboard).count()), 1);
    // SQLite has no dashboard: no entry, and the way in says why.
    let connection = crate::ui_fixture::SQLITE_ID;
    assert!(!rig.app.read_with(rig.visual, |this, _| this.dashboard_supported(connection)), "{connection}");
    rig.app.update(rig.visual, |this, cx| {
        this.sidebar.notice = None;
        cx.notify();
    });
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_dashboard(connection, window, cx)));
    settle(rig.visual);
    let notice = rig.app.read_with(rig.visual, |this, _| this.sidebar.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("covers PostgreSQL, MySQL, MariaDB, SQL Server, Oracle, ClickHouse, Redis, MongoDB, Db2 and Firebird")), "{connection}: {notice:?}");
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::Dashboard).count()), 1);
}

#[gpui::test]
fn the_palette_command_opens_the_dashboard_of_the_connection_selected_in_the_navigator(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.app.update(rig.visual, |this, _| this.navigator.select(NavigatorNodeId::Connection { connection: OA_PG.into() }));
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::ServerDashboard.run(this, window, cx)));
    settle(rig.visual);
    rig.wait_samples(1);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().kind), TabKind::Dashboard);
}

// ---- the numbers -----------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_first_sample_gives_gauges_and_the_next_ones_give_rates_from_the_counters(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    let first = rig.snapshot();
    assert_eq!(first.error, None);
    assert_eq!((first.interval, first.paused, first.timer_running), (5, false, true));
    assert_eq!(chart(&first, "sessions").title, "Sessions by state");
    assert_eq!(chart(&first, "sessions").current, [Some(2.0), Some(5.0), Some(1.0)], "sessions by state");
    assert_eq!(chart(&first, "locks_waiting").current, [Some(3.0)]);
    assert_eq!(chart(&first, "longest_query").current, [Some(12.5)]);
    assert_eq!(chart(&first, "db_size").current, [Some(5.0e9)]);
    assert_eq!(chart(&first, "tps").current, [None], "a rate needs two readings");

    // Five seconds later: 500 more commits and 50 more rollbacks, 2500 rows returned, 100 inserted, 4000 hits against 1000 reads.
    rig.tick(5, |server| {
        server.pg[4] += 500.0;
        server.pg[5] += 50.0;
        server.pg[6] += 2_500.0;
        server.pg[8] += 100.0;
        server.pg[11] += 4_000.0;
        server.pg[12] += 1_000.0;
        server.pg[14] = 0.0;
    });
    let second = rig.snapshot();
    assert_eq!(chart(&second, "tps").current, [Some(110.0)], "(500 + 50) / 5 s");
    assert_eq!(chart(&second, "rows_read").current, [Some(500.0), Some(0.0)]);
    assert_eq!(chart(&second, "rows_written").current, [Some(20.0), Some(0.0), Some(0.0)]);
    assert_eq!(chart(&second, "cache_hit").current, [Some(80.0)], "4000 hits of 5000 reads in the interval");
    assert_eq!(chart(&second, "blocks_read").current, [Some(200.0)]);
    assert_eq!(chart(&second, "locks_waiting").current, [Some(0.0)]);
    // The extent over the window, for the card's range.
    assert_eq!(chart(&second, "locks_waiting").extent, [Some((0.0, 3.0))]);
    assert_eq!(chart(&second, "tps").values, [[None, Some(110.0)]]);

    // The server restarted: its counters start again. That point is a gap, and the next one counts from the new base.
    rig.tick(5, |server| {
        server.pg[4] = 10.0;
        server.pg[5] = 0.0;
    });
    assert_eq!(chart(&rig.snapshot(), "tps").values, [[None, Some(110.0), None]], "a reset counter is a gap, not a spike");
    rig.tick(5, |server| server.pg[4] += 100.0);
    assert_eq!(chart(&rig.snapshot(), "tps").current, [Some(20.0)]);
}

#[gpui::test]
fn mysql_reads_the_global_status_and_works_the_hit_ratio_and_deltas_out(cx: &mut TestAppContext) {
    let server = std::sync::Arc::new(std::sync::Mutex::new(DbServer { status: mysql_status(10_000, 100_000, 1_000, 5), ..DbServer::default() }));
    let (mut rig, id) = other_rig(cx, ConnectionKind::Mysql, server);
    rig.open(&id);
    {
        let sql = rig.server.lock().unwrap().statements[0].clone();
        assert!(sql.starts_with("SHOW GLOBAL STATUS WHERE"), "{sql}");
    }
    let ids: Vec<&str> = rig.snapshot().charts.iter().map(|chart| chart.id).collect();
    assert_eq!(ids, ["threads", "qps", "bp_hit", "rows_read", "rows_written", "slow_queries", "lock_waits", "traffic"]);
    assert_eq!(chart(&rig.snapshot(), "threads").current, [Some(7.0), Some(2.0)]);
    rig.tick(5, |server| server.status = mysql_status(11_000, 100_000 + 50_000, 1_000 + 500, 8));
    let snapshot = rig.snapshot();
    assert_eq!(chart(&snapshot, "qps").current, [Some(200.0)], "1000 questions in 5 s");
    assert_eq!(chart(&snapshot, "bp_hit").current, [Some(99.0)], "49500 of 50000 buffer pool reads were hits");
    assert_eq!(chart(&snapshot, "slow_queries").current, [Some(3.0)], "a delta, not a rate");
    assert_eq!(chart(&snapshot, "traffic").current, [Some(20_000.0), Some(200_000.0)]);
}

#[gpui::test]
fn clickhouse_reads_its_metrics_and_events(cx: &mut TestAppContext) {
    let status = |query: u64, selected: u64| -> Vec<(String, String)> {
        [("m.Query", 3), ("m.TCPConnection", 5), ("m.HTTPConnection", 1), ("m.MemoryTracking", 1 << 20), ("e.Query", query), ("e.SelectedRows", selected), ("e.InsertedRows", 0), ("e.FailedQuery", 0)]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_string()))
            .collect()
    };
    let server = std::sync::Arc::new(std::sync::Mutex::new(DbServer { status: status(100, 1_000), ..DbServer::default() }));
    let (mut rig, id) = other_rig(cx, ConnectionKind::Clickhouse, server);
    rig.open(&id);
    assert!(rig.server.lock().unwrap().statements[0].contains("system.events"));
    rig.tick(10, |server| server.status = status(150, 51_000));
    let snapshot = rig.snapshot();
    assert_eq!(chart(&snapshot, "running_queries").current, [Some(3.0)]);
    assert_eq!(chart(&snapshot, "connections").current, [Some(5.0), Some(1.0)]);
    assert_eq!(chart(&snapshot, "qps").current, [Some(5.0)]);
    assert_eq!(chart(&snapshot, "rows_read").current, [Some(5_000.0)]);
}

#[gpui::test]
fn firebird_reads_the_monitoring_tables_and_works_rates_a_hit_ratio_and_the_waits_out(cx: &mut TestAppContext) {
    // active, idle, idle in transaction, longest statement, next transaction, transaction gap, size, page reads, writes, fetches,
    // sequential reads, indexed reads, inserts, updates, deletes, memory used, memory peak
    let counters = |next: f64, reads: f64, fetches: f64, sequential: f64| vec![2.0, 4.0, 1.0, 12.0, next, 7.0, 4.0e6, reads, 20.0, fetches, sequential, 1000.0, 10.0, 5.0, 1.0, 2.0e7, 3.0e7];
    let server = std::sync::Arc::new(std::sync::Mutex::new(DbServer { firebird: counters(1000.0, 100.0, 1000.0, 5000.0), firebird_waits: Some(3.0), ..DbServer::default() }));
    let (mut rig, id) = other_rig(cx, ConnectionKind::Firebird, server);
    rig.open(&id);
    {
        let statements = rig.server.lock().unwrap().statements.clone();
        assert!(statements[0].starts_with("SELECT a.att_active") && statements[0].contains("MON$IO_STATS"), "{}", statements[0]);
        assert!(statements[0].contains("MON$ATTACHMENT_ID <> CURRENT_CONNECTION"), "the dashboard's own attachment is not counted");
        assert!(statements[1].contains("RDB$RELATION_FIELDS") && statements[2].contains("MON$RECORD_WAITS"), "{statements:?}");
    }
    let ids: Vec<&str> = rig.snapshot().charts.iter().map(|chart| chart.id).collect();
    assert_eq!(ids, ["sessions", "tps", "rows_read", "rows_written", "cache_hit", "physical_io", "lock_waits", "longest_query", "tx_gap", "db_size", "memory"]);
    assert_eq!(chart(&rig.snapshot(), "sessions").current, [Some(2.0), Some(4.0), Some(1.0)]);
    let first = rig.snapshot();
    assert_eq!(chart(&first, "longest_query").current, [Some(12.0)]);
    assert_eq!(chart(&first, "tx_gap").current, [Some(7.0)]);
    // 50 transactions started and 1000 more page fetches (100 of them reads) in 5 s; two more record waits.
    rig.tick(5, |server| {
        server.firebird = counters(1050.0, 200.0, 2000.0, 5500.0);
        server.firebird_waits = Some(5.0);
    });
    let snapshot = rig.snapshot();
    assert_eq!(chart(&snapshot, "tps").current, [Some(10.0)]);
    assert_eq!(chart(&snapshot, "rows_read").current, [Some(100.0), Some(0.0)]);
    assert_eq!(chart(&snapshot, "cache_hit").current, [Some(90.0)], "900 of 1000 page fetches were not reads from the file");
    assert_eq!(chart(&snapshot, "lock_waits").current, [Some(2.0)], "a delta, not a rate");
}

#[gpui::test]
fn firebird_without_the_record_waits_column_still_charts_the_rest(cx: &mut TestAppContext) {
    let server = std::sync::Arc::new(std::sync::Mutex::new(DbServer { firebird: vec![1.0; 17], firebird_waits: None, ..DbServer::default() }));
    let (mut rig, id) = other_rig(cx, ConnectionKind::Firebird, server);
    rig.open(&id);
    let statements = rig.server.lock().unwrap().statements.clone();
    assert!(statements.iter().all(|sql| !sql.contains("SUM(MON$RECORD_WAITS)")), "{statements:?}");
    assert_eq!(rig.snapshot().error, None);
    assert_eq!(chart(&rig.snapshot(), "sessions").current, [Some(1.0), Some(1.0), Some(1.0)]);
    assert_eq!(chart(&rig.snapshot(), "lock_waits").current, [None]);
}

#[gpui::test]
fn sql_server_reads_its_counters_and_shows_rates_a_ratio_and_the_sessions(cx: &mut TestAppContext) {
    let counters = |batches: u64, transactions: u64| -> TextRows {
        let row = |object: &str, counter: &str, value: u64| vec![Some(object.to_owned()), Some(counter.to_owned()), Some(value.to_string())];
        vec![
            row("SQLServer:SQL Statistics", "Batch Requests/sec", batches),
            row("SQLServer:Databases", "Transactions/sec", transactions),
            row("SQLServer:Locks", "Lock Waits/sec", 40),
            row("SQLServer:Locks", "Number of Deadlocks/sec", 1),
            row("SQLServer:Buffer Manager", "Page life expectancy", 3600),
            row("SQLServer:Buffer Manager", "Buffer cache hit ratio", 995),
            row("SQLServer:Buffer Manager", "Buffer cache hit ratio base", 1000),
            row("SQLServer:General Statistics", "User Connections", 12),
            row("SQLServer:Memory Manager", "Total Server Memory (KB)", 1024),
            row("sessions", "RUNNING", 2),
            row("sessions", "SLEEPING", 9),
            row("requests", "BLOCKED", 1),
        ]
    };
    let server = std::sync::Arc::new(std::sync::Mutex::new(DbServer { mssql: counters(1_000, 5_000), ..DbServer::default() }));
    let (mut rig, id) = other_rig(cx, ConnectionKind::Mssql, server);
    rig.open(&id);
    {
        let sql = rig.server.lock().unwrap().statements[0].clone();
        assert!(sql.contains("sys.dm_os_performance_counters") && sql.contains("sys.dm_exec_sessions") && sql.contains("@@SPID"), "{sql}");
    }
    let ids: Vec<&str> = rig.snapshot().charts.iter().map(|chart| chart.id).collect();
    assert_eq!(ids, ["sessions", "tps", "batch_requests", "cache_hit", "page_life", "connections", "locks_waiting", "lock_wait_rate", "deadlocks", "memory"]);
    assert_eq!(chart(&rig.snapshot(), "sessions").current, [Some(2.0), Some(9.0)]);
    assert_eq!(chart(&rig.snapshot(), "cache_hit").current, [Some(99.5)], "a ratio needs no second reading");
    assert_eq!(chart(&rig.snapshot(), "memory").current, [Some(1024.0 * 1024.0)]);
    rig.tick(10, |server| server.mssql = counters(1_500, 5_200));
    let snapshot = rig.snapshot();
    assert_eq!(chart(&snapshot, "batch_requests").current, [Some(50.0)], "500 batches in 10 s");
    assert_eq!(chart(&snapshot, "tps").current, [Some(20.0)]);
    assert_eq!(chart(&snapshot, "deadlocks").current, [Some(0.0)]);
    // A login without VIEW SERVER STATE: one line that says what to grant, and the cards keep their points.
    rig.server.lock().unwrap().fail = Some("VIEW SERVER STATE permission was denied on object 'server', database 'master'.".into());
    rig.tick(10, |_| {});
    let snapshot = rig.snapshot();
    assert!(snapshot.error.as_deref().is_some_and(|error| error.contains("grant it VIEW SERVER STATE")), "{:?}", snapshot.error);
}

#[gpui::test]
fn oracle_reads_v_sysstat_and_v_session_and_shows_rates_and_the_hit_ratio(cx: &mut TestAppContext) {
    let status = |commits: u64, logical: u64, cache: u64| -> Vec<(String, String)> {
        [
            ("user commits", commits),
            ("user rollbacks", 0),
            ("physical reads", cache),
            ("physical reads cache", cache),
            ("physical writes", 100),
            ("redo size", commits * 1_000),
            ("parse count (total)", 500),
            ("parse count (hard)", 5),
            ("execute count", commits * 4),
            ("session logical reads", logical),
            ("sess_active", 3),
            ("sess_inactive", 20),
            ("sess_blocked", 1),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_string()))
        .collect()
    };
    let server = std::sync::Arc::new(std::sync::Mutex::new(DbServer { status: status(1_000, 100_000, 1_000), ..DbServer::default() }));
    let (mut rig, id) = other_rig(cx, ConnectionKind::Oracle, server);
    rig.open(&id);
    {
        let sql = rig.server.lock().unwrap().statements[0].clone();
        assert!(sql.contains("v$sysstat") && sql.contains("v$session"), "{sql}");
    }
    let ids: Vec<&str> = rig.snapshot().charts.iter().map(|chart| chart.id).collect();
    assert_eq!(ids, ["sessions", "tps", "executions", "cache_hit", "physical_io", "redo", "parses", "locks_waiting"]);
    assert_eq!(chart(&rig.snapshot(), "sessions").current, [Some(3.0), Some(20.0)]);
    assert_eq!(chart(&rig.snapshot(), "locks_waiting").current, [Some(1.0)]);
    rig.tick(10, |server| server.status = status(1_100, 200_000, 2_000));
    let snapshot = rig.snapshot();
    assert_eq!(chart(&snapshot, "tps").current, [Some(10.0)], "100 commits in 10 s");
    assert_eq!(chart(&snapshot, "redo").current, [Some(10_000.0)]);
    assert_eq!(chart(&snapshot, "cache_hit").current, [Some(99.0)], "99 000 of 100 000 logical reads came from the cache");
    assert_eq!(chart(&snapshot, "physical_io").current, [Some(100.0), Some(0.0)]);
    // An account without the views: one line that says what to grant.
    rig.server.lock().unwrap().fail = Some("ORA-00942: table or view does not exist".into());
    rig.tick(10, |_| {});
    let snapshot = rig.snapshot();
    assert!(snapshot.error.as_deref().is_some_and(|error| error.contains("SELECT_CATALOG_ROLE")), "{:?}", snapshot.error);
}

#[gpui::test]
fn redis_reads_info_through_the_commands_path(cx: &mut TestAppContext) {
    let mut rig = redis_rig(cx);
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: crate::ui_fixture::REDIS_ID.into() }, "connection-menu-dashboard");
    rig.wait_samples(1);
    assert_eq!(rig.server.lock().unwrap().statements, ["INFO"]);
    let first = rig.snapshot();
    assert_eq!(first.charts.iter().map(|chart| chart.id).collect::<Vec<_>>(), ["clients", "ops", "memory", "hit_ratio", "keys"]);
    assert_eq!(chart(&first, "clients").current, [Some(4.0)]);
    assert_eq!(chart(&first, "memory").current, [Some(2_097_152.0)]);
    assert_eq!(chart(&first, "keys").current, [Some(10.0)]);
    rig.tick(5, |server| server.info = redis_info(1_500, 1_300, 200));
    let second = rig.snapshot();
    assert_eq!(chart(&second, "ops").current, [Some(100.0)]);
    assert_eq!(chart(&second, "hit_ratio").current, [Some(80.0)], "400 hits, 100 misses in the interval");
}

fn mongo_status(queries: i64, inserts: i64, bytes_in: i64) -> serde_json::Value {
    let long = |n: i64| serde_json::json!({ "$numberLong": n.to_string() });
    serde_json::json!({
        "connections": { "current": 12, "available": 800, "active": 2 },
        "mem": { "resident": 512 },
        "network": { "bytesIn": long(bytes_in), "bytesOut": long(bytes_in * 10) },
        "opcounters": { "insert": long(inserts), "query": long(queries), "update": long(0), "delete": long(0), "getmore": long(0), "command": long(queries * 2) },
        "globalLock": { "activeClients": { "readers": 2, "writers": 1 } },
        "ok": { "$numberDouble": "1.0" }
    })
}

#[gpui::test]
fn mongodb_reads_server_status_and_a_server_that_refuses_it_is_one_line(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.server.lock().unwrap().mongo = mongo_status(1000, 100, 1_000_000);
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() }, "connection-menu-dashboard");
    rig.wait_samples(1);
    assert_eq!(rig.server.lock().unwrap().statements, ["serverStatus"]);
    let first = rig.snapshot();
    assert_eq!(first.error, None);
    assert_eq!(
        first.charts.iter().map(|chart| chart.id).collect::<Vec<_>>(),
        ["connections", "ops_read", "ops_write", "ops", "docs_read", "docs_written", "traffic", "memory", "wt_cache", "active_clients"]
    );
    assert_eq!(first.top, None, "no top queries on MongoDB");
    // Every card is drawn, with its value or legend and its plot.
    for chart in &first.charts {
        for part in ["card", "plot", "range"] {
            let selector = format!("dashboard-{part}-{}", chart.id);
            assert!(rig.visual.debug_bounds(Box::leak(selector.into_boxed_str())).is_some(), "{part} of {}", chart.id);
        }
    }
    assert_eq!(chart(&first, "connections").current, [Some(12.0), Some(2.0)]);
    assert_eq!(chart(&first, "memory").current, [Some(512.0 * 1_048_576.0)]);
    assert_eq!(chart(&first, "active_clients").current, [Some(2.0), Some(1.0)]);
    assert_eq!(chart(&first, "ops").current, [None], "a rate needs two readings");
    // A section this server does not report: its charts have no data and no error.
    assert_eq!((chart(&first, "wt_cache").current.clone(), chart(&first, "docs_read").current.clone()), (vec![None, None], vec![None]));
    // Five seconds later: 500 more queries, 50 more inserts, 50 000 more bytes in.
    rig.tick(5, |server| server.mongo = mongo_status(1500, 150, 1_050_000));
    let second = rig.snapshot();
    assert_eq!(chart(&second, "ops_read").current, [Some(100.0), Some(0.0)]);
    assert_eq!(chart(&second, "ops_write").current, [Some(10.0), Some(0.0), Some(0.0)]);
    assert_eq!(chart(&second, "ops").current, [Some(200.0)]);
    assert_eq!(chart(&second, "traffic").current, [Some(10_000.0), Some(100_000.0)]);
    // A restart: the counters begin again, a gap.
    rig.tick(5, |server| server.mongo = mongo_status(10, 1, 100));
    assert_eq!(chart(&rig.snapshot(), "ops_read").values[0], [None, Some(100.0), None]);
    // The server refuses serverStatus: one clear line, a gap in every chart.
    let denied = serde_json::json!({ "ok": { "$numberDouble": "0.0" }, "errmsg": "not authorized on admin to execute command { serverStatus: 1 }", "codeName": "Unauthorized" });
    for _ in 0..2 {
        rig.tick(5, |server| server.mongo = denied.clone());
    }
    let refused = rig.snapshot();
    assert_eq!(refused.error.as_deref(), Some("not authorized on admin to execute command { serverStatus: 1 }"));
    assert!(rig.visual.debug_bounds("dashboard-error").is_some());
    assert!(refused.charts.iter().all(|chart| chart.values.iter().all(|series| series.len() == 5)));
}

// ---- replication -----------------------------------------------------------------------------------------------------------

use crate::app::dashboard::{Level, Replication};

fn text_rows(rows: &[&[&str]]) -> TextRows {
    rows.iter().map(|row| row.iter().map(|cell| Some((*cell).to_owned())).collect()).collect()
}

fn replication_status(snapshot: &Snapshot) -> &crate::app::dashboard::Status {
    let Replication::Status(status) = &snapshot.replication else { panic!("a replication status, not {:?}", snapshot.replication) };
    status
}

fn replication_note(snapshot: &Snapshot) -> &str {
    let Replication::Note(note) = &snapshot.replication else { panic!("a replication note, not {:?}", snapshot.replication) };
    note
}

/// The header's lag and the card's current value are one number: the card is the history of the very lag the header shows, so the last
/// point of the history is the header's lag (and a section with no lag has no card to disagree with).
fn assert_one_lag(snapshot: &Snapshot) {
    match &snapshot.replication {
        Replication::Status(status) if status.lag.is_some() => assert_eq!(snapshot.lag.last().copied().flatten(), status.lag, "header and card: {snapshot:?}"),
        _ => {}
    }
}

fn has(rig: &mut DbRig<'_>, selector: &'static str) -> bool {
    rig.visual.debug_bounds(selector).is_some()
}

/// The statements of a PostgreSQL standby: its state, its WAL receiver (`delay` seconds behind), no standbys of its own, no slots.
fn pg_standby(delay: &str) -> Vec<(&'static str, Result<TextRows, ReadError>)> {
    vec![
        ("pg_is_in_recovery()::text", Ok(text_rows(&[&["160004", "true"]]))),
        ("FROM (SELECT 1) one LEFT JOIN pg_stat_wal_receiver", Ok(text_rows(&[&["0/5000148", "0/5000100", delay, "72", "streaming", "tablex-repl-pg1", "5432", "standby1", "0.4"]]))),
        ("FROM pg_stat_replication", Ok(Vec::new())),
        ("FROM pg_replication_slots", Ok(Vec::new())),
    ]
}

#[gpui::test]
fn a_standby_gets_a_replication_section_that_is_read_with_every_sample_and_keeps_the_lag_history(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.server.lock().unwrap().repl = pg_standby("42.5");
    rig.open_pg_from_the_menu();
    let first = rig.snapshot();
    assert_eq!(first.error, None);
    let status = replication_status(&first);
    assert!(status.summary.contains("tablex-repl-pg1:5432"), "{}", status.summary);
    assert_eq!((status.lag, status.level), (Some(42.5), Level::Warn));
    assert_eq!(first.lag, [Some(42.5)]);
    assert_one_lag(&first);
    for selector in ["dashboard-replication", "dashboard-replication-summary", "dashboard-replication-lag", "dashboard-replication-table-0", "dashboard-replication-row-0-0", "dashboard-card-repl_lag", "dashboard-plot-repl_lag"] {
        assert!(has(&mut rig, selector), "{selector}");
    }
    // The section is read with the dashboard's own sample: the four statements of a standby (its state, the receiver, its own standbys, its
    // slots) per sample, on the same clock; the lag chart takes the next point, and goes critical from a minute.
    let asked = |rig: &DbRig<'_>| rig.server.lock().unwrap().statements.iter().filter(|sql| sql.contains("pg_is_in_recovery()") || sql.contains("pg_stat_wal_receiver") || sql.contains("FROM pg_stat_replication") || sql.contains("FROM pg_replication_slots")).count();
    assert_eq!(asked(&rig), 4);
    rig.tick(5, |server| server.repl = pg_standby("75"));
    let second = rig.snapshot();
    assert_eq!((replication_status(&second).lag, replication_status(&second).level), (Some(75.0), Level::Crit));
    assert_eq!(second.lag, [Some(42.5), Some(75.0)]);
    assert_one_lag(&second);
    assert_eq!(asked(&rig), 8);
    assert_eq!((second.interval, second.timer_running), (5, true), "the dashboard's one clock, no timer of its own");
    // It catches up: a lag of nothing is a point, not a gap.
    rig.tick(5, |server| server.repl = pg_standby("0"));
    assert_eq!(rig.snapshot().lag, [Some(42.5), Some(75.0), Some(0.0)]);
    assert_one_lag(&rig.snapshot());
    assert_eq!(replication_status(&rig.snapshot()).level, Level::Normal);
    // A sample that fails is a gap in the lag history too, and the section keeps what it last read.
    rig.tick(5, |server| server.fail = Some("terminating connection".into()));
    let failed = rig.snapshot();
    assert_eq!((failed.lag.len(), failed.lag[3]), (4, None));
    assert!(failed.error.is_some() && has(&mut rig, "dashboard-replication"));
}

#[gpui::test]
fn a_primary_with_no_standby_says_so_in_a_line_and_has_no_lag_card(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    let snapshot = rig.snapshot();
    assert!(replication_note(&snapshot).contains("no standby"), "{:?}", snapshot.replication);
    assert!(has(&mut rig, "dashboard-replication") && has(&mut rig, "dashboard-replication-note"));
    assert!(!has(&mut rig, "dashboard-replication-lag") && !has(&mut rig, "dashboard-card-repl_lag"));
}

#[gpui::test]
fn a_missing_privilege_is_a_note_in_the_section_and_the_dashboard_keeps_working(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.server.lock().unwrap().repl = vec![("pg_is_in_recovery()::text", Err(ReadError::from_server("permission denied for function pg_is_in_recovery".into())))];
    rig.open_pg_from_the_menu();
    let snapshot = rig.snapshot();
    assert!(replication_note(&snapshot).contains("pg_monitor"), "{:?}", snapshot.replication);
    // No error line, and the counters are charted as ever.
    assert_eq!((snapshot.error.clone(), snapshot.samples), (None, 1));
    assert!(!has(&mut rig, "dashboard-error") && has(&mut rig, "dashboard-replication-note"));
    assert_eq!(chart(&snapshot, "sessions").current, [Some(2.0), Some(5.0), Some(1.0)]);
    // One of the views refused, the others read: the standby's slots show, and the section says which view it could not read.
    rig.tick(5, |server| {
        server.repl = vec![
            ("pg_is_in_recovery()::text", Ok(text_rows(&[&["160004", "false"]]))),
            ("FROM pg_stat_replication", Err(ReadError::from_server("permission denied for view pg_stat_replication".into()))),
            ("FROM pg_replication_slots", Ok(text_rows(&[&["standby1", "physical", "", "false", "reserved", "12884901888"]]))),
        ]
    });
    let partial = rig.snapshot();
    let status = replication_status(&partial);
    assert!(status.notes.iter().any(|note| note.contains("pg_stat_replication could not be read")), "{:?}", status.notes);
    assert_eq!((status.tables[0].rows[0][5].text.as_str(), status.level), ("12 GB", Level::Crit), "a slot that holds 12 GB back");
    assert_eq!(partial.error, None);
}

#[gpui::test]
fn engines_with_no_replication_tablex_reads_have_no_section(cx: &mut TestAppContext) {
    let server = std::sync::Arc::new(std::sync::Mutex::new(DbServer { status: vec![("1".into(), "2".into())], ..DbServer::default() }));
    let (mut rig, id) = other_rig(cx, ConnectionKind::Db2, server);
    rig.open(&id);
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.error.clone(), snapshot.replication.clone()), (None, Replication::Hidden));
    assert!(!has(&mut rig, "dashboard-replication") && has(&mut rig, "dashboard-view"));
    assert!(rig.server.lock().unwrap().statements.iter().all(|sql| !sql.contains("HADR") && !sql.contains("replica")), "nothing is asked for it");
}

fn named(names: &[&str], rows: &[&[&str]]) -> (Vec<String>, TextRows) {
    (names.iter().map(|name| (*name).to_owned()).collect(), text_rows(rows))
}

const REPLICA_COLUMNS: [&str; 12] = [
    "Replica_IO_State", "Source_Host", "Source_Port", "Replica_IO_Running", "Replica_SQL_Running", "Last_IO_Errno", "Last_IO_Error", "Last_SQL_Error", "Seconds_Behind_Source", "Replica_SQL_Running_State",
    "Executed_Gtid_Set", "Channel_Name",
];

#[gpui::test]
fn mysql_shows_its_replica_status_and_a_stopped_thread_is_critical(cx: &mut TestAppContext) {
    let server = std::sync::Arc::new(std::sync::Mutex::new(DbServer {
        status: mysql_status(10_000, 100_000, 1_000, 5),
        repl: vec![
            ("SELECT VERSION()", Ok(text_rows(&[&["8.4.13"]]))),
            ("gtid_executed", Ok(text_rows(&[&["23db238a-f581-11f1-a5d3-36c94d6d32b7:1-10"]]))),
            ("replication_group_members", Err(ReadError::Failed("Table 'performance_schema.replication_group_members' doesn't exist".into()))),
        ],
        repl_named: vec![
            ("SHOW REPLICA STATUS", named(&REPLICA_COLUMNS, &[&["Waiting for source to send event", "tablex-repl-mysql1", "3306", "Yes", "Yes", "0", "", "", "4", "Replica has read all relay log", "23db238a:1-10", ""]])),
            ("SHOW REPLICAS", named(&["Server_Id", "Host", "Port", "Source_Id", "Replica_UUID"], &[])),
        ],
        ..DbServer::default()
    }));
    let (mut rig, id) = other_rig(cx, ConnectionKind::Mysql, server);
    rig.open(&id);
    let first = rig.snapshot();
    let status = replication_status(&first);
    assert_eq!((status.lag, status.level, first.lag.clone()), (Some(4.0), Level::Normal, vec![Some(4.0)]));
    assert!(status.summary.contains("Replica, 1 connection"), "{}", status.summary);
    assert!(rig.server.lock().unwrap().statements.iter().any(|sql| sql == "SHOW REPLICA STATUS"));
    assert!(has(&mut rig, "dashboard-replication-lag") && has(&mut rig, "dashboard-replication-table-0"));
    // The SQL thread dies: critical, with no number of seconds (the server says NULL).
    rig.tick(5, |server| {
        server.repl_named[0].1 = named(&REPLICA_COLUMNS, &[&["Waiting for source", "tablex-repl-mysql1", "3306", "Yes", "No", "1062", "", "Could not execute Write_rows event on table shop.t; Duplicate entry '1' for key 't.PRIMARY'", "", "", "", ""]]);
        server.repl_named[0].1 .1[0][8] = None;
    });
    let broken = rig.snapshot();
    let status = replication_status(&broken);
    assert_eq!((status.level, status.lag), (Level::Crit, None));
    assert!(status.tables[0].rows[0][7].text.contains("Duplicate entry"), "{:?}", status.tables[0].rows[0]);
    assert_eq!(broken.lag, [Some(4.0), None], "no number is a gap, not a zero");
    // Without REPLICATION CLIENT the server refuses the SHOW: a line, no failed sample.
    rig.server.lock().unwrap().repl_named.clear();
    rig.tick(5, |_| {});
    let refused = rig.snapshot();
    assert!(matches!(refused.replication, Replication::Note(_)) && refused.error.is_none(), "{:?}", refused.replication);
}

#[gpui::test]
fn redis_reads_replication_from_the_info_it_already_has(cx: &mut TestAppContext) {
    let mut rig = redis_rig(cx);
    let info = |lag: u32| format!("{}# Replication\r\nrole:master\r\nconnected_slaves:1\r\nslave0:ip=172.18.0.13,port=6379,state=online,offset=42,lag={lag}\r\nmaster_repl_offset:100\r\n", redis_info(1000, 900, 100));
    rig.server.lock().unwrap().info = info(2);
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: crate::ui_fixture::REDIS_ID.into() }, "connection-menu-dashboard");
    rig.wait_samples(1);
    assert_eq!(rig.server.lock().unwrap().statements, ["INFO"], "the same INFO: no second command");
    let first = rig.snapshot();
    assert_eq!((replication_status(&first).lag, first.lag.clone()), (Some(2.0), vec![Some(2.0)]));
    rig.tick(5, |server| server.info = info(15));
    assert_eq!((replication_status(&rig.snapshot()).level, rig.server.lock().unwrap().statements.len()), (Level::Warn, 2));
}

fn replica_set(secondary_ms: i64) -> serde_json::Value {
    let date = |ms: i64| serde_json::json!({ "$date": { "$numberLong": ms.to_string() } });
    let member = |id: i32, name: &str, state: i32, state_str: &str, health: i32, applied: i64| {
        serde_json::json!({
            "_id": id, "name": name, "health": health, "state": state, "stateStr": state_str, "uptime": 62, "optimeDate": date(applied / 1000 * 1000),
            "lastAppliedWallTime": date(applied), "lastHeartbeatRecv": date(1_797_007_106_000_i64), "lastHeartbeatMessage": "", "infoMessage": "",
            "syncSourceHost": if state == 2 { "mongo1:27017" } else { "" },
        })
    };
    serde_json::json!({
        "set": "rs0", "date": date(1_797_007_108_000_i64), "myState": 1, "ok": 1.0,
        "members": [member(0, "mongo1:27017", 1, "PRIMARY", 1, 1_797_007_091_000), member(1, "mongo2:27017", 2, "SECONDARY", 1, secondary_ms), member(2, "mongo3:27017", 8, "(not reachable/healthy)", 0, 1_797_007_040_000)],
    })
}

#[gpui::test]
fn mongodb_shows_its_replica_set_with_a_lagging_and_a_down_member_and_the_oplog(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    {
        let mut server = rig.server.lock().unwrap();
        server.mongo = mongo_status(1000, 100, 1_000_000);
        let oplog = |t: i64| serde_json::json!({ "cursor": { "firstBatch": [{ "ts": { "$timestamp": { "t": t, "i": 1 } } }], "id": 0, "ns": "local.oplog.rs" }, "ok": 1 });
        server.repl_mongo = vec![("replSetGetStatus", replica_set(1_797_007_091_000 - 20_000)), ("find", oplog(1_797_000_000)), ("collStats", serde_json::json!({ "size": 5197, "maxSize": 1_191_597_312_i64, "ok": 1 }))];
    }
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() }, "connection-menu-dashboard");
    rig.wait_samples(1);
    let first = rig.snapshot();
    let status = replication_status(&first);
    assert!(status.summary.contains("rs0") && status.summary.contains("mongo1:27017"), "{}", status.summary);
    // 20 s behind: a warning; the member that is down is 51 s behind and critical; the worst lag is the chart's.
    assert_eq!((status.lag, status.level), (Some(51.0), Level::Crit));
    let members = &status.tables[0];
    assert_eq!((members.rows[1][5].text.as_str(), members.rows[1][5].level, members.rows[2][2].level), ("20 s", Level::Warn, Level::Crit));
    assert_eq!(status.tables[1].title, "Oplog");
    assert!(has(&mut rig, "dashboard-replication-row-0-2") && has(&mut rig, "dashboard-replication-table-1"));
    assert_eq!(first.error, None);
    // It is no replica set after all (a standalone): one line, and the lag card goes.
    rig.tick(5, |server| server.repl_mongo = vec![("replSetGetStatus", serde_json::json!({ "ok": 0, "errmsg": "not running with --replSet", "code": 76, "codeName": "NoReplicationEnabled" }))]);
    let after = rig.snapshot();
    assert!(replication_note(&after).starts_with("Not a replica set"), "{:?}", after.replication);
    assert!(!has(&mut rig, "dashboard-card-repl_lag") && has(&mut rig, "dashboard-replication-note"));
}

#[gpui::test]
fn a_mongodb_driver_that_does_not_run_the_command_is_a_note_not_a_failed_dashboard(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.server.lock().unwrap().mongo = mongo_status(1000, 100, 1_000_000);
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() }, "connection-menu-dashboard");
    rig.wait_samples(1);
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.error, None);
    assert!(replication_note(&snapshot).starts_with("Replication could not be read"), "{:?}", snapshot.replication);
}

// ---- top queries -----------------------------------------------------------------------------------------------------------

#[gpui::test]
fn top_queries_show_when_pg_stat_statements_is_installed_and_are_hidden_when_not(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    assert!(rig.snapshot().top.is_none() && rig.visual.debug_bounds("dashboard-top").is_none(), "no extension: no card");
    assert_eq!(rig.server.lock().unwrap().statements.iter().filter(|sql| sql.contains("pg_stat_statements")).count(), 1, "probed, then left alone");
}

#[gpui::test]
fn top_queries_are_read_again_only_every_few_seconds(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    {
        let mut server = rig.server.lock().unwrap();
        server.extension = true;
        server.top = vec![
            vec![Some("SELECT * FROM orders WHERE id = $1".into()), Some("900".into()), Some("4500.5".into()), Some("5.0".into()), Some("900".into())],
            vec![Some("UPDATE accounts SET balance = $1".into()), Some("10".into()), Some("250".into()), Some("25".into()), Some("10".into())],
        ];
    }
    rig.open_pg_from_the_menu();
    let top: Vec<TopQuery> = rig.snapshot().top.expect("the card has rows");
    assert_eq!((top.len(), top[0].calls, top[0].mean_ms, top[1].query.as_str()), (2, 900.0, 5.0, "UPDATE accounts SET balance = $1"));
    assert!(rig.visual.debug_bounds("dashboard-top").is_some() && rig.visual.debug_bounds("dashboard-top-row-1").is_some());
    let sql = rig.server.lock().unwrap().statements.iter().find(|sql| sql.contains("FROM pg_stat_statements")).cloned().unwrap();
    assert!(sql.contains("ORDER BY total_exec_time DESC LIMIT 10") && sql.contains("NOT LIKE '%tablex dashboard%'"), "{sql}");
    // It is read again only after a few seconds, so a sample a second later keeps it.
    let reads = |rig: &DbRig<'_>| rig.server.lock().unwrap().statements.iter().filter(|sql| sql.contains("FROM pg_stat_statements")).count();
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("up up enter");
    settle(rig.visual);
    assert_eq!(rig.snapshot().interval, 1);
    let before = reads(&rig);
    rig.tick(1, |_| {});
    assert_eq!((reads(&rig), rig.snapshot().top.map(|top| top.len())), (before, Some(2)));
    rig.tick(5, |_| {});
    assert_eq!(reads(&rig), before + 1);
}

// ---- the clock -------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_interval_select_changes_the_one_clock_and_pause_stops_the_reading(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    assert_eq!(rig.snapshot().interval, 5, "5 s to begin with");
    // Open the select and dismiss it with Escape: nothing changes.
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert_eq!(rig.snapshot().interval, 5);
    // One down from 5 s: 10 s. The next sample comes after 10 s, not 5.
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    assert_eq!((rig.snapshot().interval, rig.snapshot().timer_running), (10, true));
    let base = rig.statements();
    rig.visual.cx.executor().advance_clock(Duration::from_millis(5500));
    settle(rig.visual);
    assert_eq!(rig.statements(), base, "the old 5 s clock is gone");
    rig.tick(5, |_| {});
    assert_eq!(rig.statements(), base + 1);
    // Reopened, it still holds 10 s: two up is 2 s.
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("up up enter");
    settle(rig.visual);
    assert_eq!(rig.snapshot().interval, 2);

    // Pause: no clock, and nothing is read however long it waits.
    rig.click("dashboard-pause");
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.paused, snapshot.timer_running), (true, false));
    let paused_at = (rig.statements(), snapshot.samples);
    rig.visual.cx.executor().advance_clock(Duration::from_secs(60));
    settle(rig.visual);
    assert_eq!((rig.statements(), rig.snapshot().samples), paused_at, "pausing stops querying");
    // Changing the interval while paused does not start the clock.
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    assert!(!rig.snapshot().timer_running);
    // Resume: one reading at once, and the clock again.
    rig.click("dashboard-pause");
    rig.wait_samples(paused_at.1 + 1);
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.paused, snapshot.timer_running, rig.statements()), (false, true, paused_at.0 + 1));
}

#[gpui::test]
fn closing_the_tab_ends_the_session_and_the_clock(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    rig.tick(5, |_| {});
    assert_eq!(rig.server.lock().unwrap().opened, 1, "one session for every sample");
    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    let weak = rig.view().downgrade();
    let reads = rig.statements();
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    settle(rig.visual);
    assert!(rig.app.read_with(rig.visual, |this, _| this.dashboards.is_empty()));
    assert!(weak.upgrade().is_none(), "the tab's entity is gone");
    rig.visual.cx.executor().advance_clock(Duration::from_secs(60));
    settle(rig.visual);
    assert_eq!(rig.statements(), reads, "a closed tab reads nothing");
    let server = rig.server.clone();
    wait_until(rig.visual, "the session to be let go", |_| server.lock().unwrap().closed >= 1);
}

#[gpui::test]
fn closing_the_connection_stops_the_clock_and_opening_it_again_starts_it(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    let view = rig.view();
    view.update(rig.visual, |view, cx| view.connection_released(cx));
    let snapshot = rig.snapshot();
    assert!(snapshot.disconnected && !snapshot.timer_running && snapshot.error.as_deref().is_some_and(|text| text.contains("connection is closed")));
    let reads = rig.statements();
    rig.visual.cx.executor().advance_clock(Duration::from_secs(30));
    settle(rig.visual);
    assert_eq!(rig.statements(), reads, "a closed connection is not read");
    let source = rig.app.read_with(rig.visual, |this, _| this.dashboard_source(OA_PG));
    view.update(rig.visual, |view, cx| view.connection_reopened(source, cx));
    rig.wait_samples(2);
    let snapshot = rig.snapshot();
    assert!(!snapshot.disconnected && snapshot.timer_running && snapshot.error.is_none(), "{snapshot:?}");
}

#[gpui::test]
fn a_sample_in_flight_over_a_reconnect_is_dropped_and_no_rate_spans_two_servers(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    rig.tick(5, |server| server.pg[4] += 500.0);
    let old = rig.server.clone();
    old.lock().unwrap().hold = true;
    let interval = rig.snapshot().interval;
    rig.visual.cx.executor().advance_clock(Duration::from_secs(interval));
    let view = rig.view();
    wait_until(rig.visual, "a sample to be in flight", |visual| view.read_with(visual, |view, _| view.snapshot().loading));
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(OA_PG, cx));
    settle(rig.visual);
    // The same connection, another server: its own number of active sessions and its own counters.
    let new = pg_server();
    new.lock().unwrap().pg[0] = 7.0;
    new.lock().unwrap().now = 100.0;
    db_wire(&rig.app, rig.visual, &new);
    rig.server = new.clone();
    rig.app.update(rig.visual, |this, cx| {
        let attempt = this.sessions.begin_connect(OA_PG).expect("closed");
        this.sessions.finish_connect(OA_PG, attempt, Ok(()));
        this.rerun_tabs_after_reconnect(OA_PG, cx);
    });
    rig.wait_samples(3);
    old.lock().unwrap().hold = false;
    let closed = old.clone();
    wait_until(rig.visual, "the old session to be let go", |_| closed.lock().unwrap().closed == 1);
    settle(rig.visual);
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.samples, 3, "the old server's late sample is not taken");
    assert_eq!(chart(&snapshot, "sessions").current[0], Some(7.0));
    assert_eq!(chart(&snapshot, "tps").current[0], None, "no rate between the two servers' counters");
}

// ---- gaps ------------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_failing_sample_is_a_gap_and_one_line_that_the_next_good_sample_clears(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    rig.tick(5, |server| server.pg[4] += 500.0);
    assert!(rig.visual.debug_bounds("dashboard-error").is_none());
    // The server starts refusing: each failed sample is a gap in every chart, and the message is there once, not once per sample.
    for _ in 0..3 {
        rig.tick(5, |server| server.fail = Some("terminating connection due to administrator command".into()));
    }
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.error.as_deref(), Some("terminating connection due to administrator command"));
    assert_eq!(chart(&snapshot, "tps").values, [[None, Some(100.0), None, None, None]]);
    assert_eq!(chart(&snapshot, "sessions").values[0].len(), 5);
    assert!(snapshot.charts.iter().all(|chart| chart.values.iter().all(|series| series.len() == 5)), "every chart has the same points");
    assert!(rig.visual.debug_bounds("dashboard-error").is_some(), "the line is drawn");
    // A failed sample dropped the session, so the next one connects again; it succeeds, the line goes, and the rate counts from the
    // last good reading over the whole time since.
    rig.tick(5, |server| {
        server.fail = None;
        server.pg[4] += 1_000.0;
    });
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.error, None);
    assert!(rig.visual.debug_bounds("dashboard-error").is_none());
    assert_eq!(chart(&snapshot, "tps").current, [Some(50.0)], "1000 more commits since the last good reading, 20 s before");
    assert!(rig.server.lock().unwrap().opened >= 2, "a new session after the failures");
}

#[gpui::test]
fn a_sample_that_does_not_answer_is_given_up_on_once_and_never_stacks(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    rig.server.lock().unwrap().hold = true;
    rig.server.lock().unwrap().now += 5.0;
    // The clock runs while the server does not answer: the sample in flight is the only one, ticks wait.
    rig.visual.cx.executor().advance_clock(Duration::from_millis(5100));
    settle(rig.visual);
    assert!(rig.snapshot().loading);
    rig.server.lock().unwrap().now += 5.0;
    rig.visual.cx.executor().advance_clock(Duration::from_millis(5100));
    settle(rig.visual);
    // After the timeout: a gap and one message.
    rig.visual.cx.executor().advance_clock(Duration::from_secs(10));
    settle(rig.visual);
    let snapshot = rig.snapshot();
    assert!(snapshot.error.as_deref().is_some_and(|text| text.contains("did not answer")), "{snapshot:?}");
    assert_eq!(chart(&snapshot, "locks_waiting").values, [[Some(3.0), None]]);
    // It answers at last: what it says is dropped (the gap stands), and the next tick samples again.
    rig.server.lock().unwrap().hold = false;
    let view = rig.view();
    wait_until(rig.visual, "the late sample to end", |visual| view.read_with(visual, |view, _| !view.snapshot().loading));
    assert_eq!(chart(&rig.snapshot(), "locks_waiting").values[0].len(), 2, "no point for the late answer");
    rig.tick(5, |_| {});
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.error.as_deref(), chart(&snapshot, "locks_waiting").values[0].len()), (None, 3));
}

#[gpui::test]
fn giving_up_on_a_sample_does_not_wait_for_the_cancel_round_trip(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    rig.server.lock().unwrap().hold = true;
    rig.server.lock().unwrap().now += 5.0;
    rig.visual.cx.executor().advance_clock(Duration::from_millis(5100));
    settle(rig.visual);
    assert!(rig.snapshot().loading);
    // The cancel is a network round trip that does not return until the test lets it: the tab must not wait for it.
    let (release, entered, finished) = (std::sync::Arc::new(AtomicBool::new(false)), std::sync::Arc::new(AtomicBool::new(false)), std::sync::Arc::new(AtomicBool::new(false)));
    let canceller: std::sync::Arc<dyn Fn() + Send + Sync> = {
        let (release, entered, finished) = (release.clone(), entered.clone(), finished.clone());
        std::sync::Arc::new(move || {
            entered.store(true, Ordering::SeqCst);
            while !release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            finished.store(true, Ordering::SeqCst);
        })
    };
    let slot = rig.view().read_with(rig.visual, |view, _| view.cancel_slot());
    *slot.lock().unwrap() = Some(canceller);
    rig.visual.cx.executor().advance_clock(Duration::from_secs(10));
    settle(rig.visual);
    let snapshot = rig.snapshot();
    assert!(snapshot.error.as_deref().is_some_and(|text| text.contains("did not answer")), "{snapshot:?}");
    wait_until(rig.visual, "the cancel to start", |_| entered.load(Ordering::SeqCst));
    assert!(!finished.load(Ordering::SeqCst), "the UI thread returned while the cancel was still blocked");
    release.store(true, Ordering::SeqCst);
    rig.server.lock().unwrap().hold = false;
    wait_until(rig.visual, "the cancel to end", |_| finished.load(Ordering::SeqCst));
}

// ---- the chart -------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn hovering_a_chart_shows_the_values_at_that_time(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    for step in 0..4 {
        rig.tick(5, move |server| {
            server.pg[0] = 2.0 + f64::from(step);
            server.pg[1] = 5.0;
            server.pg[2] = 1.0;
        });
    }
    let plot = rig.visual.debug_bounds("dashboard-plot-sessions").expect("the plot of the sessions card");
    TOOLTIP.with(|shown| *shown.borrow_mut() = None);
    // The right edge of the plot is the latest sample.
    let at = gpui::point(plot.right() - gpui::px(6.0), plot.center().y);
    rig.visual.simulate_mouse_move(at, None, Default::default());
    settle(rig.visual);
    let (title, rows) = TOOLTIP.with(|shown| shown.borrow().clone()).expect("a tooltip is drawn");
    assert_eq!(title.len(), 8, "a time of day: {title}");
    assert_eq!(rows, [("Active".to_owned(), "5".to_owned()), ("Idle".to_owned(), "5".to_owned()), ("Idle in transaction".to_owned(), "1".to_owned())]);
    // The left edge of the data (the first sample, ahead of the 30 s the axis spans at least) is a different time.
    let early = gpui::point(plot.origin.x + gpui::px(4.0) + (plot.size.width - gpui::px(8.0)) * (10.0 / 30.0), plot.center().y);
    rig.visual.simulate_mouse_move(early, None, Default::default());
    settle(rig.visual);
    let (_, early_rows) = TOOLTIP.with(|shown| shown.borrow().clone()).expect("a tooltip is drawn");
    assert_ne!(early_rows[0].1, "5", "an earlier sample had fewer active sessions: {early_rows:?}");
}

#[gpui::test]
fn the_history_is_bounded_whatever_the_interval(cx: &mut TestAppContext) {
    let mut rig = pg_rig(cx);
    rig.open_pg_from_the_menu();
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("up up enter");
    settle(rig.visual);
    assert_eq!(rig.snapshot().interval, 1);
    for _ in 0..40 {
        rig.tick(1, |_| {});
    }
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.samples, 41);
    assert!(snapshot.charts.iter().all(|chart| chart.values.iter().all(|series| series.len() == 41)));
}

// ---- live servers (ignored: they need containers) --------------------------------------------------------------------------
//
// Each connects the app to a container at the address in TABLEX_TEST_*_URI, opens the dashboard on its real second session, generates
// load from another connection, and checks that the rates really moved.

fn live_wait_for(rig: &mut DbRig<'_>, what: &str, ready: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let started = std::time::Instant::now();
    loop {
        let before = rig.snapshot().samples;
        rig.visual.cx.executor().advance_clock(Duration::from_millis(1100));
        let view = rig.view();
        wait_until(rig.visual, "a live sample", |visual| view.read_with(visual, |view, _| view.snapshot().samples > before && !view.snapshot().loading));
        let snapshot = rig.snapshot();
        assert_eq!(snapshot.error, None, "{what}: {snapshot:?}");
        if ready(&snapshot) {
            return snapshot;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "{what}: not seen in time: {snapshot:?}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn live_sql(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str, load: &'static [&'static str], expect: &[(&str, usize)]) {
    use crate::app::accounts::DriverCatalog;
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated container URI");
        return;
    };
    let rig = nav_rig(cx, kind, driver, &uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    let mut rig = DbRig { app, visual, server: Default::default() };
    // The real session: nothing injected.
    rig.open(&key);
    let first = rig.snapshot();
    assert_eq!(first.error, None, "{first:?}");
    assert!(first.charts.iter().any(|chart| chart.current.iter().any(Option::is_some)), "gauges have values: {first:?}");
    // Load, on a second connection: a loop of statements while the dashboard samples every second.
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("up up enter");
    settle(rig.visual);
    assert_eq!(rig.snapshot().interval, 1);
    let mut worker = handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map(DriverCatalog::of_session).unwrap_or_else(|error| panic!("a second connection: {error}"));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let running = stop.clone();
    let thread = std::thread::spawn(move || {
        while !running.load(std::sync::atomic::Ordering::Relaxed) {
            for statement in load {
                let _ = worker.run(statement);
            }
        }
        let _ = worker.run("DROP TABLE IF EXISTS tablex_dash_load");
        // Firebird has no IF EXISTS.
        let _ = worker.run("DROP TABLE tablex_dash_load");
    });
    let moved = live_wait_for(&mut rig, "the rates move under load", |snapshot| {
        expect.iter().all(|(id, series)| chart(snapshot, id).current.get(*series).copied().flatten().is_some_and(|value| value > 0.0))
    });
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    thread.join().unwrap();
    eprintln!("{env}: {:?}", moved.charts.iter().map(|chart| (chart.id, chart.current.clone())).collect::<Vec<_>>());
    // Every chart has its points, none an error.
    assert!(moved.charts.iter().all(|chart| chart.values[0].len() >= 2));
    // Closing the tab ends its session on the server (the tab's own session is the only one besides the connection's).
    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    settle(rig.visual);
    assert!(rig.app.read_with(rig.visual, |this, _| this.dashboards.is_empty()));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a PostgreSQL container)"]
fn live_postgres_the_rates_move_under_load(cx: &mut TestAppContext) {
    live_sql(
        cx,
        ConnectionKind::Postgres,
        ("dbengine-postgres", "abi-v2"),
        "TABLEX_TEST_PG_URI",
        &[
            "CREATE TABLE IF NOT EXISTS tablex_dash_load (id serial PRIMARY KEY, v int)",
            "INSERT INTO tablex_dash_load (v) SELECT g FROM generate_series(1, 200) g",
            "UPDATE tablex_dash_load SET v = v + 1 WHERE id % 3 = 0",
            "SELECT count(*) FROM tablex_dash_load",
            "DELETE FROM tablex_dash_load WHERE id % 5 = 0",
        ],
        &[("tps", 0), ("rows_written", 0), ("rows_read", 0)],
    );
}

/// openGauss reads its counters with a statement of its own (no aggregate `FILTER`, no `backend_type`).
#[gpui::test]
#[ignore = "needs TABLEX_TEST_OPENGAUSS_URI (an openGauss server)"]
fn live_opengauss_the_rates_move_under_load(cx: &mut TestAppContext) {
    use_preset("opengauss");
    live_sql(
        cx,
        ConnectionKind::Postgres,
        ("dbengine-postgres", "abi-v2"),
        "TABLEX_TEST_OPENGAUSS_URI",
        &[
            "CREATE TABLE IF NOT EXISTS tablex_dash_load (id serial PRIMARY KEY, v int)",
            "INSERT INTO tablex_dash_load (v) SELECT g FROM generate_series(1, 200) g",
            "UPDATE tablex_dash_load SET v = v + 1 WHERE id % 3 = 0",
            "SELECT count(*) FROM tablex_dash_load",
            "DELETE FROM tablex_dash_load WHERE id % 5 = 0",
        ],
        &[("tps", 0), ("rows_written", 0), ("rows_read", 0)],
    );
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL container)"]
fn live_mysql_the_rates_move_under_load(cx: &mut TestAppContext) {
    live_sql(
        cx,
        ConnectionKind::Mysql,
        ("dbengine-mysql", "abi-v2"),
        "TABLEX_TEST_MYSQL_URI",
        &[
            "CREATE TABLE IF NOT EXISTS tablex_dash_load (id INT AUTO_INCREMENT PRIMARY KEY, v INT) ENGINE=InnoDB",
            "INSERT INTO tablex_dash_load (v) VALUES (1), (2), (3), (4), (5), (6), (7), (8)",
            "UPDATE tablex_dash_load SET v = v + 1 WHERE id % 3 = 0",
            "SELECT count(*) FROM tablex_dash_load",
            "DELETE FROM tablex_dash_load WHERE id % 5 = 0",
        ],
        &[("qps", 0), ("rows_read", 0), ("traffic", 0)],
    );
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (a Firebird server of its own, SYSDBA)"]
fn live_firebird_the_rates_move_under_load(cx: &mut TestAppContext) {
    live_sql(
        cx,
        ConnectionKind::Firebird,
        FIREBIRD_DRIVER,
        "TABLEX_TEST_FIREBIRD_URI",
        &[
            "CREATE TABLE tablex_dash_load (id BIGINT NOT NULL PRIMARY KEY, v INTEGER)",
            "INSERT INTO tablex_dash_load (id, v) SELECT COALESCE(MAX(id), 0) + 1, 1 FROM tablex_dash_load",
            "UPDATE tablex_dash_load SET v = v + 1",
            "SELECT COUNT(*) FROM tablex_dash_load",
            "DELETE FROM tablex_dash_load WHERE MOD(id, 5) = 0",
        ],
        &[("tps", 0), ("rows_written", 0), ("rows_read", 0)],
    );
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_DB2_URI (a Db2 server of its own, a user who may read the monitoring functions)"]
fn live_db2_the_rates_move_under_load(cx: &mut TestAppContext) {
    live_sql(
        cx,
        ConnectionKind::Db2,
        ("dbengine-db2", ""),
        "TABLEX_TEST_DB2_URI",
        &[
            "CREATE TABLE tablex_dash_load (id INT NOT NULL, v INT)",
            "INSERT INTO tablex_dash_load (id, v) WITH r(n) AS (SELECT 1 FROM SYSIBM.SYSDUMMY1 UNION ALL SELECT n + 1 FROM r WHERE n < 200) SELECT n, n FROM r",
            "UPDATE tablex_dash_load SET v = v + 1 WHERE MOD(id, 3) = 0",
            "SELECT COUNT(*) FROM tablex_dash_load",
            "DELETE FROM tablex_dash_load WHERE MOD(id, 5) = 0",
        ],
        &[("commits", 0), ("rows_read", 0), ("rows_written", 0)],
    );
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PGSS_URI (PostgreSQL started with shared_preload_libraries=pg_stat_statements)"]
fn live_postgres_top_queries_list_the_statements_the_load_ran_and_not_the_dashboards_own(cx: &mut TestAppContext) {
    use crate::app::accounts::DriverCatalog;
    let Ok(uri) = std::env::var("TABLEX_TEST_PGSS_URI") else {
        eprintln!("skipped: set TABLEX_TEST_PGSS_URI to a dedicated container URI");
        return;
    };
    let rig = nav_rig(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    let mut rig = DbRig { app, visual, server: Default::default() };
    let mut worker = handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map(DriverCatalog::of_session).unwrap_or_else(|error| panic!("a second connection: {error}"));
    worker.run("CREATE EXTENSION IF NOT EXISTS pg_stat_statements").expect("the extension can be created");
    worker.run("CREATE TABLE IF NOT EXISTS tablex_dash_top (id int)").unwrap();
    for _ in 0..30 {
        worker.run("INSERT INTO tablex_dash_top SELECT g FROM generate_series(1, 50) g").unwrap();
    }
    rig.open(&key);
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.error, None, "{snapshot:?}");
    let top = snapshot.top.clone().unwrap_or_else(|| panic!("the card has rows: {snapshot:?}"));
    eprintln!("top queries: {top:?}");
    let ours = top.iter().find(|row| row.query.contains("tablex_dash_top")).expect("the load's statement is listed");
    assert!(ours.calls >= 30.0 && ours.rows >= 1500.0 && ours.total_ms > 0.0 && ours.mean_ms > 0.0, "{ours:?}");
    assert!(top.len() <= 10 && top.iter().all(|row| !row.query.contains("tablex dashboard") && !row.query.contains('\n')), "{top:?}");
    assert!(rig.visual.debug_bounds("dashboard-top").is_some() && rig.visual.debug_bounds("dashboard-top-row-0").is_some());
    let _ = worker.run("DROP TABLE IF EXISTS tablex_dash_top");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_CLICKHOUSE_URI (a ClickHouse container)"]
fn live_clickhouse_the_rates_move_under_load(cx: &mut TestAppContext) {
    live_sql(
        cx,
        ConnectionKind::Clickhouse,
        CLICKHOUSE_DRIVER,
        "TABLEX_TEST_CLICKHOUSE_URI",
        &[
            "CREATE TABLE IF NOT EXISTS tablex_dash_load (id UInt32, v String) ENGINE = Memory",
            "INSERT INTO tablex_dash_load SELECT number, toString(number) FROM numbers(500)",
            "SELECT count() FROM tablex_dash_load WHERE id % 3 = 0",
        ],
        &[("qps", 0), ("rows_read", 0), ("rows_inserted", 0)],
    );
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REDIS_URI (a Redis container)"]
fn live_redis_the_rates_move_under_load(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_REDIS_URI") else {
        eprintln!("skipped: set TABLEX_TEST_REDIS_URI to a dedicated container URI");
        return;
    };
    let rig = nav_rig(cx, ConnectionKind::Redis, ("dbengine-redis", "abi-v2"), &uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    let mut rig = DbRig { app, visual, server: Default::default() };
    rig.open(&key);
    let first = rig.snapshot();
    assert_eq!(first.error, None, "{first:?}");
    assert_eq!(chart(&first, "clients").current.len(), 1);
    assert!(chart(&first, "clients").current[0].is_some_and(|clients| clients >= 1.0), "{first:?}");
    assert!(chart(&first, "memory").current[0].is_some_and(|bytes| bytes > 0.0));
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("up up enter");
    settle(rig.visual);
    // Load: SET and GET (some of them misses) on another connection, through the driver's commands path.
    let mut worker = crate::app::redis_session::DriverRedisSession(
        handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map(crate::app::accounts::DriverCatalog::of_session).unwrap_or_else(|error| panic!("a second connection: {error}")),
    );
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let running = stop.clone();
    let thread = std::thread::spawn(move || {
        let mut n = 0u64;
        while !running.load(std::sync::atomic::Ordering::Relaxed) {
            n += 1;
            for command in [format!("SET tablex:dash:{n} x"), format!("GET tablex:dash:{n}"), format!("GET tablex:dash:missing:{n}")] {
                let _ = worker.query("redis.command", crate::redis::command_payload(&command, true), 0);
            }
        }
        let _ = worker.query("redis.command", crate::redis::command_payload("FLUSHDB", true), 0);
    });
    let moved = live_wait_for(&mut rig, "commands per second and the hit ratio move", |snapshot| {
        chart(snapshot, "ops").current[0].is_some_and(|ops| ops > 0.0) && chart(snapshot, "hit_ratio").current[0].is_some_and(|ratio| ratio > 0.0 && ratio < 100.0)
    });
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    thread.join().unwrap();
    eprintln!("redis: {:?}", moved.charts.iter().map(|chart| (chart.id, chart.current.clone())).collect::<Vec<_>>());
    assert!(chart(&moved, "keys").current[0].is_some());
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MONGO_URI (a MongoDB container)"]
fn live_mongodb_the_rates_move_under_load(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_MONGO_URI") else {
        eprintln!("skipped: set TABLEX_TEST_MONGO_URI to a dedicated container URI");
        return;
    };
    let rig = nav_rig(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    let mut rig = DbRig { app, visual, server: Default::default() };
    // The real session: nothing injected.
    rig.open(&key);
    let first = rig.snapshot();
    assert_eq!(first.error, None, "{first:?}");
    assert!(chart(&first, "connections").current[0].is_some_and(|clients| clients >= 1.0), "{first:?}");
    assert!(chart(&first, "memory").current[0].is_some_and(|bytes| bytes > 0.0));
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("up up enter");
    settle(rig.visual);
    // Load: inserts and finds in a database of this process's own, on another connection, through the driver's commands path.
    let database = format!("tablex_dash_live_{}", std::process::id());
    let worker = handle.connect(&serde_json::json!({ "uri": uri }).to_string()).unwrap_or_else(|error| panic!("a second connection: {error}"));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let running = stop.clone();
    let thread = std::thread::spawn(move || {
        let run = |command: serde_json::Value, read_only: bool| {
            let runner = worker.query_runner().expect("a runner");
            let request = serde_json::json!({ "operation_id": runner.operation_id().0, "database": database, "command": command, "read_only": read_only });
            let _ = runner.mongo_command(&request.to_string());
        };
        let mut n = 0;
        while !running.load(std::sync::atomic::Ordering::Relaxed) {
            n += 1;
            run(serde_json::json!({ "insert": "load", "documents": [{ "_id": n, "v": n }] }), false);
            run(serde_json::json!({ "find": "load", "filter": { "v": { "$gte": 0 } }, "limit": 50 }), true);
        }
        run(serde_json::json!({ "dropDatabase": 1 }), false);
    });
    let moved = live_wait_for(&mut rig, "the operation rates move", |snapshot| {
        chart(snapshot, "ops_write").current[0].is_some_and(|inserts| inserts > 0.0) && chart(snapshot, "ops_read").current[0].is_some_and(|queries| queries > 0.0)
    });
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    thread.join().unwrap();
    eprintln!("mongodb: {:?}", moved.charts.iter().map(|chart| (chart.id, chart.current.clone())).collect::<Vec<_>>());
    assert!(chart(&moved, "ops").current[0].is_some_and(|commands| commands > 0.0));
    // Closing the tab ends its session.
    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    settle(rig.visual);
    assert!(rig.app.read_with(rig.visual, |this, _| this.dashboards.is_empty()));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (a SQL Server container)"]
fn live_sql_server_the_rates_move_under_load(cx: &mut TestAppContext) {
    live_sql(
        cx,
        ConnectionKind::Mssql,
        ("dbengine-mssql", ""),
        "TABLEX_TEST_MSSQL_URI",
        &[
            "IF OBJECT_ID('tablex_dash_load') IS NULL CREATE TABLE tablex_dash_load (id int IDENTITY PRIMARY KEY, v int)",
            "INSERT INTO tablex_dash_load (v) VALUES (1), (2), (3), (4), (5), (6), (7), (8)",
            "UPDATE tablex_dash_load SET v = v + 1 WHERE id % 3 = 0",
            "SELECT count(*) FROM tablex_dash_load",
            "DELETE FROM tablex_dash_load WHERE id % 5 = 0",
        ],
        &[("tps", 0), ("batch_requests", 0)],
    );
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI (an Oracle container)"]
fn live_oracle_the_rates_move_under_load(cx: &mut TestAppContext) {
    live_sql(
        cx,
        ConnectionKind::Oracle,
        ("dbengine-oracle", ""),
        "TABLEX_TEST_ORACLE_URI",
        &[
            "CREATE TABLE tablex_dash_load (id NUMBER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v NUMBER)",
            "INSERT INTO tablex_dash_load (v) SELECT level FROM dual CONNECT BY level <= 200",
            "UPDATE tablex_dash_load SET v = v + 1 WHERE MOD(id, 3) = 0",
            "SELECT COUNT(*) FROM tablex_dash_load",
            "DELETE FROM tablex_dash_load WHERE MOD(id, 5) = 0",
            "COMMIT",
        ],
        &[("tps", 0), ("executions", 0), ("redo", 0)],
    );
}

/// A login that may connect and nothing else: the dashboard says in one line what to grant.
fn live_denied(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str, grant: &str) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to the URI of a login that can connect and has no privileges");
        return;
    };
    let rig = nav_rig(cx, kind, driver, &uri);
    let SqlRig { app, visual, key, .. } = rig;
    let mut rig = DbRig { app, visual, server: Default::default() };
    rig.open(&key);
    let snapshot = rig.snapshot();
    eprintln!("{env}: {:?}", snapshot.error);
    assert!(snapshot.error.as_deref().is_some_and(|error| error.contains(grant) && !error.contains('\n')), "{snapshot:?}");
    assert!(rig.visual.debug_bounds("dashboard-error").is_some(), "the line is drawn");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_LIMITED_URI (a SQL Server login with no VIEW SERVER STATE)"]
fn live_sql_server_a_login_without_view_server_state_gets_one_line(cx: &mut TestAppContext) {
    live_denied(cx, ConnectionKind::Mssql, ("dbengine-mssql", ""), "TABLEX_TEST_MSSQL_LIMITED_URI", "grant it VIEW SERVER STATE");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_ORACLE_LIMITED_URI (an Oracle account with CREATE SESSION only)"]
fn live_oracle_an_account_without_the_v_views_gets_one_line(cx: &mut TestAppContext) {
    live_denied(cx, ConnectionKind::Oracle, ("dbengine-oracle", ""), "TABLEX_TEST_ORACLE_LIMITED_URI", "SELECT_CATALOG_ROLE");
}

// ---- live replication (ignored: they need a replicated setup of containers, see `TABLEX_TEST_REPL_*`) -----------------------------
//
// One test per side of each setup: the real dashboard on the server's own second session, its Replication section read by the real
// statements and commands, and what it says checked. The section is printed (never the URI) so a run is its own record.

fn live_replication(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str, expect: &str, check: impl Fn(&crate::app::dashboard::Status) -> bool) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to one side of a replicated setup of containers");
        return;
    };
    let rig = nav_rig(cx, kind, driver, &uri);
    let SqlRig { app, visual, key, .. } = rig;
    let mut rig = DbRig { app, visual, server: Default::default() };
    rig.open(&key);
    rig.click("dashboard-interval");
    rig.visual.simulate_keystrokes("up up enter");
    settle(rig.visual);
    assert_eq!(rig.snapshot().interval, 1);
    let shown = live_wait_for(&mut rig, expect, |snapshot| matches!(&snapshot.replication, Replication::Status(status) if check(status)));
    eprintln!("{env}: {:#?}", shown.replication);
    assert!(has(&mut rig, "dashboard-replication") && has(&mut rig, "dashboard-replication-table-0"));
    assert_eq!(shown.error, None);
}

fn live_table<'a>(status: &'a crate::app::dashboard::Status, title: &str) -> Option<&'a crate::app::dashboard::Table> {
    status.tables.iter().find(|table| table.title == title)
}

fn live_cell<'a>(table: &'a crate::app::dashboard::Table, row: usize, head: &str) -> Option<&'a str> {
    let column = table.head.iter().position(|name| name == head)?;
    table.rows.get(row)?.get(column).map(|cell| cell.text.as_str())
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_PG_PRIMARY_URI (the primary of a PostgreSQL streaming setup with a slot)"]
fn live_replication_postgres_primary(cx: &mut TestAppContext) {
    // With `TABLEX_TEST_REPL_EXPECT_DOWN` set the standby has been stopped: no standby is connected, and its slot is not active.
    let down = std::env::var("TABLEX_TEST_REPL_EXPECT_DOWN").is_ok();
    live_replication(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_REPL_PG_PRIMARY_URI", "a streaming standby and its slot", move |status| {
        let Some(slots) = live_table(status, "Replication slots") else { return false };
        if down {
            return live_table(status, "Connected standbys").is_none() && live_cell(slots, 0, "Active") == Some("No") && status.level >= Level::Warn;
        }
        let Some(standbys) = live_table(status, "Connected standbys") else { return false };
        status.summary.starts_with("Primary") && live_cell(standbys, 0, "State") == Some("streaming") && live_cell(slots, 0, "Active") == Some("Yes") && live_cell(slots, 0, "Slot").is_some()
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_PG_STANDBY_URI (the hot standby of a PostgreSQL streaming setup)"]
fn live_replication_postgres_standby(cx: &mut TestAppContext) {
    live_replication(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_REPL_PG_STANDBY_URI", "the WAL receiver of a standby", |status| {
        let Some(receiver) = live_table(status, "WAL receiver") else { return false };
        status.summary.starts_with("Standby of") && live_cell(receiver, 0, "State") == Some("streaming") && status.lag.is_some()
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_MYSQL_SOURCE_URI (the source of a MySQL GTID setup, report_host set on the replica)"]
fn live_replication_mysql_source(cx: &mut TestAppContext) {
    live_replication(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_REPL_MYSQL_SOURCE_URI", "a connected replica and the GTID position", |status| {
        live_table(status, "Connected replicas").is_some_and(|replicas| !replicas.rows.is_empty()) && status.notes.iter().any(|note| note.starts_with("GTID position:"))
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_MYSQL_REPLICA_URI (the replica of a MySQL GTID setup)"]
fn live_replication_mysql_replica(cx: &mut TestAppContext) {
    // With `TABLEX_TEST_REPL_EXPECT_DOWN` set the SQL thread has been stopped: critical, and no number of seconds behind.
    let down = std::env::var("TABLEX_TEST_REPL_EXPECT_DOWN").is_ok();
    live_replication(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_REPL_MYSQL_REPLICA_URI", "both threads running and no lag", move |status| {
        let Some(channels) = live_table(status, "Replication connections") else { return false };
        if down {
            return live_cell(channels, 0, "SQL thread") == Some("No") && status.level == Level::Crit && status.lag.is_none();
        }
        live_cell(channels, 0, "I/O thread") == Some("Yes") && live_cell(channels, 0, "SQL thread") == Some("Yes") && status.lag.is_some() && live_cell(channels, 0, "GTID").is_some_and(|gtid| gtid.contains(':'))
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_MARIADB_SOURCE_URI (the primary of a MariaDB replication setup)"]
fn live_replication_mariadb_source(cx: &mut TestAppContext) {
    live_replication(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), "TABLEX_TEST_REPL_MARIADB_SOURCE_URI", "a connected replica and the GTID position", |status| {
        live_table(status, "Connected replicas").is_some_and(|replicas| !replicas.rows.is_empty()) && status.notes.iter().any(|note| note.starts_with("GTID position:"))
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_MARIADB_REPLICA_URI (the replica of a MariaDB replication setup)"]
fn live_replication_mariadb_replica(cx: &mut TestAppContext) {
    live_replication(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), "TABLEX_TEST_REPL_MARIADB_REPLICA_URI", "both threads running and no lag", |status| {
        let Some(channels) = live_table(status, "Replication connections") else { return false };
        live_cell(channels, 0, "I/O thread") == Some("Yes") && live_cell(channels, 0, "SQL thread") == Some("Yes") && status.lag.is_some() && live_cell(channels, 0, "GTID").is_some()
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_REDIS_MASTER_URI (the master of a Redis or Valkey pair)"]
fn live_replication_redis_master(cx: &mut TestAppContext) {
    live_replication(cx, ConnectionKind::Redis, ("dbengine-redis", "abi-v2"), "TABLEX_TEST_REPL_REDIS_MASTER_URI", "an online replica", |status| {
        live_table(status, "Connected replicas").is_some_and(|replicas| live_cell(replicas, 0, "State") == Some("online")) && status.lag.is_some()
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_REDIS_REPLICA_URI (the replica of a Redis or Valkey pair)"]
fn live_replication_redis_replica(cx: &mut TestAppContext) {
    live_replication(cx, ConnectionKind::Redis, ("dbengine-redis", "abi-v2"), "TABLEX_TEST_REPL_REDIS_REPLICA_URI", "the link to its master up", |status| {
        live_table(status, "Master").is_some_and(|master| live_cell(master, 0, "Link") == Some("Up"))
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_VALKEY_MASTER_URI (the master of a Valkey pair)"]
fn live_replication_valkey_master(cx: &mut TestAppContext) {
    live_replication(cx, ConnectionKind::Redis, ("dbengine-redis", "abi-v2"), "TABLEX_TEST_REPL_VALKEY_MASTER_URI", "an online replica", |status| {
        live_table(status, "Connected replicas").is_some_and(|replicas| live_cell(replicas, 0, "State") == Some("online")) && status.lag.is_some()
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_VALKEY_REPLICA_URI (the replica of a Valkey pair)"]
fn live_replication_valkey_replica(cx: &mut TestAppContext) {
    live_replication(cx, ConnectionKind::Redis, ("dbengine-redis", "abi-v2"), "TABLEX_TEST_REPL_VALKEY_REPLICA_URI", "the link to its master up", |status| {
        live_table(status, "Master").is_some_and(|master| live_cell(master, 0, "Link") == Some("Up"))
    });
}

/// The replica set of three members (`directConnection` to the primary). With `TABLEX_TEST_REPL_EXPECT_DOWN` set, one member has been
/// stopped: it must show as down and critical, with a lag that is a number.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_REPL_MONGO_URI (a MongoDB replica set of three members, directConnection to one)"]
fn live_replication_mongodb_replica_set(cx: &mut TestAppContext) {
    let down = std::env::var("TABLEX_TEST_REPL_EXPECT_DOWN").is_ok();
    live_replication(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), "TABLEX_TEST_REPL_MONGO_URI", "three members and the oplog", move |status| {
        let (Some(members), Some(oplog)) = (live_table(status, "Members"), live_table(status, "Oplog")) else { return false };
        let states: Vec<_> = (0..members.rows.len()).filter_map(|row| live_cell(members, row, "State")).collect();
        let healthy = members.rows.iter().filter(|row| row[2].level == Level::Normal).count();
        members.rows.len() == 3
            && states.iter().filter(|state| **state == "PRIMARY").count() == 1
            && live_cell(oplog, 0, "Maximum").is_some_and(|max| max.ends_with("GB") || max.ends_with("MB"))
            && if down { healthy == 2 && status.level == Level::Crit && status.lag.is_some_and(|lag| lag > 0.0) } else { healthy == 3 && states.iter().filter(|state| **state == "SECONDARY").count() == 2 }
    });
}
