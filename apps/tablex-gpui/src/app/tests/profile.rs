// Column Profile: the real tab, opened from the real navigator menu, the command palette and the grid header menu.
//
// * The SQLite tests run the REAL SQLite driver behind a real second session, and the numbers are checked against hand-written
//   queries (and arithmetic) on the same file.
// * The fixture tests use the PostgreSQL fixture tree with a scripted server (a fake session that describes the columns, answers each
//   statement by what it asks, and logs every call): the sample and Profile all rows, Cancel, a failing column, the histogram, Copy.
// The statements themselves are proved per dialect in `profile::sql` (and on real servers in the `#[ignore]` live tests).

use crate::app::command_palette::StaticAction;
use crate::app::data_transfer::Namespace;
use crate::app::find_data::run::{FindSession, SearchFail};
use crate::app::find_data::InjectedFind;
use crate::app::structure_edit::apply::ApplyControl;
use engine_driver_api::sql::TableColumn;

type PfRows = Vec<Vec<Option<String>>>;

fn pf_cells(values: &[&str]) -> PfRows {
    vec![values.iter().map(|value| Some((*value).to_owned())).collect()]
}

/// What the scripted server is and has been asked.
struct PfServer {
    columns: Vec<TableColumn>,
    /// The rows the capped count of the probe says.
    probe: u64,
    /// The catalog's estimate.
    estimate: &'static str,
    log: Vec<String>,
    opened: usize,
    closed: usize,
    /// A statement with this word fails with this message.
    fail: Vec<(&'static str, String)>,
    /// A statement with this word waits until it is cancelled.
    hold: Option<&'static str>,
    /// A held statement was cancelled.
    cancelled: bool,
}

type PfState = std::sync::Arc<std::sync::Mutex<PfServer>>;

struct PfSession(PfState);

fn pf_column(name: &str, data_type: &str) -> TableColumn {
    TableColumn { name: name.into(), data_type: data_type.into(), nullable: true, ..TableColumn::default() }
}

impl FindSession for PfSession {
    fn tables(&mut self) -> Result<Vec<String>, String> {
        Ok(vec!["orders".into()])
    }

    fn columns(&mut self, _table: &str) -> Result<Option<Vec<TableColumn>>, String> {
        Ok(Some(self.0.lock().unwrap().columns.clone()))
    }

    fn search(&mut self, _table: &str, sql: &str, control: &ApplyControl, _timeout: std::time::Duration) -> Result<PfRows, SearchFail> {
        let hold = {
            let mut state = self.0.lock().unwrap();
            state.log.push(sql.to_owned());
            state.hold.filter(|word| sql.contains(word))
        };
        if hold.is_some() {
            let started = std::time::Instant::now();
            while !control.is_cancelled() && started.elapsed() < std::time::Duration::from_secs(20) {
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
            self.0.lock().unwrap().cancelled = control.is_cancelled();
            return Err(SearchFail::Cancelled);
        }
        let state = self.0.lock().unwrap();
        if let Some((_, message)) = state.fail.iter().find(|(word, _)| sql.contains(word)) {
            return Err(SearchFail::Failed(message.clone()));
        }
        Ok(if sql.contains("tx_one") {
            pf_cells(&[&state.probe.to_string()])
        } else if sql.contains("reltuples") {
            pf_cells(&[state.estimate])
        } else if sql.contains("MIN(tx_e)") {
            pf_cells(&["1", "10"])
        } else if sql.contains("tx_b") {
            vec![vec![Some("0".into()), Some("4".into())], vec![Some("9".into()), Some("6".into())]]
        } else if sql.contains("tx_count") {
            vec![vec![Some("paid".into()), Some("7".into())], vec![Some("open".into()), Some("3".into())]]
        } else if sql.contains("OFFSET") {
            pf_cells(&["5"])
        } else if sql.contains("MIN(\"qty\")") {
            pf_cells(&["10", "9", "4", "1", "10", "5.5"])
        } else if sql.contains("char_length") {
            pf_cells(&["10", "10", "2", "open", "paid", "4", "4", "4"])
        } else if sql.contains("TABLESAMPLE SYSTEM") && sql.starts_with("SELECT 1 FROM") {
            pf_cells(&["1"])
        } else {
            pf_cells(&["10", "0"])
        })
    }
}

impl Drop for PfSession {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
}

fn pf_server(probe: u64) -> PfState {
    std::sync::Arc::new(std::sync::Mutex::new(PfServer {
        columns: vec![pf_column("qty", "integer"), pf_column("status", "text"), pf_column("payload", "bytea")],
        probe,
        estimate: "12000000",
        log: Vec::new(),
        opened: 0,
        closed: 0,
        fail: Vec::new(),
        hold: None,
        cancelled: false,
    }))
}

struct PfRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    server: PfState,
}

/// The PostgreSQL fixture with the scripted server wired in (as the sessions the profile opens).
fn pf_rig(cx: &mut TestAppContext, probe: u64) -> PfRig<'_> {
    let (app, visual, _, _) = oa_pg(cx);
    let server = pf_server(probe);
    let wired = server.clone();
    app.update(visual, |this, _| {
        this.find_data_injected = Some(std::sync::Arc::new(move |_: &Namespace| -> Result<Box<dyn FindSession>, String> {
            wired.lock().unwrap().opened += 1;
            Ok(Box::new(PfSession(wired.clone())))
        }) as std::sync::Arc<InjectedFind>);
    });
    PfRig { app, visual, server }
}

impl PfRig<'_> {
    fn view(&mut self) -> gpui::Entity<crate::app::profile::ProfileView> {
        self.app.read_with(self.visual, |this, _| {
            let active = this.workspace.active_tab().expect("a tab is open").id;
            this.profiles.get(&active).cloned().expect("a Profile tab is open")
        })
    }

    fn snapshot(&mut self) -> crate::app::profile::Snapshot {
        let view = self.view();
        view.read_with(self.visual, |view, _| view.snapshot())
    }

    fn open(&mut self) {
        oa_menu_on(&self.app, self.visual, &oa_pg_object("orders"), "object-menu-profile");
        self.wait_finished();
    }

    fn wait_finished(&mut self) {
        let view = self.view();
        wait_until(self.visual, "the profile to end", |visual| view.read_with(visual, |view, _| !view.snapshot().reading));
        wait_until(self.visual, "the histogram of the selected column", |visual| view.read_with(visual, |view, _| pf_chart_settled(&view.snapshot())));
        settle(self.visual);
    }

    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    fn statements(&self) -> Vec<String> {
        self.server.lock().unwrap().log.clone()
    }
}

/// The selected column has its histogram, or has none to wait for.
fn pf_chart_settled(snapshot: &crate::app::profile::Snapshot) -> bool {
    let wants = snapshot.selected.and_then(|at| snapshot.columns.get(at)).and_then(|(_, profile)| profile.as_ref()).is_some_and(|profile| profile.has_histogram());
    !wants || snapshot.histogram.is_some() || snapshot.chart_failed.is_some()
}

fn pf_profile(snapshot: &crate::app::profile::Snapshot, name: &str) -> crate::app::profile::model::ColumnProfile {
    snapshot.columns.iter().find(|(column, _)| column == name).and_then(|(_, profile)| profile.clone()).unwrap_or_else(|| panic!("{name} is profiled"))
}

// ---- offering it -----------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_table_menu_and_the_palette_open_a_profile_tab_that_fills_in_column_by_column(cx: &mut TestAppContext) {
    let mut rig = pf_rig(cx, 10);
    // Offered on a table and a view, not on a schema (or a MongoDB collection's connection).
    assert!(rig.app.read_with(rig.visual, |this, _| {
        this.object_menu_items(&oa_pg_object("orders")).contains(&crate::app::object_actions::ObjectMenuItem::ProfileTable)
            && !this.object_menu_items(&NavigatorNodeId::Schema { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() }).contains(&crate::app::object_actions::ObjectMenuItem::ProfileTable)
            && this.profile_target_of(&NavigatorNodeId::Object { connection: crate::ui_fixture::MONGO_ID.into(), database: "sample".into(), schema: String::new(), object: "events".into() }).is_none()
    }));
    rig.open();
    let (kind, connection, title, table) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.connection_id.clone(), tab.title.clone(), tab.collection.clone())
    });
    assert_eq!((kind, connection.as_str(), title.as_str(), table.as_str()), (TabKind::Profile, OA_PG, "Profile · orders", "orders"));
    for selector in ["profile-view", "profile-scope", "profile-header", "profile-row-0", "profile-row-1", "profile-row-2", "profile-detail", "profile-copy-markdown", "profile-copy-csv", "profile-refresh"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(rig.visual.debug_bounds("profile-all-rows").is_none(), "a table that is read whole has no sample to widen");
    assert!(rig.visual.debug_bounds("profile-cancel").is_none(), "nothing to cancel once it is done");
    // The scope is above the list, the rows are one under another, the detail pane is under them.
    let top = |rig: &mut PfRig<'_>, selector: &'static str| rig.visual.debug_bounds(selector).unwrap().origin.y.as_f32();
    assert!(top(&mut rig, "profile-scope") < top(&mut rig, "profile-header") && top(&mut rig, "profile-header") < top(&mut rig, "profile-row-0"));
    assert!(top(&mut rig, "profile-row-0") < top(&mut rig, "profile-row-1") && top(&mut rig, "profile-row-2") < top(&mut rig, "profile-detail"));
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.scope_text.as_deref(), Some("All 10 rows"));
    assert_eq!(snapshot.columns.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["qty", "status", "payload"]);
    let qty = pf_profile(&snapshot, "qty");
    assert_eq!((qty.rows, qty.nulls(), qty.distinct, qty.min.as_deref(), qty.max.as_deref(), qty.avg.as_deref(), qty.median.as_deref()), (10, 1, Some(4), Some("1"), Some("10"), Some("5.5"), Some("5")));
    assert_eq!(qty.top, [("paid".to_owned(), 7), ("open".to_owned(), 3)]);
    let status = pf_profile(&snapshot, "status");
    assert_eq!(status.length_text().as_deref(), Some("4 / 4 / 4"));
    assert_eq!(pf_profile(&snapshot, "payload").nulls(), 10, "bytes have the counts only");
    // The first column is selected and its numbers are in the detail pane.
    assert_eq!(snapshot.selected, Some(0));
    for selector in ["profile-stat-type", "profile-stat-rows", "profile-stat-nulls", "profile-stat-distinct", "profile-stat-min", "profile-stat-max", "profile-stat-average", "profile-stat-median", "profile-top", "profile-top-0", "profile-top-1"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // One session of its own, let go of; every statement a read.
    let server = rig.server.clone();
    wait_until(rig.visual, "the sessions to close", |_| server.lock().unwrap().closed == 2);
    {
        let state = rig.server.lock().unwrap();
        assert_eq!((state.opened, state.closed), (2, 2), "the profile's session and the histogram's");
        assert!(state.log.iter().all(|sql| sql.starts_with("SELECT ")), "{:?}", state.log);
        assert!(state.log.iter().all(|sql| !sql.contains("TABLESAMPLE")), "a table of 10 rows is read whole");
    }
    // The palette command: the table selected in the navigator.
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::Profile).map(|tab| tab.id).collect::<Vec<_>>().into_iter().for_each(|id| this.close_tab(id, cx));
        this.navigator.select(oa_pg_object("orders"));
    });
    assert!(rig.app.read_with(rig.visual, |this, _| this.profiles.is_empty()), "closing the tab drops its view");
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::ProfileTable.run(this, window, cx)));
    rig.wait_finished();
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().kind), TabKind::Profile);
    assert_eq!(rig.snapshot().columns.len(), 3);
    // Nothing selected and no data tab: the palette says what to do.
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tabs().iter().map(|tab| tab.id).collect::<Vec<_>>().into_iter().for_each(|id| this.close_tab(id, cx));
        this.navigator.select(NavigatorNodeId::Connection { connection: OA_PG.into() });
    });
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::ProfileTable.run(this, window, cx)));
    settle(rig.visual);
    assert!(rig.app.read_with(rig.visual, |this, _| this.profiles.is_empty() && this.sidebar.notice.as_deref() == Some("Select a table or view in the navigator first.")));
}

// ---- a sample, and all the rows --------------------------------------------------------------------------------------------

#[gpui::test]
fn a_big_table_is_profiled_on_a_sample_and_profile_all_rows_reads_everything(cx: &mut TestAppContext) {
    let mut rig = pf_rig(cx, 1_000_001);
    rig.open();
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.scope_text.as_deref(), Some("Sample of 100,000 rows (the table has about 12,000,000)"));
    let scope = snapshot.scope.clone().expect("the scope is known");
    assert_eq!((scope.sample, scope.percent, scope.estimate, scope.total, scope.approximate), (Some(100_000), Some(1.0), Some(12_000_000), None, false));
    let sampled = rig.statements();
    // The server's catalog was asked for the size, the count was capped, and every column read the same page sample.
    assert!(sampled.iter().any(|sql| sql.contains("reltuples")), "{sampled:?}");
    assert!(sampled.iter().any(|sql| sql.contains("LIMIT 1000001")), "the probe stops one row past the threshold");
    assert!(sampled.iter().any(|sql| sql.contains("TABLESAMPLE SYSTEM (1.0000) REPEATABLE (1) LIMIT 100000")), "{sampled:?}");
    assert!(sampled.iter().filter(|sql| sql.contains("FROM (SELECT ") && !sql.contains("tx_one")).all(|sql| sql.contains("LIMIT 100000) AS s")), "no statement reads the table whole");
    assert!(rig.visual.debug_bounds("profile-all-rows").is_some(), "Profile all rows is offered");
    // The banner is in the warning colour of the sample, and the button asks for everything.
    let before = sampled.len();
    rig.click("profile-all-rows");
    rig.wait_finished();
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.scope_text.as_deref(), Some("All rows (more than 1,000,000); distinct counts may be approximate"));
    assert!(rig.visual.debug_bounds("profile-all-rows").is_none(), "everything is read: nothing to widen");
    let all = rig.statements()[before..].to_vec();
    assert!(!all.is_empty());
    assert!(all.iter().all(|sql| !sql.contains("TABLESAMPLE") && !sql.contains("LIMIT 100000)")), "{all:?}");
    assert!(all.iter().filter(|sql| sql.contains("COUNT(DISTINCT")).count() >= 1, "PostgreSQL stays exact");
    assert_eq!(snapshot.columns.iter().filter(|(_, profile)| profile.is_some()).count(), 3);
    // Refresh reads it again, with the same scope as the last run.
    let before = rig.statements().len();
    rig.click("profile-refresh");
    rig.wait_finished();
    assert!(rig.statements()[before..].iter().all(|sql| !sql.contains("TABLESAMPLE")), "refresh keeps reading all rows");
}

// ---- cancelling and failing ----------------------------------------------------------------------------------------------------

#[gpui::test]
fn cancel_stops_the_statement_in_flight_and_what_was_read_stays(cx: &mut TestAppContext) {
    let mut rig = pf_rig(cx, 10);
    rig.server.lock().unwrap().hold = Some("char_length");
    oa_menu_on(&rig.app, rig.visual, &oa_pg_object("orders"), "object-menu-profile");
    let view = rig.view();
    wait_until(rig.visual, "qty to be read and status to be waited on", |visual| {
        view.read_with(visual, |view, _| view.snapshot().columns.iter().any(|(name, profile)| name == "qty" && profile.is_some()))
    });
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("profile-cancel").is_some(), "Cancel is offered while it reads");
    assert!(rig.visual.debug_bounds("profile-refresh").is_some());
    let snapshot = rig.snapshot();
    assert!(snapshot.reading);
    assert_eq!(snapshot.columns.iter().map(|(_, profile)| profile.is_some()).collect::<Vec<_>>(), [true, false, false], "the columns stream in; the rest wait");
    rig.click("profile-cancel");
    let snapshot = rig.snapshot();
    assert!(snapshot.cancelled && !snapshot.reading);
    // The statement that was in flight is cancelled through its control, and the session goes.
    let server = rig.server.clone();
    wait_until(rig.visual, "the held statement to be cancelled and its session to close", |_| {
        let state = server.lock().unwrap();
        state.cancelled && state.closed >= 1
    });
    settle(rig.visual);
    let snapshot = rig.snapshot();
    assert!(snapshot.columns[0].1.is_some() && snapshot.columns[1].1.is_none(), "{:?}", snapshot.columns.iter().map(|(name, profile)| (name.clone(), profile.is_some())).collect::<Vec<_>>());
    assert!(rig.visual.debug_bounds("profile-cancel").is_none());
    // Copy still works on what was read; Refresh starts again.
    rig.server.lock().unwrap().hold = None;
    rig.click("profile-refresh");
    rig.wait_finished();
    assert_eq!(rig.snapshot().columns.iter().filter(|(_, profile)| profile.is_some()).count(), 3);
}

#[gpui::test]
fn a_column_that_fails_says_why_and_the_others_are_read(cx: &mut TestAppContext) {
    let mut rig = pf_rig(cx, 10);
    rig.server.lock().unwrap().fail = vec![("MIN(\"qty\")", "permission denied for column qty".to_owned())];
    rig.open();
    let snapshot = rig.snapshot();
    assert_eq!(pf_profile(&snapshot, "qty").error.as_deref(), Some("permission denied for column qty"));
    assert_eq!(pf_profile(&snapshot, "status").error, None);
    assert_eq!(pf_profile(&snapshot, "status").rows, 10);
    // The selected column's error is shown in the detail pane.
    assert!(rig.visual.debug_bounds("profile-error").is_some());
    // A table that cannot be read at all is one message instead of the list.
    rig.server.lock().unwrap().fail = vec![("tx_one", "permission denied for table orders".to_owned())];
    rig.click("profile-refresh");
    rig.wait_finished();
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.failed.as_deref(), Some("permission denied for table orders"));
    assert!(rig.visual.debug_bounds("profile-failed").is_some());
}

// ---- a column's histogram and the copy ----------------------------------------------------------------------------------------------------

#[gpui::test]
fn selecting_a_column_reads_its_histogram_once_and_copy_puts_the_report_on_the_clipboard(cx: &mut TestAppContext) {
    let mut rig = pf_rig(cx, 10);
    rig.open();
    // qty (selected by default) is a number: its histogram was read, in two statements, on the same read.
    let view = rig.view();
    wait_until(rig.visual, "the histogram", |visual| view.read_with(visual, |view, _| view.snapshot().histogram.is_some()));
    settle(rig.visual);
    assert_eq!(rig.snapshot().histogram, Some(vec![4, 0, 0, 0, 0, 0, 0, 0, 0, 6]));
    assert!(rig.visual.debug_bounds("profile-histogram").is_some());
    let histogram_statements = |rig: &PfRig<'_>| rig.statements().iter().filter(|sql| sql.contains("tx_e")).count();
    assert_eq!(histogram_statements(&rig), 2, "the bounds, then the buckets");
    // A text column lists its values and has no histogram; going back to qty reads nothing new.
    rig.click("profile-row-1");
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.selected, snapshot.histogram), (Some(1), None));
    assert!(rig.visual.debug_bounds("profile-histogram").is_none() && rig.visual.debug_bounds("profile-top").is_some());
    assert!(rig.visual.debug_bounds("profile-stat-length").is_some(), "a text column has lengths");
    rig.click("profile-row-0");
    assert_eq!(rig.snapshot().histogram.map(|counts| counts.len()), Some(10));
    assert_eq!(histogram_statements(&rig), 2, "the histogram is kept");
    // The keyboard moves the selection like the mouse does.
    rig.visual.simulate_keystrokes("down");
    assert_eq!(rig.snapshot().selected, Some(1));
    // Copy as Markdown and as CSV.
    rig.click("profile-copy-markdown");
    let markdown = rig.visual.update(|_, cx| cx.read_from_clipboard()).and_then(|item| item.text()).expect("the clipboard has text");
    assert!(markdown.starts_with("# Profile of orders\n\nAll 10 rows\n\n| Column | Type | Rows | NULL | NULL % | Distinct | Min | Max | Average | Median |"), "{markdown}");
    assert!(markdown.contains("| qty | integer | 10 | 1 | 10.0 | 4 | 1 | 10 | 5.5 | 5 |  | paid (7); open (3) |"), "{markdown}");
    assert_eq!(rig.snapshot().notice.as_deref(), Some("Copied the profile as Markdown."));
    rig.click("profile-copy-csv");
    let csv = rig.visual.update(|_, cx| cx.read_from_clipboard()).and_then(|item| item.text()).expect("the clipboard has text");
    let lines: Vec<&str> = csv.split("\r\n").collect();
    assert_eq!(lines[0], "Column,Type,Rows,NULL,NULL %,Distinct,Min,Max,Average,Median,Length (min / avg / max),Top values");
    assert_eq!(lines[1], "qty,integer,10,1,10.0,4,1,10,5.5,5,,paid (7); open (3)");
    assert_eq!(lines[2], "status,text,10,0,0.0,2,open,paid,,,4 / 4 / 4,paid (7); open (3)");
}

// ---- the real SQLite driver ---------------------------------------------------------------------------------------------------------------

const PROFILE_SEED: &str = "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT, age INTEGER, born DATE, flag BOOLEAN, raw BLOB); \
     INSERT INTO people(name, age, born, flag, raw) VALUES \
       ('Ann', 30, '2020-01-01', 1, x'01'), ('Bob', 25, '2020-01-03', 0, NULL), ('Cy', NULL, '2020-01-05', 1, NULL), \
       ('Ann', 41, NULL, 1, NULL), ('Dee', 30, '2020-01-07', NULL, NULL); \
     CREATE VIEW grown AS SELECT name, age FROM people WHERE age > 26;";

fn profile_view_of(rig: &SqlRig<'_>) -> gpui::Entity<crate::app::profile::ProfileView> {
    rig.app.read_with(&*rig.visual, |this, _| {
        let active = this.workspace.active_tab().expect("a tab is open").id;
        this.profiles.get(&active).cloned().expect("a Profile tab is open")
    })
}

fn profile_wait(rig: &mut SqlRig<'_>) -> crate::app::profile::Snapshot {
    let view = profile_view_of(rig);
    wait_until(rig.visual, "the profile to end", |visual| view.read_with(visual, |view, _| !view.snapshot().reading));
    // The histogram of the selected column, when it has one.
    wait_until(rig.visual, "the histogram", |visual| view.read_with(visual, |view, _| pf_chart_settled(&view.snapshot())));
    settle(rig.visual);
    view.read_with(&*rig.visual, |view, _| view.snapshot())
}

#[gpui::test]
fn the_real_sqlite_driver_gives_the_numbers_a_hand_written_query_gives(cx: &mut TestAppContext) {
    let db = SqliteDb::new(PROFILE_SEED);
    let mut rig = oa_rig(cx, &db);
    let people = oa_table(&rig, "people");
    oa_menu(&mut rig, &people, "object-menu-profile");
    let snapshot = profile_wait(&mut rig);
    assert_eq!(snapshot.failed, None);
    assert_eq!(snapshot.scope_text.as_deref(), Some("All 5 rows"));
    assert_eq!(snapshot.columns.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["id", "name", "age", "born", "flag", "raw"]);
    // Hand-written: the counts, extremes and average of each column on the same file.
    let sql = |statement: &str| db.sql(statement);
    let id = pf_profile(&snapshot, "id");
    assert_eq!((id.rows, id.non_null, id.distinct, id.min.as_deref(), id.max.as_deref(), id.avg.as_deref(), id.median.as_deref()), (5, 5, Some(5), Some("1"), Some("5"), Some("3"), Some("3")));
    let age = pf_profile(&snapshot, "age");
    assert_eq!((age.rows, age.nulls(), age.distinct), (5, 1, Some(3)));
    assert_eq!(sql("SELECT count(*), count(age), count(DISTINCT age), min(age), max(age), avg(age) FROM people"), "5|4|3|25|41|31.5");
    assert_eq!((age.min.as_deref(), age.max.as_deref(), age.avg.as_deref()), (Some("25"), Some("41"), Some("31.5")));
    assert_eq!(sql("SELECT age FROM people WHERE age IS NOT NULL ORDER BY age LIMIT 1 OFFSET 1"), "30");
    assert_eq!(age.median.as_deref(), Some("30"), "the lower middle of 25, 30, 30, 41");
    let name = pf_profile(&snapshot, "name");
    assert_eq!((name.distinct, name.min.as_deref(), name.max.as_deref()), (Some(4), Some("Ann"), Some("Dee")));
    assert_eq!(name.length_text().as_deref(), Some("2 / 2.8 / 3"));
    assert_eq!(sql("SELECT min(length(name)), avg(length(name)), max(length(name)) FROM people"), "2|2.8|3");
    assert_eq!(name.top.first(), Some(&("Ann".to_owned(), 2)), "the most frequent value first, then by value");
    assert_eq!(name.top.iter().map(|(value, _)| value.as_str()).collect::<Vec<_>>(), ["Ann", "Bob", "Cy", "Dee"]);
    let born = pf_profile(&snapshot, "born");
    assert_eq!((born.nulls(), born.min.as_deref(), born.max.as_deref(), born.median.as_deref()), (1, Some("2020-01-01"), Some("2020-01-07"), Some("2020-01-03")));
    assert_eq!(born.avg.as_deref(), Some("2020-01-04"), "the average of four dates is a date");
    let flag = pf_profile(&snapshot, "flag");
    assert_eq!((flag.nulls(), flag.distinct, flag.min, flag.top.clone()), (1, Some(2), None, vec![("1".to_owned(), 3), ("0".to_owned(), 1)]));
    let raw = pf_profile(&snapshot, "raw");
    assert_eq!((raw.rows, raw.nulls(), raw.distinct, raw.top.len()), (5, 4, None, 0), "bytes have the counts only");
    // The first column is selected: id is a number, so its histogram is there too (one bar per integer, five of them).
    assert_eq!(snapshot.histogram, Some(vec![1, 1, 1, 1, 1]));
    // Selecting the age column reads its histogram: 25 to 41 is 17 integers, one bar each.
    oa_click(rig.visual, "profile-row-2");
    let snapshot = profile_wait(&mut rig);
    let bars = snapshot.histogram.expect("age has a histogram");
    assert_eq!(bars.len(), 17);
    assert_eq!((bars[0], bars[5], bars[16], bars.iter().sum::<u64>()), (1, 2, 1, 4), "25 once, 30 twice, 41 once");
    // And the date column's: 20 bars over the six days, the last day in the last bar.
    oa_click(rig.visual, "profile-row-3");
    let snapshot = profile_wait(&mut rig);
    let bars = snapshot.histogram.expect("born has a histogram");
    assert_eq!((bars.len(), bars[0], bars[6], bars[13], bars[19], bars.iter().sum::<u64>()), (20, 1, 1, 1, 1, 4));
    // The table was only read.
    assert_eq!(sql("SELECT count(*) FROM people"), "5");
}

#[gpui::test]
fn a_view_is_profiled_too_and_the_grid_header_menu_profiles_one_column(cx: &mut TestAppContext) {
    let db = SqliteDb::new(PROFILE_SEED);
    let mut rig = oa_rig(cx, &db);
    // A view row offers it.
    let grown = oa_table(&rig, "grown");
    assert!(rig.app.read_with(rig.visual, |this, _| this.object_menu_items(&grown).contains(&crate::app::object_actions::ObjectMenuItem::ProfileTable)));
    oa_menu(&mut rig, &grown, "object-menu-profile");
    let snapshot = profile_wait(&mut rig);
    assert_eq!(snapshot.columns.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["name", "age"]);
    assert_eq!(pf_profile(&snapshot, "age").rows, 3, "the view's rows");
    // A data tab of the table: the header menu of the age column.
    oa_open_table_tab(&mut rig, "people");
    wait_until(rig.visual, "the grid header", |visual| visual.debug_bounds("grid-header-cell-2").is_some());
    // The header's NULL share of the loaded rows points at Profile Column for the whole table.
    let tooltip = rig.app.read_with(rig.visual, |this, _| {
        this.av().grid_ui.null_shares.as_ref().and_then(|shares| shares.get(2)).expect("age has a NULL").tooltip.to_string()
    });
    assert_eq!(tooltip, "20% of the 5 loaded rows are NULL\nProfile Column (column menu) counts the whole table");
    let header = rig.visual.debug_bounds("grid-header-cell-2").expect("the age header is painted");
    rig.visual.simulate_event(gpui::MouseDownEvent { button: MouseButton::Right, position: header.center(), modifiers: Default::default(), click_count: 1, first_mouse: false });
    settle(rig.visual);
    let entry = rig.visual.debug_bounds("header-menu-profile").expect("Profile Column is in the header menu");
    rig.visual.simulate_click(entry.center(), Default::default());
    settle(rig.visual);
    let (kind, title) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.title.clone())
    });
    assert_eq!((kind, title.as_str()), (TabKind::Profile, "Profile · people.age"));
    let snapshot = profile_wait(&mut rig);
    assert_eq!(snapshot.only.as_deref(), Some("age"));
    assert_eq!(snapshot.columns.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["age"], "one column only");
    assert_eq!(pf_profile(&snapshot, "age").avg.as_deref(), Some("31.5"));
    assert_eq!(snapshot.selected, Some(0));
    assert!(snapshot.histogram.is_some(), "the column is selected, so its histogram is there");
    // Profile all columns widens it.
    oa_click(rig.visual, "profile-all-columns");
    let snapshot = profile_wait(&mut rig);
    assert_eq!((snapshot.only, snapshot.columns.len()), (None, 6));
    assert!(rig.visual.debug_bounds("profile-all-columns").is_none());
    // The palette command on the data tab: the table of the active tab (nothing is selected in the navigator).
    oa_open_table_tab(&mut rig, "people");
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, _| this.navigator.select(connection_node(&key)));
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::ProfileTable.run(this, window, cx)));
    let snapshot = profile_wait(&mut rig);
    assert_eq!(snapshot.columns.len(), 6);
}
