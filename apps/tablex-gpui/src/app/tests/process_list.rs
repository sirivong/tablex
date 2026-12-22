// Process List: the real tab, opened from the real connection menu, against a scripted server (a fake session that answers the list query
// from a state the tests change and logs every statement it is given), and, at the end, `#[ignore]`d live tests against the dedicated
// `tablex-test-*` containers (a long query on a second connection, found in the list, cancelled or killed from the dialog).

use crate::app::command_palette::StaticAction;
use crate::app::process_list::{InjectedSession, ProcessListView, ProcessSession, Snapshot};
use crate::settings::connection::PRODUCTION;
use crate::sql_account::catalog::{ReadError, TextRows};

#[derive(Default)]
struct PlServer {
    rows: TextRows,
    list_error: Option<String>,
    run_error: Option<String>,
    /// Reads of the list.
    lists: usize,
    /// Sessions the tab opened and sessions it let go of.
    opened: usize,
    closed: usize,
    /// Statements run as actions, in order.
    ran: Vec<String>,
    /// The list query that was sent.
    list_sql: Vec<String>,
    /// What the lock-wait statements (after the list), the version statement and the lock statements of a session answer.
    waits_rows: TextRows,
    version_rows: TextRows,
    locks_rows: TextRows,
    /// A statement other than the list whose text has the needle fails with the message.
    fail_on: Vec<(String, String)>,
    /// The other statements, in order of arrival (waits, version and locks).
    other_sql: Vec<String>,
    /// A read waits (a server that does not answer) until the test lets it go.
    hold: bool,
}

type PlState = std::sync::Arc<std::sync::Mutex<PlServer>>;

struct PlSession(PlState);

impl ProcessSession for PlSession {
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
        while self.0.lock().unwrap().hold {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut state = self.0.lock().unwrap();
        let is_locks = sql.starts_with("SELECT l.locktype") || sql.starts_with("SELECT l.LOCK_TYPE") || sql.starts_with("SELECT l.lock_type") || sql.contains("sys.dm_tran_locks");
        let is_version = sql.contains("server_version_num") || sql.contains("@@version");
        let is_waits = !is_locks && (sql.to_lowercase().contains("lock_waits") || sql.contains("MON_LOCKWAITS"));
        if is_locks || is_version || is_waits {
            state.other_sql.push(sql.to_owned());
            if let Some((_, message)) = state.fail_on.iter().find(|(needle, _)| sql.to_lowercase().contains(&needle.to_lowercase())) {
                return Err(ReadError::from_server(message.clone()));
            }
            return Ok(if is_locks {
                state.locks_rows.clone()
            } else if is_version {
                state.version_rows.clone()
            } else {
                state.waits_rows.clone()
            });
        }
        state.lists += 1;
        state.list_sql.push(sql.to_owned());
        match &state.list_error {
            Some(message) => Err(ReadError::from_server(message.clone())),
            None => Ok(state.rows.clone()),
        }
    }

    fn run(&mut self, sql: &str) -> Result<(), ReadError> {
        let mut state = self.0.lock().unwrap();
        if let Some(message) = &state.run_error {
            return Err(ReadError::from_server(message.clone()));
        }
        state.ran.push(sql.to_owned());
        Ok(())
    }
}

impl Drop for PlSession {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
}

fn pl_row(cells: &[&str]) -> Vec<Option<String>> {
    cells.iter().map(|cell| Some((*cell).to_owned())).collect()
}

/// A `pg_stat_activity` row, in the order the list query selects.
fn pl_pg(pid: &str, user: &str, database: &str, state: &str, seconds: &str, own: bool, query: &str) -> Vec<Option<String>> {
    pl_pg_blocked(pid, user, database, state, seconds, own, query, "")
}

/// The same, waiting on the sessions of `blocked_by` ("101,102").
#[allow(clippy::too_many_arguments)]
fn pl_pg_blocked(pid: &str, user: &str, database: &str, state: &str, seconds: &str, own: bool, query: &str, blocked_by: &str) -> Vec<Option<String>> {
    pl_row(&[pid, user, database, "psql", "10.0.0.5", state, "", "", "2026-11-06 09:00:00", "", "2026-11-06 09:01:00", seconds, if own { "true" } else { "false" }, query, blocked_by])
}

fn pl_pg_server() -> PlState {
    std::sync::Arc::new(std::sync::Mutex::new(PlServer {
        rows: vec![
            pl_pg("101", "app", "shop", "active", "12.5", false, "SELECT pg_sleep(30)"),
            pl_pg("102", "reporting", "shop", "idle", "300", false, "COMMIT"),
            pl_pg("103", "tablex", "warehouse", "active", "0.001", true, "SELECT pid FROM pg_stat_activity"),
            pl_pg("104", "etl", "warehouse", "active", "3.0", false, "UPDATE orders SET paid = true"),
        ],
        ..PlServer::default()
    }))
}

pub(super) struct PlRig<'a> {
    pub(super) app: gpui::Entity<AppRoot>,
    pub(super) visual: &'a mut gpui::VisualTestContext,
    server: PlState,
}

fn pl_wire(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, server: &PlState) {
    let server = server.clone();
    app.update(visual, |this, _| {
        this.process_list_injected = Some(std::sync::Arc::new(move || -> Box<dyn ProcessSession> {
            server.lock().unwrap().opened += 1;
            Box::new(PlSession(server.clone()))
        }) as std::sync::Arc<InjectedSession>);
    });
}

pub(super) fn pl_pg_rig(cx: &mut TestAppContext) -> PlRig<'_> {
    let (app, visual, _, _) = oa_pg(cx);
    let server = pl_pg_server();
    pl_wire(&app, visual, &server);
    PlRig { app, visual, server }
}

/// A MySQL / MariaDB / ClickHouse fixture connection on top of the PostgreSQL fixture app.
fn pl_other_rig(cx: &mut TestAppContext, kind: ConnectionKind, server: PlState) -> (PlRig<'_>, String) {
    let (app, visual, _, _) = oa_pg(cx);
    pl_wire(&app, visual, &server);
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
    (PlRig { app, visual, server }, id.to_string())
}

impl PlRig<'_> {
    fn view(&mut self) -> gpui::Entity<ProcessListView> {
        self.app.read_with(self.visual, |this, _| this.process_lists.values().next().cloned().expect("a Process List tab is open"))
    }

    fn snapshot(&mut self) -> Snapshot {
        let view = self.view();
        view.read_with(self.visual, |view, cx| view.snapshot(cx))
    }

    pub(super) fn wait_rows(&mut self) {
        let view = self.view();
        wait_until(self.visual, "the sessions to be listed", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).total > 0 && !view.snapshot(cx).loading));
        settle(self.visual);
    }

    fn wait_idle(&mut self) {
        let view = self.view();
        wait_until(self.visual, "the read to end", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).loading));
        settle(self.visual);
    }

    /// Opens the tab from the connection's menu (the PostgreSQL fixture).
    pub(super) fn open_pg(&mut self) {
        oa_menu_on(&self.app, self.visual, &NavigatorNodeId::Connection { connection: OA_PG.into() }, "connection-menu-process-list");
        self.wait_rows();
    }

    fn open(&mut self, connection: &str) {
        let connection = connection.to_owned();
        self.visual.update(|window, cx| self.app.update(cx, |this, cx| this.open_process_list(&connection, window, cx)));
        settle(self.visual);
        self.wait_rows();
    }

    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    /// Clicks the cell of the shown row `index`.
    fn select(&mut self, index: usize) {
        let selector: &'static str = Box::leak(format!("process-cell-{index}-1").into_boxed_str());
        self.click(selector);
    }

    /// Selects the row of the session `key` among the shown ones.
    fn select_key(&mut self, key: &str) {
        let at = self.snapshot().keys.iter().position(|shown| shown == key).unwrap_or_else(|| panic!("{key} is shown"));
        self.select(at);
    }

    pub(super) fn ran(&self) -> Vec<String> {
        self.server.lock().unwrap().ran.clone()
    }

    pub(super) fn lists(&self) -> usize {
        self.server.lock().unwrap().lists
    }

    fn dialog_open(&mut self) -> bool {
        self.visual.debug_bounds("process-confirm-sql").is_some()
    }

    /// The statement the open dialog shows (its Copy SQL button).
    fn dialog_sql(&mut self) -> String {
        self.click("process-confirm-copy");
        self.visual.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default()
    }

    fn wait_ran(&mut self, count: usize) {
        let server = self.server.clone();
        wait_until(self.visual, "the action to run", |_| server.lock().unwrap().ran.len() >= count);
        self.wait_idle();
    }
}

// ---- offering it -----------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_connection_menu_opens_one_process_list_tab_and_servers_without_sessions_have_no_entry(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    let (kind, title, connection) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.title.clone(), tab.connection_id.clone())
    });
    assert_eq!((kind, title.as_str(), connection.as_str()), (TabKind::ProcessList, "Process List", OA_PG));
    for selector in [
        "process-list-view",
        "process-list-title",
        "process-list-refresh",
        "process-list-interval",
        "process-list-hide-idle",
        "process-list-filter",
        "process-list-count",
        "process-list-cancel",
        "process-list-kill",
        "process-list-table",
    ] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // The list is read with the PostgreSQL query: pg_stat_activity, the app's own backend marked by pg_backend_pid().
    let sql = rig.server.lock().unwrap().list_sql[0].clone();
    assert!(sql.contains("pg_stat_activity") && sql.contains("pg_backend_pid()"), "{sql}");
    // Asking again activates the same tab.
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: OA_PG.into() }, "connection-menu-process-list");
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::ProcessList).count()), 1);

    // SQLite runs inside this app: no session to list, no entry, and the palette's way in says why.
    {
        let connection = crate::ui_fixture::SQLITE_ID;
        assert!(!rig.app.read_with(rig.visual, |this, _| this.process_list_supported(connection)), "{connection}");
        rig.app.update(rig.visual, |this, cx| {
            this.sidebar.notice = None;
            cx.notify();
        });
        rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_process_list(connection, window, cx)));
        settle(rig.visual);
        let notice = rig.app.read_with(rig.visual, |this, _| this.sidebar.notice.clone());
        assert!(notice.as_deref().is_some_and(|text| text.contains("covers PostgreSQL, MySQL, MariaDB, SQL Server, Oracle, ClickHouse, MongoDB and Redis")), "{connection}: {notice:?}");
    }
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::ProcessList).count()), 1);
    assert!(rig.app.read_with(rig.visual, |this, _| this.process_list_supported(OA_PG)));
}

#[gpui::test]
fn the_palette_command_opens_the_tab_of_the_connection_selected_in_the_navigator(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.app.update(rig.visual, |this, _| this.navigator.select(NavigatorNodeId::Connection { connection: OA_PG.into() }));
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::ProcessList.run(this, window, cx)));
    settle(rig.visual);
    rig.wait_rows();
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().kind), TabKind::ProcessList);
}

// ---- the list --------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_sessions_are_listed_longest_first_with_the_idle_ones_hidden_and_the_apps_own_marked(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    let snapshot = rig.snapshot();
    // Hide idle is on by default: the idle COMMIT of 102 is not shown. Running sessions, the longest at it first.
    assert!(snapshot.hide_idle);
    assert_eq!((snapshot.keys.as_slice(), snapshot.total), (["101".to_owned(), "104".to_owned(), "103".to_owned()].as_slice(), 4));
    assert_eq!(snapshot.cells[0][..3], ["101".to_owned(), "app".to_owned(), "shop".to_owned()]);
    assert_eq!(snapshot.cells[0][4], "12.50 s");
    assert_eq!(snapshot.cells[0][6], "SELECT pg_sleep(30)");
    assert_eq!(snapshot.cells[2][0], "103 (this app)", "the app's own backend is marked");
    // The table draws them: a cell of each shown row, and none for the row that is not shown.
    for row in 0..3 {
        let selector: &'static str = Box::leak(format!("process-cell-{row}-1").into_boxed_str());
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(rig.visual.debug_bounds("process-cell-3-0").is_none());
    assert!(rig.visual.debug_bounds("process-list-error").is_none());
}

#[gpui::test]
fn only_the_rows_in_view_are_drawn_and_the_session_is_kept_between_reads(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.server.lock().unwrap().rows = (0..5000).map(|n| pl_pg(&(1000 + n).to_string(), "load", "shop", "active", "1.0", false, "SELECT 1")).collect();
    rig.open_pg();
    assert_eq!(rig.snapshot().keys.len(), 5000);
    assert!(rig.visual.debug_bounds("process-cell-0-1").is_some());
    assert!(rig.visual.debug_bounds("process-cell-4000-1").is_none(), "a row far out of view is not built");
    // Refresh twice more: still the one session (a refresh is a query, not a login).
    for _ in 0..2 {
        rig.click("process-list-refresh");
        rig.wait_idle();
    }
    let state = rig.server.lock().unwrap();
    assert_eq!((state.lists, state.opened), (3, 1));
}

#[gpui::test]
fn hide_idle_and_the_filter_narrow_the_list_by_user_database_and_query(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    // Hide idle off: the idle session joins the list (after the running ones).
    rig.click("process-list-hide-idle");
    assert_eq!(rig.snapshot().keys, ["101", "104", "103", "102"]);
    assert!(!rig.snapshot().hide_idle);
    // The filter, typed: query, user, database; any case.
    oa_type(rig.visual, "process-list-filter", "PG_SLEEP");
    assert_eq!(rig.snapshot().keys, ["101"]);
    oa_type(rig.visual, "process-list-filter", "etl");
    assert_eq!(rig.snapshot().keys, ["104"]);
    oa_type(rig.visual, "process-list-filter", "warehouse");
    assert_eq!(rig.snapshot().keys, ["104", "103"]);
    oa_type(rig.visual, "process-list-filter", "nobody");
    assert!(rig.snapshot().keys.is_empty());
    assert!(rig.visual.debug_bounds("process-cell-0-0").is_none());
    // Hide idle on again: the idle one goes; the filter on "reporting" (its user) then shows nothing.
    oa_type(rig.visual, "process-list-filter", "reporting");
    assert_eq!(rig.snapshot().keys, ["102"]);
    rig.click("process-list-hide-idle");
    assert!(rig.snapshot().keys.is_empty());
    // The count says how many of the sessions are shown.
    assert_eq!(rig.snapshot().total, 4);
    // Nothing of this asked the server again: filtering is local.
    assert_eq!(rig.lists(), 1);
}

#[gpui::test]
fn the_selection_follows_its_session_across_a_refresh_and_goes_when_the_session_does(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.select_key("104");
    assert_eq!(rig.snapshot().selected.as_deref(), Some("104"));
    // A longer query appears above it: its position changes, the selection stays on the session.
    rig.server.lock().unwrap().rows.push(pl_pg("105", "app", "shop", "active", "90", false, "SELECT slow()"));
    rig.click("process-list-refresh");
    rig.wait_idle();
    assert_eq!(rig.snapshot().keys, ["105", "101", "104", "103"]);
    assert_eq!(rig.snapshot().selected.as_deref(), Some("104"));
    // The session ends.
    rig.server.lock().unwrap().rows.retain(|row| row[0].as_deref() != Some("104"));
    rig.click("process-list-refresh");
    rig.wait_idle();
    assert_eq!(rig.snapshot().selected, None);
}

// ---- errors ----------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_failed_read_shows_inline_keeps_the_rows_and_the_next_read_connects_again(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.server.lock().unwrap().list_error = Some("permission denied for view pg_stat_activity".into());
    rig.click("process-list-refresh");
    rig.wait_idle();
    let snapshot = rig.snapshot();
    assert!(snapshot.error.as_deref().is_some_and(|error| error.contains("permission denied")), "{snapshot:?}");
    assert!(rig.visual.debug_bounds("process-list-error").is_some(), "the error is in the tab");
    assert_eq!(snapshot.total, 4, "the rows read before stay");
    // The session that failed is let go; the next read opens another.
    rig.server.lock().unwrap().list_error = None;
    rig.click("process-list-refresh");
    rig.wait_idle();
    assert!(rig.snapshot().error.is_none());
    assert!(rig.visual.debug_bounds("process-list-error").is_none());
    let state = rig.server.lock().unwrap();
    assert_eq!(state.opened, 2);
    assert_eq!(state.closed, 1);
}

#[gpui::test]
fn a_first_read_that_fails_says_so_in_the_tab(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.server.lock().unwrap().list_error = Some("connection refused".into());
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: OA_PG.into() }, "connection-menu-process-list");
    let view = rig.view();
    wait_until(rig.visual, "the failure", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).error.is_some()));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("process-list-error").is_some());
    assert_eq!(rig.snapshot().total, 0);
}

// ---- cancel and kill -------------------------------------------------------------------------------------------------------

#[gpui::test]
fn cancel_and_kill_go_through_the_confirmation_with_the_exact_sql_shown_and_sent(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.select_key("101");

    // Cancel Query: the dialog shows the statement; Cancel in it sends nothing.
    rig.click("process-list-cancel");
    assert!(rig.dialog_open(), "the button asks first");
    assert!(rig.visual.debug_bounds("process-confirm-summary").is_some() && rig.visual.debug_bounds("process-confirm-query").is_some());
    assert_eq!(rig.dialog_sql(), "SELECT pg_cancel_backend(101)");
    assert!(rig.ran().is_empty(), "nothing is sent before the answer");
    assert!(rig.visual.debug_bounds("process-confirm-ack").is_none(), "an ordinary connection asks once");
    rig.click("process-confirm-cancel");
    assert!(!rig.dialog_open());
    assert!(rig.ran().is_empty());

    // Again, and Run: the statement that was shown is the one that is sent, and the list is read again.
    let lists = rig.lists();
    rig.click("process-list-cancel");
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    assert_eq!(rig.ran(), ["SELECT pg_cancel_backend(101)"]);
    assert!(!rig.dialog_open());
    assert!(rig.lists() > lists, "the list is read again after the action");
    assert!(rig.snapshot().notice.is_some_and(|(text, failed)| !failed && text.contains("Cancel Query")));

    // Kill Session.
    rig.select_key("104");
    rig.click("process-list-kill");
    assert_eq!(rig.dialog_sql(), "SELECT pg_terminate_backend(104)");
    // Escape closes without sending.
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(!rig.dialog_open());
    assert_eq!(rig.ran().len(), 1);
    rig.click("process-list-kill");
    rig.click("process-confirm-run");
    rig.wait_ran(2);
    assert_eq!(rig.ran(), ["SELECT pg_cancel_backend(101)", "SELECT pg_terminate_backend(104)"]);
}

#[gpui::test]
fn a_read_that_does_not_return_is_given_up_on_with_a_retry_and_kill_does_not_wait_behind_it(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.select_key("104");
    // The server stops answering the list; the clock reads it again.
    rig.server.lock().unwrap().hold = true;
    rig.click("process-list-refresh");
    assert!(rig.snapshot().loading);
    // Kill Session goes through a session of its own, though the tab's is held by the read.
    rig.click("process-list-kill");
    rig.click("process-confirm-run");
    let server = rig.server.clone();
    wait_until(rig.visual, "the kill to run", |_| !server.lock().unwrap().ran.is_empty());
    assert_eq!(rig.ran(), ["SELECT pg_terminate_backend(104)"]);
    assert!(rig.snapshot().loading, "the read is still waiting");
    // The watchdog gives up on the read: the message, the Retry, and nothing is loading.
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(11));
    settle(rig.visual);
    let snapshot = rig.snapshot();
    assert!(!snapshot.loading && snapshot.error.as_deref().is_some_and(|text| text.contains("did not answer")), "{snapshot:?}");
    assert!(rig.visual.debug_bounds("process-list-retry").is_some(), "the message has a Retry");
    // The server answers again: Retry reads on a new session, and the late answer of the old read changes nothing.
    rig.server.lock().unwrap().hold = false;
    rig.click("process-list-retry");
    rig.wait_idle();
    let snapshot = rig.snapshot();
    assert!(snapshot.error.is_none() && snapshot.total == 4, "{snapshot:?}");
    assert!(rig.visual.debug_bounds("process-list-retry").is_none());
}

#[gpui::test]
fn a_server_that_refuses_the_action_is_shown_in_the_tab(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.server.lock().unwrap().run_error = Some("permission denied to terminate process".into());
    rig.select_key("101");
    rig.click("process-list-kill");
    rig.click("process-confirm-run");
    let view = rig.view();
    wait_until(rig.visual, "the refusal", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).notice.is_some()));
    settle(rig.visual);
    let (text, failed) = rig.snapshot().notice.unwrap();
    assert!(failed && text.contains("permission denied"), "{text}");
    assert!(rig.visual.debug_bounds("process-list-error").is_some());
    assert!(rig.ran().is_empty());
}

#[gpui::test]
fn the_apps_own_session_cannot_be_cancelled_or_killed(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.select_key("103");
    assert_eq!(rig.snapshot().selected.as_deref(), Some("103"));
    assert!(!rig.snapshot().cancel_enabled && !rig.snapshot().kill_enabled, "both buttons are disabled for it");
    for button in ["process-list-cancel", "process-list-kill"] {
        rig.click(button);
        assert!(!rig.dialog_open(), "{button}: no dialog for the app's own session");
    }
    assert!(rig.ran().is_empty());
    // Any other session can be.
    rig.select_key("101");
    assert!(rig.snapshot().cancel_enabled && rig.snapshot().kill_enabled);
    rig.click("process-list-cancel");
    assert!(rig.dialog_open());
    rig.click("process-confirm-cancel");
}

#[gpui::test]
fn a_read_only_connection_cannot_act_even_with_the_dialog_open(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.select_key("101");
    // Read-only from the start: the buttons do nothing.
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, OA_PG, typed(PRODUCTION));
    for button in ["process-list-cancel", "process-list-kill"] {
        rig.click(button);
        assert!(!rig.dialog_open(), "{button}: a read-only connection does not ask");
    }
    let snapshot = rig.snapshot();
    assert!(!snapshot.cancel_enabled && !snapshot.kill_enabled, "both buttons are disabled");
    assert!(rig.ran().is_empty());

    // Writable and ordinary: the dialog opens; the connection turns read-only behind it; Run is refused when pressed.
    give_profile(&rig.app, rig.visual, OA_PG, ConnectionProfile::default());
    assert!(rig.snapshot().cancel_enabled && rig.snapshot().kill_enabled);
    rig.click("process-list-cancel");
    assert!(rig.dialog_open());
    give_profile(&rig.app, rig.visual, OA_PG, typed(PRODUCTION));
    rig.click("process-confirm-run");
    assert!(!rig.dialog_open(), "the dialog closed");
    assert!(rig.ran().is_empty(), "the gate is read again when Run is pressed");
    assert!(rig.snapshot().notice.is_some_and(|(text, failed)| failed && text.contains("read-only")));
}

#[gpui::test]
fn a_production_connection_wants_its_confirmation_ticked_before_the_statement_is_sent(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    publish_types(&rig.app, rig.visual, false);
    give_profile(&rig.app, rig.visual, OA_PG, typed(PRODUCTION));
    rig.select_key("101");
    rig.click("process-list-kill");
    assert!(rig.visual.debug_bounds("process-confirm-ack").is_some(), "Production asks for a named confirmation");
    // Run is disabled until it is ticked: clicking it sends nothing and the dialog stays.
    rig.click("process-confirm-run");
    assert!(rig.dialog_open());
    assert!(rig.ran().is_empty());
    rig.click("process-confirm-ack");
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    assert_eq!(rig.ran(), ["SELECT pg_terminate_backend(101)"]);
}

// ---- the other servers -----------------------------------------------------------------------------------------------------

fn pl_mysql_server() -> PlState {
    std::sync::Arc::new(std::sync::Mutex::new(PlServer {
        rows: vec![
            pl_row(&["5", "root", "localhost:3306", "shop", "Query", "42", "executing", "SELECT SLEEP(30)", "0"]),
            pl_row(&["6", "app", "10.0.0.2:1", "", "Sleep", "120", "", "", "0"]),
            pl_row(&["18446744073709551615", "tablex", "10.0.0.3:1", "shop", "Query", "0", "executing", "SELECT ID FROM information_schema.PROCESSLIST", "1"]),
        ],
        ..PlServer::default()
    }))
}

#[gpui::test]
fn mysql_and_mariadb_cancel_with_kill_query_and_end_a_connection_with_kill(cx: &mut TestAppContext) {
    for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
        let (mut rig, id) = pl_other_rig(cx, kind, pl_mysql_server());
        rig.open(&id);
        assert!(rig.server.lock().unwrap().list_sql[0].contains("information_schema.PROCESSLIST"));
        assert!(rig.server.lock().unwrap().list_sql[0].contains("CONNECTION_ID()"));
        // Hide idle: the Sleep connection is not shown; the app's own is marked and cannot be acted on.
        assert_eq!(rig.snapshot().keys, ["5", "18446744073709551615"]);
        rig.select_key("5");
        rig.click("process-list-cancel");
        assert_eq!(rig.dialog_sql(), "KILL QUERY 5");
        rig.click("process-confirm-run");
        rig.wait_ran(1);
        rig.select_key("5");
        rig.click("process-list-kill");
        assert_eq!(rig.dialog_sql(), "KILL 5");
        rig.click("process-confirm-run");
        rig.wait_ran(2);
        assert_eq!(rig.ran(), ["KILL QUERY 5", "KILL 5"]);
        rig.select_key("18446744073709551615");
        rig.click("process-list-kill");
        assert!(!rig.dialog_open(), "the app's own connection id is not killed");
        assert_eq!(rig.ran().len(), 2);
    }
}

#[gpui::test]
fn firebird_cancels_a_statement_and_ends_an_attachment_by_its_number_and_never_its_own(cx: &mut TestAppContext) {
    let server = std::sync::Arc::new(std::sync::Mutex::new(PlServer {
        rows: vec![
            pl_row(&["12", "REPORT", "active", "42", "10.0.0.6/50999", "isql", "2026-12-10 09:01:00", "", "0", "SELECT * FROM orders WHERE total > 100"]),
            pl_row(&["13", "APP", "idle", "0", "10.0.0.5/50321", "orders-service", "2026-12-10 09:00:00", "2026-12-10 09:30:00", "0", ""]),
            pl_row(&["14", "SYSDBA", "active", "0", "127.0.0.1/40000", "tablex", "2026-12-10 09:02:00", "2026-12-10 09:02:00", "1", "SELECT 1 FROM MON$ATTACHMENTS"]),
        ],
        ..PlServer::default()
    }));
    let (mut rig, id) = pl_other_rig(cx, ConnectionKind::Firebird, server);
    rig.open(&id);
    let list = rig.server.lock().unwrap().list_sql[0].clone();
    assert!(list.contains("MON$ATTACHMENTS") && list.contains("MON$STATEMENTS") && list.contains("CURRENT_CONNECTION"), "{list}");
    // Hide idle: the attachment that waits for its next request is not shown; the app's own is marked.
    assert_eq!(rig.snapshot().keys, ["12", "14"]);
    rig.select_key("12");
    assert!(rig.snapshot().cancel_enabled && rig.snapshot().kill_enabled);
    rig.click("process-list-cancel");
    assert_eq!(rig.dialog_sql(), "DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = 12 AND MON$STATE = 1 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION");
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    rig.select_key("12");
    rig.click("process-list-kill");
    assert_eq!(rig.dialog_sql(), "DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = 12 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION");
    rig.click("process-confirm-run");
    rig.wait_ran(2);
    rig.select_key("14");
    rig.click("process-list-kill");
    assert!(!rig.dialog_open(), "the app's own attachment is not ended");
    assert_eq!(rig.ran().len(), 2);
}

#[gpui::test]
fn clickhouse_cancels_by_a_quoted_query_id_and_has_no_session_to_kill(cx: &mut TestAppContext) {
    // A query id is text the server (or a client) chose: it is a string literal in the statement and nothing else.
    let hostile = "id' OR 1=1; DROP TABLE t; --";
    let server = std::sync::Arc::new(std::sync::Mutex::new(PlServer {
        rows: vec![
            pl_row(&[hostile, "tablex", "::ffff:172.17.0.1", "12.5", "100000", "1048576", "SELECT sleepEachRow(1) FROM numbers(30)", "false"]),
            pl_row(&["own-1", "tablex", "::ffff:172.17.0.1", "0.001", "0", "4096", "SELECT query_id FROM system.processes", "true"]),
        ],
        ..PlServer::default()
    }));
    let (mut rig, id) = pl_other_rig(cx, ConnectionKind::Clickhouse, server);
    rig.open(&id);
    assert!(rig.server.lock().unwrap().list_sql[0].contains("system.processes"));
    assert_eq!(rig.snapshot().keys, [hostile, "own-1"]);
    rig.select_key(hostile);
    assert!(rig.snapshot().cancel_enabled && !rig.snapshot().kill_enabled, "Cancel Query only");
    assert!(rig.visual.debug_bounds("process-list-kill").is_none(), "ClickHouse has no session kill: the button is not there");
    assert!(rig.visual.debug_bounds("process-list-cancel").is_some());
    rig.click("process-list-cancel");
    let shown = rig.dialog_sql();
    assert_eq!(shown, "KILL QUERY WHERE query_id = 'id'' OR 1=1; DROP TABLE t; --'");
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    assert_eq!(rig.ran(), [shown]);
    rig.select_key("own-1");
    rig.click("process-list-cancel");
    assert!(!rig.dialog_open());
}

// ---- MongoDB and Redis ------------------------------------------------------------------------------------------------------

/// The fixture app (PostgreSQL, MongoDB, SQLite, ... connections) with `server` standing in for the session of whichever it opens.
fn pl_fixture_rig(cx: &mut TestAppContext, server: PlState) -> PlRig<'_> {
    let (app, visual, _, _) = oa_pg(cx);
    pl_wire(&app, visual, &server);
    PlRig { app, visual, server }
}

#[gpui::test]
fn mongodb_lists_current_op_and_cancels_an_operation_with_kill_op_after_the_dialog(cx: &mut TestAppContext) {
    let ops = [
        r#"{"type":"op","client":"10.0.0.5:51024","appName":"billing","active":true,"effectiveUsers":[{"user":"app","db":"admin"}],"opid":4321,"microsecs_running":12500000,"op":"query","ns":"shop.orders","command":{"find":"orders","filter":{"status":"open"}}}"#,
        r#"{"type":"op","client":"10.0.0.9:40000","active":false,"opid":77,"op":"none","ns":""}"#,
        r#"{"type":"op","client":"10.0.0.7:50500","active":true,"opid":99,"microsecs_running":300,"op":"command","ns":"admin.$cmd.aggregate","command":{"aggregate":1,"pipeline":[{"$currentOp":{"allUsers":true}}]}}"#,
    ];
    let server = std::sync::Arc::new(std::sync::Mutex::new(PlServer { rows: ops.iter().map(|op| pl_row(&[op])).collect(), ..PlServer::default() }));
    let mut rig = pl_fixture_rig(cx, server);
    assert!(rig.app.read_with(rig.visual, |this, _| this.process_list_supported(crate::ui_fixture::MONGO_ID)));
    rig.open(crate::ui_fixture::MONGO_ID);
    let command: serde_json::Value = serde_json::from_str(&rig.server.lock().unwrap().list_sql[0]).expect("the list is a JSON command");
    assert!(rig.visual.debug_bounds("process-list-kill").is_none(), "MongoDB has no session kill: not offered");
    assert!(rig.visual.debug_bounds("process-list-cancel").is_some());
    assert_eq!(command["pipeline"][0]["$currentOp"], serde_json::json!({ "allUsers": true, "idleConnections": true }));
    // The idle connection is hidden until asked for; the operation shows its user, database, time, type, namespace and command.
    assert_eq!(rig.snapshot().keys, ["4321", "99"]);
    let cells = rig.snapshot().cells[0].clone();
    assert_eq!((cells[1].as_str(), cells[2].as_str(), cells[3].as_str(), cells[5].as_str(), cells[7].as_str(), cells[9].as_str()), ("app", "shop", "active", "query", "shop.orders", "billing"));
    assert!(cells[6].contains("\"find\":\"orders\""), "{cells:?}");
    rig.click("process-list-hide-idle");
    assert_eq!(rig.snapshot().keys, ["4321", "99", "77"]);
    // Cancel Query is the one action; the dialog shows the command, the run sends it.
    rig.select_key("4321");
    assert!(rig.snapshot().cancel_enabled && !rig.snapshot().kill_enabled);
    rig.click("process-list-cancel");
    let shown = rig.dialog_sql();
    assert_eq!(shown, r#"{"killOp":1,"op":4321}"#);
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    assert_eq!(rig.ran(), [shown]);
    // The `$currentOp` that reads the list is not cancelled.
    rig.select_key("99");
    rig.click("process-list-cancel");
    assert!(!rig.dialog_open());
    assert_eq!(rig.ran().len(), 1);
}

#[gpui::test]
fn mongodb_that_refuses_current_op_shows_one_line_in_its_own_words(cx: &mut TestAppContext) {
    let server = std::sync::Arc::new(std::sync::Mutex::new(PlServer {
        list_error: Some("not authorized on admin to execute command { aggregate: 1, pipeline: [ { $currentOp: { allUsers: true } } ] }".into()),
        ..PlServer::default()
    }));
    let mut rig = pl_fixture_rig(cx, server);
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() }, "connection-menu-process-list");
    rig.wait_idle();
    let snapshot = rig.snapshot();
    assert!(snapshot.error.as_deref().is_some_and(|error| error.contains("not authorized on admin")), "{snapshot:?}");
    assert_eq!(snapshot.total, 0);
}

fn pl_redis_rig(cx: &mut TestAppContext, server: PlState) -> PlRig<'_> {
    cx.dispatcher.allow_parking();
    let (app, visual) = redis_scenario_app(cx);
    pl_wire(&app, visual, &server);
    PlRig { app, visual, server }
}

#[gpui::test]
fn redis_lists_clients_and_kills_one_by_id_after_the_dialog(cx: &mut TestAppContext) {
    // `CLIENT LIST` lines as the session hands them over: the line, and whether it is this session.
    let lines = [
        ("id=8 addr=172.17.0.1:50822 fd=9 name= age=3 idle=0 flags=N db=0 sub=0 cmd=client|list user=default", "1"),
        ("id=5 addr=172.17.0.1:50810 fd=8 name=worker-1 age=640 idle=600 flags=N db=3 sub=0 cmd=get user=app", "0"),
    ];
    let server = std::sync::Arc::new(std::sync::Mutex::new(PlServer { rows: lines.iter().map(|(line, own)| pl_row(&[line, own])).collect(), ..PlServer::default() }));
    let mut rig = pl_redis_rig(cx, server);
    assert!(rig.app.read_with(rig.visual, |this, _| this.process_list_supported(crate::ui_fixture::REDIS_ID)));
    rig.open(crate::ui_fixture::REDIS_ID);
    assert_eq!(rig.server.lock().unwrap().list_sql[0], "CLIENT LIST");
    assert!(rig.visual.debug_bounds("process-list-cancel").is_none(), "Redis has no cancel: not offered");
    assert!(rig.visual.debug_bounds("process-list-kill").is_some());
    // Every client is listed, a long idle one too: Hide idle has nothing to hide for a connection.
    assert_eq!(rig.snapshot().keys, ["5", "8"]);
    let cells = rig.snapshot().cells[0].clone();
    assert_eq!((cells[1].as_str(), cells[2].as_str(), cells[3].as_str(), cells[4].as_str(), cells[7].as_str(), cells[8].as_str()), ("app", "172.17.0.1:50810", "worker-1", "3", "get", "N"));
    rig.select_key("5");
    assert!(rig.snapshot().kill_enabled && !rig.snapshot().cancel_enabled);
    rig.click("process-list-kill");
    let shown = rig.dialog_sql();
    assert_eq!(shown, "CLIENT KILL ID 5");
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    assert_eq!(rig.ran(), [shown]);
    // The client the list is read through is not killed.
    rig.select_key("8");
    rig.click("process-list-kill");
    assert!(!rig.dialog_open());
    assert_eq!(rig.ran().len(), 1);
}

#[gpui::test]
fn db2_lists_its_connections_reads_who_waits_on_whom_and_ends_a_session_with_force_application(cx: &mut TestAppContext) {
    // handle, user, state, host, application, connected, elapsed seconds, own, activity state, statement.
    let session = |handle: &str, user: &str, state: &str, seconds: &str, own: &str, activity: &str, query: &str| {
        pl_row(&[handle, user, state, "10.0.0.5", "java", "2026-12-08 06:00:00", seconds, own, activity, query])
    };
    let server = std::sync::Arc::new(std::sync::Mutex::new(PlServer {
        rows: vec![
            session("31", "SHOP_APP", "UOWWAIT", "0", "0", "", ""),
            session("32", "SHOP_APP", "UOWEXEC", "12.5", "0", "LOCK WAIT", "UPDATE shop.orders SET status = 'paid' WHERE id = 1"),
            session("33", "DB2INST1", "UOWEXEC", "0", "1", "EXECUTING", "SELECT 1 FROM sysibm.sysdummy1"),
        ],
        waits_rows: vec![pl_row(&["32", "31", "12", "SHOP.ORDERS", "", "ROW", "row"])],
        ..PlServer::default()
    }));
    let (mut rig, id) = pl_other_rig(cx, ConnectionKind::Db2, server);
    rig.open(&id);
    assert!(rig.server.lock().unwrap().list_sql[0].contains("MON_GET_CONNECTION"));
    // The statement that has run longest first; the session that waits for a request is shown, as the blocker of 32.
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.keys, ["32", "33", "31"]);
    assert_eq!(snapshot.cells[0][4], "31");
    assert_eq!(snapshot.cells[2][4], "blocks 1");
    assert!(rig.other_sql().iter().all(|sql| sql.contains("MON_LOCKWAITS")), "the lock waits come after the list: {:?}", rig.other_sql());
    // Kill only: Db2 cannot stop a statement and keep its session.
    rig.select_key("32");
    assert!(!rig.snapshot().cancel_enabled && rig.snapshot().kill_enabled, "Kill Session only");
    assert!(rig.visual.debug_bounds("process-list-cancel").is_none(), "Db2 has no cancel: the button is not there, not disabled");
    rig.click("process-list-kill");
    assert_eq!(rig.dialog_sql(), "CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION (32)')");
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    // Kill Blocker ends the session 32 waits on.
    rig.select_key("32");
    assert_eq!(rig.snapshot().blocker, Some(("31".to_owned(), true)));
    rig.click("process-list-kill-blocker");
    assert_eq!(rig.dialog_sql(), "CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION (31)')");
    rig.click("process-confirm-run");
    rig.wait_ran(2);
    assert_eq!(rig.ran(), ["CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION (32)')", "CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION (31)')"]);
    // The app's own connection is not ended.
    rig.select_key("33");
    rig.click("process-list-kill");
    assert!(!rig.dialog_open());
    assert_eq!(rig.ran().len(), 2);
}

#[gpui::test]
fn a_db2_that_refuses_the_monitoring_functions_says_so_in_the_tab(cx: &mut TestAppContext) {
    let message = "SQL0551N  \"APP\" does not have the required authorization or privilege to perform operation \"EXECUTE\" on object \"SYSPROC.MON_GET_CONNECTION\".  SQLSTATE=42501";
    let server = std::sync::Arc::new(std::sync::Mutex::new(PlServer { list_error: Some(message.into()), ..PlServer::default() }));
    let (mut rig, id) = pl_other_rig(cx, ConnectionKind::Db2, server);
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_process_list(&id, window, cx)));
    settle(rig.visual);
    rig.wait_idle();
    assert_eq!(rig.snapshot().error.as_deref(), Some(message));
    assert!(rig.snapshot().keys.is_empty());
}

// ---- the clock -------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_refresh_interval_is_a_select_that_starts_one_clock_and_the_clock_stops_when_the_tab_is_hidden_or_closed(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    assert_eq!((rig.snapshot().interval, rig.snapshot().timer_running), (None, false), "off until asked");
    // Open the select and dismiss it with Escape: nothing changes.
    rig.click("process-list-interval");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert_eq!(rig.snapshot().interval, None);
    // Open it, one down (2 s), enter.
    rig.click("process-list-interval");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    rig.wait_idle();
    assert_eq!((rig.snapshot().interval, rig.snapshot().timer_running), (Some(2), true));
    // Choosing it read the list once; each 2 s after is another read.
    let base = rig.lists();
    assert_eq!(base, 2);
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_millis(2100));
    rig.wait_idle();
    assert_eq!(rig.lists(), base + 1);
    // Reopened, it still holds 2 s: the next one down is 5 s.
    rig.click("process-list-interval");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    rig.wait_idle();
    assert_eq!(rig.snapshot().interval, Some(5));
    // Hidden (another tab shown): the clock's next turn stops it and reads nothing.
    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.open_query_tab("scratch");
        cx.notify();
    });
    settle(rig.visual);
    let before = rig.lists();
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(6));
    settle(rig.visual);
    assert_eq!(rig.lists(), before, "a hidden tab reads nothing");
    assert!(!rig.snapshot().timer_running, "the clock stopped");
    // Shown again: the clock starts again, with a read.
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(tab, cx));
    settle(rig.visual);
    rig.wait_idle();
    assert!(rig.snapshot().timer_running);
    assert!(rig.lists() > before);
    // Closed: the entity, its clock and its session go, and nothing reads any more.
    let after_resume = rig.lists();
    let weak = rig.view().downgrade();
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    settle(rig.visual);
    assert!(rig.app.read_with(rig.visual, |this, _| this.process_lists.is_empty()));
    assert!(weak.upgrade().is_none(), "the tab's entity is gone");
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(30));
    settle(rig.visual);
    assert_eq!(rig.lists(), after_resume, "a closed tab reads nothing");
    let server = rig.server.clone();
    wait_until(rig.visual, "the session to be let go", |_| server.lock().unwrap().closed >= 1);
    assert_eq!(server.lock().unwrap().opened, 1);
}

// ---- the connection closing, the confirmation, the render ------------------------------------------------------------------

fn pl_set_interval(rig: &mut PlRig<'_>, seconds: u64) {
    let view = rig.view();
    view.update(rig.visual, |view, cx| view.set_interval(Some(seconds), cx));
    rig.wait_idle();
}

#[gpui::test]
fn disconnecting_releases_the_tabs_session_and_clock_and_nothing_reads_or_acts_until_the_connection_is_open_again(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    pl_set_interval(&mut rig, 2);
    rig.select_key("101");
    assert!(rig.snapshot().timer_running && rig.snapshot().cancel_enabled);
    {
        let state = rig.server.lock().unwrap();
        assert_eq!((state.opened, state.closed), (1, 0), "the tab holds a session of its own");
    }

    // Disconnect, as the connection menu does.
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(OA_PG, cx));
    settle(rig.visual);
    let server = rig.server.clone();
    wait_until(rig.visual, "the session to be let go", |_| server.lock().unwrap().closed >= 1);
    let snapshot = rig.snapshot();
    assert!(!snapshot.timer_running, "the clock is gone");
    assert!(snapshot.error.as_deref().is_some_and(|text| text.contains("closed")), "the tab says it is disconnected: {:?}", snapshot.error);
    assert!(rig.visual.debug_bounds("process-list-error").is_some());
    assert!(!snapshot.cancel_enabled && !snapshot.kill_enabled, "nothing can be cancelled or killed");
    assert_eq!(snapshot.total, 4, "what was read stays on screen");

    // No read, whatever the clock would have done, and the buttons ask nothing.
    let lists = rig.lists();
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(30));
    settle(rig.visual);
    assert_eq!(rig.lists(), lists, "nothing is read while the connection is closed");
    for button in ["process-list-cancel", "process-list-kill"] {
        rig.click(button);
        assert!(!rig.dialog_open(), "{button}");
    }
    assert!(rig.ran().is_empty());
    assert_eq!(rig.server.lock().unwrap().opened, 1, "and no session was opened");

    // The connection opens again: the tab reads again and the clock it had comes back.
    rig.app.update(rig.visual, |this, cx| this.rerun_tabs_after_reconnect(OA_PG, cx));
    settle(rig.visual);
    rig.wait_idle();
    let snapshot = rig.snapshot();
    assert!(snapshot.timer_running && snapshot.error.is_none(), "{snapshot:?}");
    assert!(rig.lists() > lists);
    assert_eq!(rig.server.lock().unwrap().opened, 2, "on a session of its own again");
}

/// The connection is open again on `server` (another one, when it was edited meanwhile).
fn pl_reconnect_to(rig: &mut PlRig<'_>, server: &PlState) {
    pl_wire(&rig.app, rig.visual, server);
    rig.server = server.clone();
    rig.app.update(rig.visual, |this, cx| {
        let attempt = this.sessions.begin_connect(OA_PG).expect("closed");
        this.sessions.finish_connect(OA_PG, attempt, Ok(()));
        this.rerun_tabs_after_reconnect(OA_PG, cx);
    });
    settle(rig.visual);
}

#[gpui::test]
fn a_kill_asked_of_the_old_server_is_not_sent_to_the_one_the_connection_is_opened_on(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.select_key("101");
    rig.click("process-list-kill");
    assert!(rig.dialog_open(), "the question names session 101 of this server");
    let old = rig.server.clone();
    // Closed and opened again, on another server, with the question still up.
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(OA_PG, cx));
    settle(rig.visual);
    let new = pl_pg_server();
    new.lock().unwrap().hold = true;
    pl_reconnect_to(&mut rig, &new);
    // Until the new server's list is here, no row of the old one can be acted on.
    assert_eq!(rig.snapshot().total, 0, "the old server's rows are gone");
    assert!(!rig.snapshot().kill_enabled);
    rig.click("process-confirm-run");
    settle(rig.visual);
    new.lock().unwrap().hold = false;
    rig.wait_rows();
    assert!(old.lock().unwrap().ran.is_empty() && new.lock().unwrap().ran.is_empty(), "nothing is killed");
}

#[gpui::test]
fn a_read_in_flight_over_a_reconnect_is_dropped_and_the_new_server_is_read_and_acted_on(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    let old = rig.server.clone();
    old.lock().unwrap().hold = true;
    rig.click("process-list-refresh");
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(OA_PG, cx));
    settle(rig.visual);
    let new = pl_pg_server();
    new.lock().unwrap().rows = vec![pl_pg("901", "app", "shop", "active", "1.0", false, "SELECT 1")];
    pl_reconnect_to(&mut rig, &new);
    rig.wait_rows();
    assert_eq!(rig.snapshot().total, 1, "the new server is read while the old read still waits");
    old.lock().unwrap().hold = false;
    let closed = old.clone();
    wait_until(rig.visual, "the old session to be let go", |_| closed.lock().unwrap().closed == 1);
    settle(rig.visual);
    assert_eq!(rig.snapshot().total, 1, "its late answer is not shown");
    rig.select_key("901");
    rig.click("process-list-kill");
    rig.click("process-confirm-run");
    let server = new.clone();
    wait_until(rig.visual, "the kill", |_| !server.lock().unwrap().ran.is_empty());
    assert!(new.lock().unwrap().ran[0].contains("901") && old.lock().unwrap().ran.is_empty());
}

#[gpui::test]
fn a_refresh_of_a_tab_whose_connection_is_closed_gets_no_session_to_read_through(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(OA_PG, cx));
    settle(rig.visual);
    let server = rig.server.clone();
    wait_until(rig.visual, "the session to be let go", |_| server.lock().unwrap().closed >= 1);
    // A real window: the fixture connection is not exempt from the open-connection rule.
    rig.app.update(rig.visual, |this, _| {
        this.scenario_ui.service = None;
        assert!(this.process_list_source(OA_PG).is_err_and(|message| message.contains("closed")));
    });
    let lists = rig.lists();
    rig.click("process-list-refresh");
    rig.wait_idle();
    assert_eq!(rig.lists(), lists, "a refresh reads nothing");
    assert_eq!(rig.server.lock().unwrap().opened, 1, "and opens no session");
    assert!(rig.snapshot().error.is_some_and(|text| text.contains("closed")));
}

#[gpui::test]
fn the_clock_does_not_read_while_a_cancel_or_kill_confirmation_waits(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.select_key("101");
    pl_set_interval(&mut rig, 2);
    rig.click("process-list-cancel");
    assert!(rig.dialog_open());
    let lists = rig.lists();
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(7));
    settle(rig.visual);
    rig.wait_idle();
    assert_eq!(rig.lists(), lists, "the rows stay put under the dialog");
    assert_eq!(rig.dialog_sql(), "SELECT pg_cancel_backend(101)", "and the dialog still asks about the statement it was built with");
    assert!(rig.snapshot().timer_running, "the clock itself keeps its place");

    // Answered: the clock reads again.
    rig.click("process-confirm-cancel");
    assert!(!rig.dialog_open());
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_millis(2100));
    settle(rig.visual);
    rig.wait_idle();
    assert!(rig.lists() > lists, "after the dialog the clock reads again");

    // Escape answers it too.
    rig.click("process-list-kill");
    assert!(rig.dialog_open());
    let lists = rig.lists();
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(5));
    settle(rig.visual);
    rig.wait_idle();
    assert_eq!(rig.lists(), lists, "paused again under the second dialog");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(!rig.dialog_open());
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_millis(2100));
    settle(rig.visual);
    rig.wait_idle();
    assert!(rig.lists() > lists, "and reading again after Escape");

    // Run answers it: the action is sent and the list is read.
    rig.click("process-list-kill");
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    let lists = rig.lists();
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_millis(2100));
    settle(rig.visual);
    rig.wait_idle();
    assert!(rig.lists() > lists, "and after Run");
}

#[gpui::test]
fn the_gate_is_read_when_settings_change_and_not_on_every_frame(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.open_pg();
    rig.select_key("101");
    let reads = |rig: &mut PlRig<'_>| rig.app.read_with(rig.visual, |this, _| this.process_list_gate_reads.get());
    let first = reads(&mut rig);
    assert!(first >= 1, "the first frame read it");
    // Frames of the tab, and of the whole window, with nothing changed.
    for _ in 0..5 {
        let view = rig.view();
        view.update(rig.visual, |_, cx| cx.notify());
        rig.app.update(rig.visual, |_, cx| cx.notify());
        settle(rig.visual);
    }
    rig.click("process-list-refresh");
    rig.wait_idle();
    assert_eq!(reads(&mut rig), first, "no frame read the gate again");
    assert!(rig.snapshot().cancel_enabled);

    // The connection becomes read-only: the next frame has the new gate, and only that one read it.
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, OA_PG, typed(PRODUCTION));
    let view = rig.view();
    view.update(rig.visual, |_, cx| cx.notify());
    settle(rig.visual);
    assert!(reads(&mut rig) > first, "a changed profile is read again");
    let after = reads(&mut rig);
    for _ in 0..3 {
        let view = rig.view();
        view.update(rig.visual, |_, cx| cx.notify());
        settle(rig.visual);
    }
    assert_eq!(reads(&mut rig), after);
    assert!(!rig.snapshot().cancel_enabled, "and the buttons follow it");

    // A rename shows in the subtitle without waiting for anything else.
    rig.app.update(rig.visual, |this, cx| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().name = "Renamed fixture".into();
        cx.notify();
    });
    settle(rig.visual);
    let view = rig.view();
    view.update(rig.visual, |_, cx| cx.notify());
    settle(rig.visual);
    assert!(reads(&mut rig) > after);
}

#[gpui::test]
fn at_1100_px_the_session_the_duration_and_the_query_are_on_screen(cx: &mut TestAppContext) {
    let mut rig = pl_pg_rig(cx);
    rig.visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
    rig.open_pg();
    settle(rig.visual);
    let window = gpui::px(1100.0);
    // Columns in order: PID, User, Database, State, Duration, Blocked by, Query.
    for (column, name) in [(0, "PID"), (1, "User"), (3, "State"), (4, "Duration"), (5, "Blocked by"), (6, "Query")] {
        let selector: &'static str = Box::leak(format!("process-cell-0-{column}").into_boxed_str());
        let bounds = rig.visual.debug_bounds(selector).unwrap_or_else(|| panic!("{name} is drawn"));
        assert!(bounds.left() < window, "{name} starts inside the window");
    }
    let query = rig.visual.debug_bounds("process-cell-0-6").unwrap();
    assert!(query.left() + gpui::px(100.0) < window, "at least 100 px of the query show: {:?}", query);
}

// ---- lock waits: the Blocked by column, the blocking tree, Kill Blocker and the Locks pane -------------------------------------

fn pl_blocking_server() -> PlState {
    std::sync::Arc::new(std::sync::Mutex::new(PlServer {
        rows: vec![
            pl_pg_blocked("201", "app", "shop", "idle in transaction", "300", false, "UPDATE accounts SET balance = 0 WHERE id = 1", ""),
            pl_pg_blocked("202", "app", "shop", "active", "20", false, "UPDATE accounts SET balance = 1 WHERE id = 1", "201"),
            pl_pg_blocked("203", "reporting", "shop", "active", "10", false, "UPDATE accounts SET balance = 2 WHERE id = 1", "202"),
            pl_pg_blocked("204", "etl", "warehouse", "active", "5", false, "SELECT count(*) FROM orders", ""),
            pl_pg_blocked("205", "app", "shop", "idle", "900", false, "COMMIT", ""),
            pl_pg_blocked("206", "tablex", "warehouse", "active", "0.001", true, "SELECT pid FROM pg_stat_activity", ""),
        ],
        version_rows: vec![vec![Some("170002".into())]],
        ..PlServer::default()
    }))
}

fn pl_blocking_rig(cx: &mut TestAppContext) -> PlRig<'_> {
    let (app, visual, _, _) = oa_pg(cx);
    let server = pl_blocking_server();
    pl_wire(&app, visual, &server);
    let mut rig = PlRig { app, visual, server };
    rig.open_pg();
    rig
}

impl PlRig<'_> {
    /// Replaces what the server lists and reads it.
    fn serve(&mut self, rows: Vec<Vec<Option<String>>>) {
        self.server.lock().unwrap().rows = rows;
        self.click("process-list-refresh");
        self.wait_idle();
    }

    fn wait_locks(&mut self) {
        let view = self.view();
        wait_until(self.visual, "the locks to be read", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).locks_loading));
        settle(self.visual);
    }

    fn other_sql(&self) -> Vec<String> {
        self.server.lock().unwrap().other_sql.clone()
    }
}

#[gpui::test]
fn a_waiting_session_shows_who_blocks_it_a_blocker_says_how_many_wait_on_it_and_a_blocker_is_never_hidden(cx: &mut TestAppContext) {
    let mut rig = pl_blocking_rig(cx);
    let snapshot = rig.snapshot();
    // Hide idle is on: 205 is not shown. 201 is idle in a transaction (not "idle"): shown, and it blocks.
    assert_eq!(snapshot.keys, ["201", "202", "203", "204", "206"]);
    assert_eq!(snapshot.cells[0][5], "blocks 1");
    assert_eq!(snapshot.cells[1][5], "201 \u{00B7} blocks 1");
    assert_eq!(snapshot.cells[2][5], "202");
    assert_eq!(snapshot.cells[3][5], "");
    // The Blocked by column is drawn, and a waiting row has its warning dot (the others have none).
    assert!(rig.visual.debug_bounds("process-cell-2-5").is_some());
    assert!(rig.visual.debug_bounds("process-wait-dot-1").is_some() && rig.visual.debug_bounds("process-wait-dot-2").is_some());
    assert!(rig.visual.debug_bounds("process-wait-dot-0").is_none() && rig.visual.debug_bounds("process-wait-dot-3").is_none());

    // The idle blocker (state "idle", holding a lock by an earlier statement of its transaction) stays under Hide idle and the filter.
    rig.serve(vec![
        pl_pg_blocked("301", "app", "shop", "idle", "900", false, "COMMIT", ""),
        pl_pg_blocked("302", "app", "shop", "active", "20", false, "UPDATE t SET v = 1", "301"),
        pl_pg_blocked("303", "app", "shop", "idle", "800", false, "COMMIT", ""),
    ]);
    assert_eq!(rig.snapshot().keys, ["302", "301"], "301 is idle but blocks; 303 is idle and does not");
    oa_type(rig.visual, "process-list-filter", "nothing like this");
    assert_eq!(rig.snapshot().keys, ["301"], "the filter keeps the blocker, and only it");
    // PostgreSQL asks `pg_blocking_pids` in the list itself, and only for sessions waiting on a lock.
    let list = rig.server.lock().unwrap().list_sql[0].clone();
    assert!(list.contains("CASE WHEN wait_event_type = 'Lock' THEN array_to_string(pg_blocking_pids(pid), ',')"), "{list}");
}

#[gpui::test]
fn the_blocking_tree_shows_only_the_sessions_in_a_chain_indented_under_their_blocker(cx: &mut TestAppContext) {
    let mut rig = pl_blocking_rig(cx);
    assert!(rig.visual.debug_bounds("process-list-tree").is_some(), "the toggle is next to Hide idle");
    rig.click("process-list-tree");
    let snapshot = rig.snapshot();
    assert!(snapshot.tree);
    assert_eq!(snapshot.keys, ["201", "202", "203"]);
    assert_eq!(snapshot.depths, [0, 1, 2]);
    assert!(!snapshot.cycle);
    // Indented: the dot of a session two deep is one level (14 px) right of the dot of the session one deep; the head has none.
    assert!(rig.visual.debug_bounds("process-wait-dot-0").is_none());
    let (one, two) = (rig.visual.debug_bounds("process-wait-dot-1").unwrap(), rig.visual.debug_bounds("process-wait-dot-2").unwrap());
    assert_eq!(two.left() - one.left(), gpui::px(14.0));
    // The list is local: switching it did not ask the server again.
    assert_eq!(rig.lists(), 1);
    // Selecting a row in the tree and leaving the tree keeps the selection.
    rig.select_key("203");
    rig.click("process-list-tree");
    assert!(!rig.snapshot().tree);
    assert_eq!(rig.snapshot().selected.as_deref(), Some("203"));
    assert_eq!(rig.snapshot().keys, ["201", "202", "203", "204", "206"]);

    // Nobody waits: the tree says so.
    rig.serve(vec![pl_pg("1", "app", "shop", "active", "5", false, "SELECT 1"), pl_pg("2", "app", "shop", "idle", "9", false, "COMMIT")]);
    rig.click("process-list-tree");
    assert!(rig.snapshot().keys.is_empty());
    assert_eq!(rig.snapshot().empty, "No session is waiting on a lock.");
}

#[gpui::test]
fn sessions_that_wait_on_each_other_are_shown_with_the_deadlock_note_and_have_no_blocker_to_kill(cx: &mut TestAppContext) {
    let mut rig = pl_blocking_rig(cx);
    rig.serve(vec![
        pl_pg_blocked("401", "app", "shop", "active", "9", false, "UPDATE a SET v = 1", "402"),
        pl_pg_blocked("402", "app", "shop", "active", "8", false, "UPDATE b SET v = 1", "401"),
    ]);
    assert!(rig.visual.debug_bounds("process-list-deadlock").is_none(), "the note is for the tree");
    rig.click("process-list-tree");
    let snapshot = rig.snapshot();
    assert!(snapshot.cycle);
    let mut keys = snapshot.keys.clone();
    keys.sort();
    assert_eq!(keys, ["401", "402"], "each once");
    assert!(rig.visual.debug_bounds("process-list-deadlock").is_some(), "the footer says they wait on each other");
    rig.select_key("401");
    assert_eq!(rig.snapshot().blocker, None);
    assert!(rig.visual.debug_bounds("process-list-kill-blocker").is_none());
    rig.click("process-list-tree");
    assert!(rig.visual.debug_bounds("process-list-deadlock").is_none());
}

#[gpui::test]
fn kill_blocker_asks_to_end_the_head_blocker_through_the_dialog_and_sends_what_it_showed(cx: &mut TestAppContext) {
    let mut rig = pl_blocking_rig(cx);
    // Nothing waiting is selected: no button.
    rig.select_key("204");
    assert!(rig.visual.debug_bounds("process-list-kill-blocker").is_none());
    // 203 waits on 202, which waits on 201 (idle in a transaction): the head is 201, and a cancel would stop nothing, so it is ended.
    rig.select_key("203");
    assert_eq!(rig.snapshot().blocker, Some(("201".to_owned(), true)));
    assert!(rig.visual.debug_bounds("process-list-kill-blocker").is_some() && rig.snapshot().blocker_enabled);
    rig.click("process-list-kill-blocker");
    assert!(rig.dialog_open(), "the button asks first");
    assert!(rig.visual.debug_bounds("process-confirm-summary").is_some() && rig.visual.debug_bounds("process-confirm-query").is_some());
    assert_eq!(rig.dialog_sql(), "SELECT pg_terminate_backend(201)");
    assert!(rig.ran().is_empty());
    rig.click("process-confirm-cancel");
    assert!(rig.ran().is_empty() && !rig.dialog_open());
    rig.click("process-list-kill-blocker");
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    assert_eq!(rig.ran(), ["SELECT pg_terminate_backend(201)"]);
    assert!(rig.snapshot().notice.is_some_and(|(text, failed)| !failed && text.contains("201")));

    // A head blocker that is running a statement has it cancelled.
    rig.serve(vec![
        pl_pg_blocked("211", "app", "shop", "active", "300", false, "SELECT heavy()", ""),
        pl_pg_blocked("212", "app", "shop", "active", "20", false, "UPDATE t SET v = 1", "211"),
    ]);
    rig.select_key("212");
    assert_eq!(rig.snapshot().blocker, Some(("211".to_owned(), false)));
    rig.click("process-list-kill-blocker");
    assert_eq!(rig.dialog_sql(), "SELECT pg_cancel_backend(211)");
    rig.click("process-confirm-cancel");

    // The connection's gates apply as they do to the other buttons.
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, OA_PG, typed(PRODUCTION));
    assert!(!rig.snapshot().blocker_enabled, "a read-only connection cannot act");
    rig.click("process-list-kill-blocker");
    assert!(!rig.dialog_open());
    assert_eq!(rig.ran().len(), 1);
}

#[gpui::test]
fn a_blocker_that_the_list_does_not_have_leaves_no_kill_blocker(cx: &mut TestAppContext) {
    let mut rig = pl_blocking_rig(cx);
    rig.serve(vec![pl_pg_blocked("221", "app", "shop", "active", "20", false, "UPDATE t SET v = 1", "999")]);
    rig.select_key("221");
    assert_eq!(rig.snapshot().blocker, None);
    // It still shows in the tree, at the top, with who it waits on.
    rig.click("process-list-tree");
    assert_eq!(rig.snapshot().keys, ["221"]);
    assert_eq!(rig.snapshot().cells[0][5], "999");
}

#[gpui::test]
fn mysql_reads_the_lock_waits_after_the_list_and_falls_back_to_the_next_statement_that_works(cx: &mut TestAppContext) {
    for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
        let server = pl_mysql_server();
        {
            let mut state = server.lock().unwrap();
            // 5 (running) waits on 6 (a sleeping connection that holds the lock); a metadata wait is marked.
            state.waits_rows = vec![pl_row(&["5", "6", "42", "`shop`.`t`", "PRIMARY", "RECORD", "row"])];
            if kind == ConnectionKind::Mysql {
                state.fail_on = vec![("sys.innodb_lock_waits".into(), "Table 'sys.innodb_lock_waits' doesn't exist".into())];
            }
        }
        let (mut rig, id) = pl_other_rig(cx, kind, server);
        rig.open(&id);
        let snapshot = rig.snapshot();
        // Hide idle is on, and 6 is idle: it stays, being a blocker. The own connection stays too.
        assert_eq!(snapshot.keys, ["5", "18446744073709551615", "6"], "{kind:?}");
        assert_eq!(snapshot.cells[0][6], "6", "{kind:?}: the Blocked by cell of 5");
        assert_eq!(snapshot.cells[2][6], "blocks 1");
        assert!(snapshot.waits_error.is_none(), "{kind:?}: {snapshot:?}");
        let tried = rig.other_sql();
        if kind == ConnectionKind::Mysql {
            // sys is missing: the 8.0 lock tables are asked next, and are what the tab keeps.
            assert_eq!(tried.len(), 2, "{tried:?}");
            assert!(tried[0].contains("sys.innodb_lock_waits") && tried[1].contains("performance_schema.data_lock_waits"));
            rig.click("process-list-refresh");
            rig.wait_idle();
            let tried = rig.other_sql();
            assert_eq!(tried.len(), 3, "the statement that worked is asked alone: {tried:?}");
            assert!(tried[2].contains("performance_schema.data_lock_waits"));
        } else {
            assert_eq!(tried.len(), 1);
            assert!(tried[0].contains("information_schema.INNODB_LOCK_WAITS"));
        }
        // The tree has 6 over 5, and Kill Blocker ends 6 (a sleeping connection).
        rig.click("process-list-tree");
        assert_eq!(rig.snapshot().keys, ["6", "5"]);
        rig.select_key("5");
        assert_eq!(rig.snapshot().blocker, Some(("6".to_owned(), true)));
        rig.click("process-list-kill-blocker");
        assert_eq!(rig.dialog_sql(), "KILL 6");
        rig.click("process-confirm-cancel");

        // A metadata lock wait is said so.
        rig.server.lock().unwrap().waits_rows = vec![pl_row(&["5", "6", "42", "shop.t", "", "EXCLUSIVE", "metadata"])];
        rig.click("process-list-refresh");
        rig.wait_idle();
        assert_eq!(rig.snapshot().cells[1][6], "6 (metadata lock)", "{kind:?}: in the tree 5 is under 6");
    }
}

#[gpui::test]
fn a_lock_wait_statement_that_fails_keeps_the_list_says_why_in_the_footer_and_is_tried_again(cx: &mut TestAppContext) {
    let server = pl_mysql_server();
    server.lock().unwrap().fail_on = vec![("lock_waits".into(), "SELECT command denied to user 'app'@'host' for table 'INNODB_TRX'".into())];
    let (mut rig, id) = pl_other_rig(cx, ConnectionKind::Mysql, server);
    rig.open(&id);
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.keys, ["5", "18446744073709551615"], "the sessions are listed (the sleeping one is hidden, nothing says it blocks): {snapshot:?}");
    assert!(snapshot.error.is_none(), "the list did not fail");
    assert!(snapshot.waits_error.as_deref().is_some_and(|error| error.contains("command denied")), "{snapshot:?}");
    assert!(rig.visual.debug_bounds("process-list-lock-waits-error").is_some(), "the footer says it");
    assert!(rig.visual.debug_bounds("process-list-error").is_none(), "the list's own error line stays out of it");
    // All three were tried; the session was not dropped for it.
    assert_eq!(rig.other_sql().len(), 3);
    let (opened, closed) = {
        let state = rig.server.lock().unwrap();
        (state.opened, state.closed)
    };
    assert_eq!((opened, closed), (1, 0));
    // In the tree the table says why it is empty.
    rig.click("process-list-tree");
    assert!(rig.snapshot().keys.is_empty());
    assert!(rig.snapshot().empty.starts_with("Lock waits unavailable: SELECT command denied"), "{}", rig.snapshot().empty);
    // The privilege is granted: the next read gets the waits and the footer goes.
    {
        let mut state = rig.server.lock().unwrap();
        state.fail_on.clear();
        state.waits_rows = vec![pl_row(&["5", "6", "42", "t", "", "RECORD", "row"])];
    }
    rig.click("process-list-refresh");
    rig.wait_idle();
    assert!(rig.snapshot().waits_error.is_none());
    assert!(rig.visual.debug_bounds("process-list-lock-waits-error").is_none());
    assert_eq!(rig.snapshot().keys, ["6", "5"]);
}

#[gpui::test]
fn sql_server_has_the_blocked_by_column_the_tree_and_kill_blocker_that_ends_the_session(cx: &mut TestAppContext) {
    let session = |id: &str, status: &str, seconds: &str, blocker: &str, query: &str| {
        pl_row(&[id, "app", "sales", status, "host", "prog", "", seconds, "2026-11-06 09:00:00", "0", query, blocker])
    };
    let server = std::sync::Arc::new(std::sync::Mutex::new(PlServer {
        rows: vec![
            session("54", "sleeping", "0", "0", ""),
            session("55", "running", "12.5", "54", "UPDATE t SET v = 1"),
            session("56", "running", "3", "-2", "SELECT 1"),
        ],
        ..PlServer::default()
    }));
    let (mut rig, id) = pl_other_rig(cx, ConnectionKind::Mssql, server);
    rig.open(&id);
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.keys, ["55", "56", "54"], "54 sleeps but blocks 55");
    assert_eq!(snapshot.cells[0][5], "54");
    assert_eq!(snapshot.cells[1][5], "orphaned transaction");
    assert_eq!(snapshot.cells[2][5], "blocks 1");
    assert!(rig.other_sql().is_empty(), "the list says it all: no second statement");
    rig.click("process-list-tree");
    assert_eq!(rig.snapshot().keys, ["54", "55"]);
    assert_eq!(rig.snapshot().depths, [0, 1]);
    rig.select_key("55");
    // SQL Server cannot cancel a statement of another session: the button is not offered and the blocker is ended.
    assert!(rig.visual.debug_bounds("process-list-cancel").is_none() && rig.visual.debug_bounds("process-list-kill").is_some());
    assert_eq!(rig.snapshot().blocker, Some(("54".to_owned(), true)));
    rig.click("process-list-kill-blocker");
    assert_eq!(rig.dialog_sql(), "KILL 54");
    rig.click("process-confirm-run");
    rig.wait_ran(1);
    assert_eq!(rig.ran(), ["KILL 54"]);
}

#[gpui::test]
fn clickhouse_has_no_blocking_tree_no_locks_pane_and_no_blocked_by_column(cx: &mut TestAppContext) {
    let server = std::sync::Arc::new(std::sync::Mutex::new(PlServer {
        rows: vec![pl_row(&["q-1", "tablex", "::1", "0.5", "10", "4096", "SELECT sleep(3)", "false"])],
        ..PlServer::default()
    }));
    let (mut rig, id) = pl_other_rig(cx, ConnectionKind::Clickhouse, server);
    rig.open(&id);
    assert!(rig.visual.debug_bounds("process-list-tree").is_none() && rig.visual.debug_bounds("process-list-locks").is_none());
    assert!(rig.visual.debug_bounds("process-list-hide-idle").is_some());
    assert!(rig.other_sql().is_empty());
}

#[gpui::test]
fn the_locks_pane_lists_the_locks_of_the_selected_session_and_reads_only_while_it_is_open(cx: &mut TestAppContext) {
    let mut rig = pl_blocking_rig(cx);
    let lock = |kind: &str, object: &str, mode: &str, granted: &str, detail: &str, since: &str| pl_row(&[kind, object, mode, granted, detail, since]);
    rig.server.lock().unwrap().locks_rows = vec![
        lock("transactionid", "", "ShareLock", "false", "194203", "2026-12-02 13:12:31"),
        lock("relation", "accounts", "RowExclusiveLock", "true", "", ""),
    ];
    // Closed: selecting a session reads no locks.
    rig.select_key("202");
    assert!(rig.other_sql().is_empty());
    assert!(rig.visual.debug_bounds("process-locks-pane").is_none());

    // Opened: the pane reads the locks of the selected session (the version first, once).
    rig.click("process-list-locks");
    rig.wait_locks();
    assert!(rig.snapshot().locks_open);
    assert!(rig.visual.debug_bounds("process-locks-pane").is_some() && rig.visual.debug_bounds("process-list-table").is_some(), "the tab is split in two");
    let sql = rig.other_sql();
    assert_eq!(sql.len(), 2, "{sql:?}");
    assert!(sql[0].contains("server_version_num"));
    assert!(sql[1].contains("FROM pg_catalog.pg_locks l WHERE l.pid = 202") && sql[1].contains("l.waitstart"), "{}", sql[1]);
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.locks_of.as_deref(), Some("202"));
    assert_eq!(snapshot.locks.len(), 2);
    assert_eq!(snapshot.locks[0], ["transactionid", "", "ShareLock", "false", "194203", "2026-12-02 13:12:31"]);
    assert!(rig.visual.debug_bounds("process-locks-row-0").is_some() && rig.visual.debug_bounds("process-locks-row-1").is_some());
    assert!(!snapshot.locks_partial);

    // Another session: its locks are read (the version is not asked again).
    rig.select_key("201");
    rig.wait_locks();
    let sql = rig.other_sql();
    assert_eq!(sql.len(), 3);
    assert!(sql[2].contains("l.pid = 201"));
    assert_eq!(rig.snapshot().locks_of.as_deref(), Some("201"));
    // A refresh reads the locks again while the pane is open.
    rig.click("process-list-refresh");
    rig.wait_idle();
    rig.wait_locks();
    assert_eq!(rig.other_sql().len(), 4);
    // No selection: an empty pane, and nothing is read.
    rig.server.lock().unwrap().rows.retain(|row| row[0].as_deref() != Some("201"));
    rig.click("process-list-refresh");
    rig.wait_idle();
    rig.wait_locks();
    assert_eq!(rig.snapshot().selected, None);
    assert!(rig.snapshot().locks.is_empty() && rig.snapshot().locks_of.is_none());
    assert_eq!(rig.other_sql().len(), 4);
    // Closed again: a refresh reads no locks.
    rig.select_key("202");
    rig.wait_locks();
    let read = rig.other_sql().len();
    rig.click("process-list-locks");
    assert!(rig.visual.debug_bounds("process-locks-pane").is_none());
    rig.click("process-list-refresh");
    rig.wait_idle();
    assert_eq!(rig.other_sql().len(), read);
}

#[gpui::test]
fn a_lock_statement_that_fails_is_the_panes_message_and_costs_neither_the_list_nor_the_session(cx: &mut TestAppContext) {
    let mut rig = pl_blocking_rig(cx);
    rig.server.lock().unwrap().fail_on = vec![("pg_locks".into(), "permission denied for view pg_locks".into())];
    rig.select_key("202");
    rig.click("process-list-locks");
    rig.wait_locks();
    let snapshot = rig.snapshot();
    assert!(snapshot.locks_error.as_deref().is_some_and(|error| error.contains("permission denied")), "{snapshot:?}");
    assert!(rig.visual.debug_bounds("process-locks-error").is_some());
    assert!(snapshot.error.is_none() && snapshot.keys.len() == 5, "the list is as it was");
    let (opened, closed) = {
        let state = rig.server.lock().unwrap();
        (state.opened, state.closed)
    };
    assert_eq!((opened, closed), (1, 0), "the session was kept");
    // It works again once the server lets it.
    rig.server.lock().unwrap().fail_on.clear();
    rig.click("process-list-refresh");
    rig.wait_idle();
    rig.wait_locks();
    assert!(rig.snapshot().locks_error.is_none());
    assert!(rig.visual.debug_bounds("process-locks-error").is_none());
}

#[gpui::test]
fn the_locks_pane_says_when_only_the_locks_of_a_wait_are_listed(cx: &mut TestAppContext) {
    // MySQL 5.7: `INNODB_LOCKS`; 8.0: `data_locks`; MariaDB: `INNODB_LOCKS`.
    for (kind, version, statement, partial) in [
        (ConnectionKind::Mysql, "5.7.44", "information_schema.INNODB_LOCKS", true),
        (ConnectionKind::Mysql, "8.4.11", "performance_schema.data_locks", false),
        (ConnectionKind::Mariadb, "", "information_schema.INNODB_LOCKS", true),
    ] {
        let server = pl_mysql_server();
        {
            let mut state = server.lock().unwrap();
            state.version_rows = vec![vec![Some(version.into())]];
            state.locks_rows = vec![pl_row(&["RECORD", "shop.t PRIMARY", "X", "WAITING", "1", ""])];
        }
        let (mut rig, id) = pl_other_rig(cx, kind, server);
        rig.open(&id);
        rig.select_key("5");
        rig.click("process-list-locks");
        rig.wait_locks();
        let sql = rig.other_sql();
        assert!(sql.last().unwrap().contains(statement) && sql.last().unwrap().contains("= 5 LIMIT"), "{kind:?} {version}: {sql:?}");
        assert_eq!(sql.iter().any(|sql| sql.contains("@@version")), kind == ConnectionKind::Mysql, "only MySQL asks its version");
        assert_eq!(rig.snapshot().locks_partial, partial, "{kind:?} {version}");
        assert_eq!(rig.visual.debug_bounds("process-locks-note").is_some(), partial, "{kind:?} {version}");
        assert_eq!(rig.snapshot().locks.len(), 1);
    }
}

// ---- live servers (ignored: they need the dedicated tablex-test-* containers) --------------------------------------------------
//
// Run with the URIs of the containers (see sql_ddl/live.rs) and `-- --ignored --test-threads=1`. A test without its URI says so and ends.
// Each starts a long statement on a second connection of the same user, finds it in the tab by a tag in its text (typed in the filter),
// cancels it (or kills its session) from the dialog, and checks that the statement really ended long before it would have.

fn pl_live(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str, sleep: &str, kills_session: bool, cancels: bool) {
    use crate::app::accounts::DriverCatalog;
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated tablex-test-* container URI");
        return;
    };
    let rig = nav_rig(cx, kind, driver, &uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    let mut rig = PlRig { app, visual, server: Default::default() };
    rig.open(&key);
    assert!(rig.snapshot().error.is_none(), "{:?}", rig.snapshot());

    for (action, button, expect_row_gone) in [("cancel", "process-list-cancel", false), ("kill", "process-list-kill", true)] {
        if (action == "kill" && !kills_session) || (action == "cancel" && !cancels) {
            continue;
        }
        let tag = format!("tagpl{}", &uuid::Uuid::new_v4().to_simple().to_string()[..10]);
        let statement = sleep.replace("TAG", &tag);
        // The long statement, on a second connection.
        let mut worker = handle
            .connect(&serde_json::json!({ "uri": uri }).to_string())
            .map(DriverCatalog::of_session)
            .unwrap_or_else(|error| panic!("a second connection: {error}"));
        let (sender, receiver) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        std::thread::spawn(move || {
            let result = worker.run(&statement).map_err(|error| error.to_string());
            let _ = sender.send((result, started.elapsed()));
        });
        // It shows up in the list (found by the tag, typed in the filter; the tab reads the server again until it is there).
        oa_type(rig.visual, "process-list-filter", &tag);
        let mut found = false;
        for _ in 0..40 {
            rig.click("process-list-refresh");
            rig.wait_idle();
            if rig.snapshot().keys.len() == 1 {
                found = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        assert!(found, "the long statement is in the list: {:?}", rig.snapshot());
        rig.select(0);
        let key_of_row = rig.snapshot().selected.expect("a selected row");
        rig.click(button);
        assert!(rig.dialog_open(), "{action}: the dialog asks");
        let sql = rig.dialog_sql();
        eprintln!("{action}: {sql}");
        assert!(sql.contains(&key_of_row.replace('\'', "''")), "{sql} names the session {key_of_row}");
        rig.click("process-confirm-run");
        // The statement ends on its own, long before its 30 seconds.
        let (result, took) = loop {
            rig.visual.run_until_parked();
            match receiver.try_recv() {
                Ok(done) => break done,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    assert!(started.elapsed() < std::time::Duration::from_secs(20), "{action}: the statement did not end");
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(error) => panic!("{error}"),
            }
        };
        // MySQL 8.4 answers an interrupted `SLEEP()` with a row (1) instead of an error; the time it took is the proof there.
        assert!(result.is_err() || sleep.contains("SLEEP("), "{action}: the statement was interrupted, not finished: {result:?}");
        assert!(took < std::time::Duration::from_secs(20), "{action}: it ended after {took:?}");
        eprintln!("{action}: ended after {took:?}: {:?}", result.as_ref().err());
        rig.wait_idle();
        assert!(rig.snapshot().error.is_none(), "{:?}", rig.snapshot());
        // The list no longer has it running. After a kill the session is gone altogether (Hide idle off to see idle ones too).
        rig.click("process-list-hide-idle");
        let mut gone = false;
        for _ in 0..40 {
            rig.click("process-list-refresh");
            rig.wait_idle();
            let snapshot = rig.snapshot();
            let active = snapshot.cells.iter().any(|cells| cells.iter().any(|cell| cell.contains(&tag)) && !cells.iter().any(|cell| cell == "idle" || cell == "Sleep"));
            let listed = snapshot.keys.contains(&key_of_row);
            if !active && (!expect_row_gone || !listed) {
                gone = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        assert!(gone, "{action}: the statement is no longer running: {:?}", rig.snapshot());
        rig.click("process-list-hide-idle");
        let filter = rig.visual.debug_bounds("process-list-filter").expect("the filter");
        rig.visual.simulate_click(filter.center(), Default::default());
        rig.visual.simulate_keystrokes("secondary-a backspace");
        settle(rig.visual);
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (container tablex-test-pg)"]
fn live_postgres_a_long_query_is_found_cancelled_and_its_session_killed(cx: &mut TestAppContext) {
    pl_live(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI", "SELECT pg_sleep(30) /* TAG */", true, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (container tablex-test-mariadb)"]
fn live_mariadb_a_long_query_is_found_cancelled_and_its_connection_killed(cx: &mut TestAppContext) {
    pl_live(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), "TABLEX_TEST_MARIADB_URI", "SELECT SLEEP(30) /* TAG */", true, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (container tablex-test-mysql)"]
fn live_mysql_a_long_query_is_found_cancelled_and_its_connection_killed(cx: &mut TestAppContext) {
    pl_live(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI", "SELECT SLEEP(30) /* TAG */", true, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_CLICKHOUSE_URI (container tablex-test-clickhouse)"]
fn live_clickhouse_a_long_query_is_found_and_cancelled(cx: &mut TestAppContext) {
    pl_live(
        cx,
        ConnectionKind::Clickhouse,
        CLICKHOUSE_DRIVER,
        "TABLEX_TEST_CLICKHOUSE_URI",
        "SELECT sleepEachRow(0.5) FROM numbers(30) SETTINGS max_block_size = 1 /* TAG */",
        false,
        true,
    );
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (a Firebird server of its own, SYSDBA)"]
fn live_firebird_a_long_statement_is_found_cancelled_and_its_attachment_ended(cx: &mut TestAppContext) {
    // A block that counts to four billion: a cancel is a DELETE from MON$STATEMENTS (the attachment stays), a kill one from MON$ATTACHMENTS.
    pl_live(
        cx,
        ConnectionKind::Firebird,
        FIREBIRD_DRIVER,
        "TABLEX_TEST_FIREBIRD_URI",
        "EXECUTE BLOCK AS DECLARE I BIGINT = 0; BEGIN /* TAG */ WHILE (I < 4000000000) DO I = I + 1; END",
        true,
        true,
    );
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_TZ_URI (a Firebird 4 or 5 server of its own whose time zone has a long name, SYSDBA)"]
fn live_firebird_the_list_loads_on_a_server_in_a_long_named_time_zone(cx: &mut TestAppContext) {
    // Firebird 4 and 5 give the start times a time zone, and their text ends in its name: `America/Sao_Paulo` made a `VARCHAR(40)` overflow.
    let Ok(uri) = std::env::var("TABLEX_TEST_FIREBIRD_TZ_URI") else {
        eprintln!("skipped: set TABLEX_TEST_FIREBIRD_TZ_URI to a Firebird server run with TZ=America/Sao_Paulo");
        return;
    };
    let rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
    let SqlRig { app, visual, key, .. } = rig;
    let mut rig = PlRig { app, visual, server: Default::default() };
    // `open` waits for rows: a list that fails to load would only time out there, so this waits for the read to end and reads the error.
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_process_list(&key, window, cx)));
    settle(rig.visual);
    rig.wait_idle();
    let snapshot = rig.snapshot();
    assert!(snapshot.error.is_none(), "{snapshot:?}");
    let own = snapshot.cells.iter().find(|cells| cells[0].contains("(this app)")).unwrap_or_else(|| panic!("the app's own attachment: {snapshot:?}"));
    let is_time = |text: &str| text.len() == 19 && text.as_bytes()[4] == b'-' && text.as_bytes()[10] == b' ' && text.as_bytes()[13] == b':';
    assert!(is_time(&own[7]) && is_time(&own[8]), "the start times are plain timestamps: {own:?}");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_DB2_URI (a Db2 server of its own, a user who may FORCE APPLICATION)"]
fn live_db2_a_long_statement_is_found_and_its_session_killed(cx: &mut TestAppContext) {
    // Db2 has no cancel of another session's statement that keeps the session: the dialog offers Kill only. The statement is a cross
    // join of the catalog that runs for minutes.
    pl_live(
        cx,
        ConnectionKind::Db2,
        ("dbengine-db2", ""),
        "TABLEX_TEST_DB2_URI",
        "SELECT /* TAG */ COUNT(*) FROM SYSCAT.COLUMNS a, SYSCAT.COLUMNS b, SYSCAT.COLUMNS c",
        true,
        false,
    );
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_DB2_URI (a Db2 server of its own, a user who may FORCE APPLICATION)"]
fn live_db2_a_blocked_update_shows_its_blocker_and_kill_blocker_frees_it(cx: &mut TestAppContext) {
    pl_live_blocking(cx, ConnectionKind::Db2, ("dbengine-db2", ""), "TABLEX_TEST_DB2_URI", false);
}

// Blocking, live: session A holds a row lock in a transaction, session B updates the same row and waits. The tab must say B waits on A
// (the Blocked by cell, the tree, the Locks pane), and Kill Blocker must end A so that B's statement completes. With `metadata`,
// A has read the table in a transaction and B changes its definition (MySQL: a metadata lock wait).
fn pl_live_blocking(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str, metadata: bool) {
    use crate::app::accounts::DriverCatalog;
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated tablex-test-* container URI");
        return;
    };
    let rig = nav_rig(cx, kind, driver, &uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    let mut rig = PlRig { app, visual, server: Default::default() };
    let connect = || handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map(DriverCatalog::of_session).unwrap_or_else(|error| panic!("a connection: {error}"));
    let mssql = kind == ConnectionKind::Mssql;
    let mut setup = connect();
    // The table is this test's own: the blocked update and the blocked ALTER of a server run side by side.
    let table = format!("pl_b2_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..10]);
    let drop_table = if mssql { format!("IF OBJECT_ID('{table}') IS NOT NULL DROP TABLE {table}") } else { format!("DROP TABLE IF EXISTS {table}") };
    for sql in [drop_table.clone(), format!("CREATE TABLE {table} (id int NOT NULL PRIMARY KEY, v int)"), format!("INSERT INTO {table} VALUES (1, 0)")] {
        setup.run(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    rig.open(&key);
    assert!(rig.snapshot().error.is_none(), "{:?}", rig.snapshot());

    // A: a transaction that holds what B wants.
    let mut a = connect();
    a.run(match kind {
        ConnectionKind::Mssql => "BEGIN TRAN",
        ConnectionKind::Db2 => "BEGIN TRANSACTION",
        _ => "BEGIN",
    })
    .expect("A begins");
    a.run(&if metadata { format!("SELECT * FROM {table}") } else { format!("UPDATE {table} SET v = v + 1 WHERE id = 1") }).expect("A takes its lock");
    // B waits for it, on a second connection.
    let tag = format!("tagpl{}", &uuid::Uuid::new_v4().to_simple().to_string()[..10]);
    let statement = if metadata { format!("ALTER TABLE {table} ADD c INT /* {tag} */") } else { format!("UPDATE {table} SET v = v + 1 WHERE id = 1 /* {tag} */") };
    let mut b = connect();
    let (sender, receiver) = std::sync::mpsc::channel();
    let started = std::time::Instant::now();
    std::thread::spawn(move || {
        let result = b.run(&statement).map_err(|error| error.to_string());
        let _ = sender.send(result);
    });

    // The tab finds B waiting on A.
    // (By the table's name: SQL Server's text of a statement may not keep its comment.)
    oa_type(rig.visual, "process-list-filter", &table);
    let mut waiting = None;
    for _ in 0..40 {
        rig.click("process-list-refresh");
        rig.wait_idle();
        // The one of the shown sessions that waits on another (A, which blocks it, is shown too).
        for at in 0..rig.snapshot().keys.len() {
            rig.select(at);
            if rig.snapshot().blocker.is_some() {
                waiting = Some(at);
                break;
            }
        }
        if waiting.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let at = waiting.unwrap_or_else(|| panic!("B is in the list, waiting on A: {:?}", rig.snapshot()));
    let snapshot = rig.snapshot();
    let (a_id, _) = snapshot.blocker.clone().expect("a blocker");
    let b_id = snapshot.keys[at].clone();
    assert_ne!(a_id, b_id);
    let blocked_cell = snapshot.cells[at].iter().find(|cell| cell.contains(&a_id)).cloned().unwrap_or_default();
    eprintln!("B {b_id} waits on A {a_id}: {blocked_cell}");
    if metadata {
        assert!(blocked_cell.contains("metadata lock"), "{blocked_cell}");
    }
    // The tree: A, then B under it. The Locks pane: what B holds and waits for.
    rig.click("process-list-tree");
    let tree = rig.snapshot();
    let (pa, pb) = (tree.keys.iter().position(|key| *key == a_id).expect("A in the tree"), tree.keys.iter().position(|key| *key == b_id).expect("B in the tree"));
    assert!(tree.depths[pa] == 0 && tree.depths[pb] > 0 && pa < pb, "{tree:?}");
    rig.click("process-list-tree");
    rig.select_key(&b_id);
    // TiDB lists who waits on whom, but has no table of the locks a session holds: no Locks box.
    let locks_offered = rig.visual.debug_bounds("process-list-locks").is_some();
    assert!(locks_offered || kind == ConnectionKind::Db2 || tested_preset().is_some_and(|preset| preset.id == "tidb"), "the Locks box is offered");
    if locks_offered {
        rig.click("process-list-locks");
        rig.wait_locks();
        let locks = rig.snapshot();
        assert!(locks.locks_error.is_none(), "{:?}", locks.locks_error);
        eprintln!("locks of B: {:?}", locks.locks);
        if !metadata {
            assert!(!locks.locks.is_empty(), "B has locks to show: {locks:?}");
        }
        rig.click("process-list-locks");
    }

    // Kill Blocker ends A; B's statement completes.
    rig.select_key(&b_id);
    rig.click("process-list-kill-blocker");
    assert!(rig.dialog_open(), "the dialog asks");
    let sql = rig.dialog_sql();
    eprintln!("kill blocker: {sql}");
    assert!(sql.contains(&a_id), "{sql} names A ({a_id})");
    rig.click("process-confirm-run");
    let result = loop {
        rig.visual.run_until_parked();
        match receiver.try_recv() {
            Ok(done) => break done,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                assert!(started.elapsed() < std::time::Duration::from_secs(30), "B did not complete");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(error) => panic!("{error}"),
        }
    };
    assert!(result.is_ok(), "B ran to the end once A was gone: {result:?}");
    rig.wait_idle();
    setup.run(&drop_table).expect("cleanup");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a PostgreSQL container)"]
fn live_postgres_a_blocked_update_shows_its_blocker_and_kill_blocker_frees_it(cx: &mut TestAppContext) {
    pl_live_blocking(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI", false);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL 8 container)"]
fn live_mysql_a_blocked_update_shows_its_blocker_and_kill_blocker_frees_it(cx: &mut TestAppContext) {
    pl_live_blocking(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI", false);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL 8 container)"]
fn live_mysql_a_ddl_waiting_on_a_reading_transaction_is_a_metadata_wait(cx: &mut TestAppContext) {
    pl_live_blocking(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI", true);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (a MariaDB container)"]
fn live_mariadb_a_blocked_update_shows_its_blocker_and_kill_blocker_frees_it(cx: &mut TestAppContext) {
    pl_live_blocking(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), "TABLEX_TEST_MARIADB_URI", false);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (a SQL Server container)"]
fn live_sql_server_a_blocked_update_shows_its_blocker_and_kill_blocker_frees_it(cx: &mut TestAppContext) {
    pl_live_blocking(cx, ConnectionKind::Mssql, ("dbengine-mssql", ""), "TABLEX_TEST_MSSQL_URI", false);
}

// The connection presets: the same long query, found in the list, cancelled and killed, on a server that only speaks a driver's
// protocol. Their URIs are the ones of `presets_live.rs`.

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIDB_URI (a TiDB server)"]
fn live_tidb_process_list(cx: &mut TestAppContext) {
    use_preset("tidb");
    pl_live(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_TIDB_URI", "SELECT SLEEP(30) /* TAG */", true, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_OCEANBASE_URI (an OceanBase server in MySQL mode)"]
fn live_oceanbase_process_list(cx: &mut TestAppContext) {
    use_preset("oceanbase");
    pl_live(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_OCEANBASE_URI", "SELECT SLEEP(30) /* TAG */", true, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_YUGABYTE_URI (a YugabyteDB server)"]
fn live_yugabytedb_process_list(cx: &mut TestAppContext) {
    use_preset("yugabytedb");
    pl_live(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_YUGABYTE_URI", "SELECT pg_sleep(30) /* TAG */", true, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIDB_URI (a TiDB server)"]
fn live_tidb_a_blocked_update_shows_its_blocker_and_kill_blocker_frees_it(cx: &mut TestAppContext) {
    use_preset("tidb");
    pl_live_blocking(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_TIDB_URI", false);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIMESCALE_URI (a TimescaleDB server)"]
fn live_timescaledb_process_list(cx: &mut TestAppContext) {
    use_preset("timescaledb");
    pl_live(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_TIMESCALE_URI", "SELECT pg_sleep(30) /* TAG */", true, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIMESCALE_URI (a TimescaleDB server)"]
fn live_timescaledb_a_blocked_update_shows_its_blocker_and_kill_blocker_frees_it(cx: &mut TestAppContext) {
    use_preset("timescaledb");
    pl_live_blocking(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_TIMESCALE_URI", false);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_OPENGAUSS_URI (an openGauss server)"]
fn live_opengauss_process_list(cx: &mut TestAppContext) {
    use_preset("opengauss");
    pl_live(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_OPENGAUSS_URI", "SELECT pg_sleep(30) /* TAG */", true, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_OPENGAUSS_URI (an openGauss server)"]
fn live_opengauss_a_blocked_update_shows_its_blocker_and_kill_blocker_frees_it(cx: &mut TestAppContext) {
    use_preset("opengauss");
    pl_live_blocking(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_OPENGAUSS_URI", false);
}

// MongoDB and Redis, live: an operation (a `$where` that sleeps) found by the tag in its command and cancelled with `killOp`; a second
// client found by its `CLIENT ID` and ended with `CLIENT KILL ID`, while the client the list is read through is marked and kept.

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MONGO_URI (a MongoDB container)"]
fn live_mongodb_a_long_operation_is_found_and_cancelled_with_kill_op(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_MONGO_URI") else {
        eprintln!("skipped: set TABLEX_TEST_MONGO_URI to a dedicated container URI");
        return;
    };
    let rig = nav_rig(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    let mut rig = PlRig { app, visual, server: Default::default() };
    rig.open(&key);
    assert!(rig.snapshot().error.is_none(), "{:?}", rig.snapshot());
    // The tab's own `$currentOp` is in the list, marked.
    assert!(rig.snapshot().cells.iter().any(|cells| cells[0].contains("(this app)")), "{:?}", rig.snapshot().cells);
    let worker = handle.connect(&serde_json::json!({ "uri": uri }).to_string()).unwrap_or_else(|error| panic!("a second connection: {error}"));
    let database = format!("tablex_pl_live_{}", std::process::id());
    let run = move |command: serde_json::Value, database: &str| {
        let runner = worker.query_runner().expect("a runner");
        let request = serde_json::json!({ "operation_id": runner.operation_id().0, "database": database, "command": command, "read_only": false });
        runner.mongo_command(&request.to_string())
    };
    run(serde_json::json!({ "insert": "load", "documents": [{ "_id": 1 }] }), &database).expect("a document to scan");
    let tag = format!("tagpl{}", &uuid::Uuid::new_v4().to_simple().to_string()[..10]);
    let (sender, receiver) = std::sync::mpsc::channel();
    let started = std::time::Instant::now();
    let sleeper = database.clone();
    let tagged = tag.clone();
    std::thread::spawn(move || {
        let reply = run(serde_json::json!({ "find": "load", "filter": { "$where": format!("sleep(30000) || true /* {tagged} */") } }), &sleeper);
        let _ = sender.send((reply.map_err(|error| error.to_string()), started.elapsed()));
        let _ = run(serde_json::json!({ "dropDatabase": 1 }), &sleeper);
    });
    oa_type(rig.visual, "process-list-filter", &tag);
    let mut found = false;
    for _ in 0..40 {
        rig.click("process-list-refresh");
        rig.wait_idle();
        if rig.snapshot().keys.len() == 1 {
            found = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(found, "the long operation is in the list: {:?}", rig.snapshot());
    rig.select(0);
    let id = rig.snapshot().selected.expect("a selected row");
    assert!(rig.snapshot().cancel_enabled && !rig.snapshot().kill_enabled);
    rig.click("process-list-cancel");
    assert!(rig.dialog_open());
    let shown = rig.dialog_sql();
    eprintln!("cancel: {shown}");
    assert!(shown.contains("\"killOp\":1") && shown.contains(&id), "{shown}");
    rig.click("process-confirm-run");
    let (reply, took) = loop {
        rig.visual.run_until_parked();
        match receiver.try_recv() {
            Ok(done) => break done,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                assert!(started.elapsed() < std::time::Duration::from_secs(20), "the operation did not end");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(error) => panic!("{error}"),
        }
    };
    eprintln!("cancel: ended after {took:?}: {reply:?}");
    assert!(took < std::time::Duration::from_secs(20), "it ended after {took:?}");
    assert!(reply.as_ref().map_or(true, |reply| reply.contains("interrupted") || reply.contains("\"ok\"")), "{reply:?}");
    rig.wait_idle();
    assert!(rig.snapshot().error.is_none(), "{:?}", rig.snapshot());
}

fn pl_live_redis_clients(cx: &mut TestAppContext, env: &str) {
    use crate::app::accounts::DriverCatalog;
    use crate::grid_arrow::{ArrowCellReader, BinaryDisplay};
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated container URI");
        return;
    };
    let rig = nav_rig(cx, ConnectionKind::Redis, ("dbengine-redis", "abi-v2"), &uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    let mut rig = PlRig { app, visual, server: Default::default() };
    // A second client, known by its id.
    let mut worker = crate::app::redis_session::DriverRedisSession(
        handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map(DriverCatalog::of_session).unwrap_or_else(|error| panic!("a second connection: {error}")),
    );
    let batch = worker.query("redis.command", crate::redis::command_payload("CLIENT ID", false), 0).expect("CLIENT ID is allowed");
    let worker_id = ArrowCellReader::new(batch.column_by_name("value").expect("a value").as_ref(), BinaryDisplay::Hex).text(0, &mut String::new()).trim().to_owned();
    rig.open(&key);
    let snapshot = rig.snapshot();
    assert!(snapshot.error.is_none(), "{snapshot:?}");
    eprintln!("clients: {:?}", snapshot.cells);
    assert!(snapshot.keys.contains(&worker_id), "the worker {worker_id} is listed: {:?}", snapshot.keys);
    // The client this list is read through is the one marked, and it is not the worker.
    let own: Vec<&Vec<String>> = snapshot.cells.iter().filter(|cells| cells[0].contains("(this app)")).collect();
    assert_eq!(own.len(), 1, "{:?}", snapshot.cells);
    assert!(own[0][0] != worker_id && !own[0][0].starts_with(&format!("{worker_id} ")), "{own:?}");
    let listed = snapshot.cells.iter().find(|cells| cells[0] == worker_id).expect("the worker's row");
    assert!(listed[2].contains(':'), "an address: {listed:?}");
    // End it.
    rig.select_key(&worker_id);
    assert!(rig.snapshot().kill_enabled && !rig.snapshot().cancel_enabled);
    rig.click("process-list-kill");
    assert!(rig.dialog_open());
    let shown = rig.dialog_sql();
    assert_eq!(shown, format!("CLIENT KILL ID {worker_id}"));
    rig.click("process-confirm-run");
    rig.wait_idle();
    let mut gone = false;
    for _ in 0..40 {
        rig.click("process-list-refresh");
        rig.wait_idle();
        let snapshot = rig.snapshot();
        assert!(snapshot.error.is_none(), "{snapshot:?}");
        if !snapshot.keys.contains(&worker_id) {
            gone = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(gone, "the killed client is no longer listed: {:?}", rig.snapshot());
    // The client of the list itself stays.
    assert!(rig.snapshot().cells.iter().any(|cells| cells[0].contains("(this app)")));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REDIS_URI (a Redis container)"]
fn live_redis_a_client_is_found_and_killed_by_id(cx: &mut TestAppContext) {
    pl_live_redis_clients(cx, "TABLEX_TEST_REDIS_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_VALKEY_URI (a Valkey container)"]
fn live_valkey_a_client_is_found_and_killed_by_id(cx: &mut TestAppContext) {
    pl_live_redis_clients(cx, "TABLEX_TEST_VALKEY_URI");
}
