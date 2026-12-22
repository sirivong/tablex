// Find Data: the real tab, opened from the real navigator menu and the palette command, over a scripted server (a fake session that lists
// tables, describes their columns, answers the SELECT each search sends with canned rows, and logs every call). The text, the Select, the
// checkboxes, the table filter, the hit list, the confirmation, Cancel and the double-click on a hit are driven with real clicks and keys.
// The statements themselves are proved per dialect in `find_data::sql` (and on real servers in `find_data::live`).

use crate::app::command_palette::StaticAction;
use crate::app::find_data::{FindSession, InjectedFind, SearchFail, Snapshot};
use crate::app::structure_edit::apply::ApplyControl;
use engine_driver_api::sql::TableColumn;

type FdRows = Vec<Vec<Option<String>>>;

#[derive(Default)]
struct FdServer {
    /// `(name, columns, the rows every search of it answers)`.
    tables: Vec<(String, Vec<TableColumn>, FdRows)>,
    opened: usize,
    closed: usize,
    /// `(table, sql)` of every search sent.
    searched: Vec<(String, String)>,
    errors: std::collections::HashMap<String, String>,
    timeouts: std::collections::HashSet<String>,
    in_flight: usize,
    max_in_flight: usize,
    /// A search waits here (until it is cancelled or the flag is cleared).
    hold: bool,
    /// How long a search takes, so that two lanes overlap.
    delay_ms: u64,
    /// The next this many sessions cannot be opened.
    refuse_sessions: usize,
}

type FdState = std::sync::Arc<std::sync::Mutex<FdServer>>;

struct FdSession(FdState);

impl FindSession for FdSession {
    fn tables(&mut self) -> Result<Vec<String>, String> {
        Ok(self.0.lock().unwrap().tables.iter().map(|(name, ..)| name.clone()).collect())
    }

    fn columns(&mut self, table: &str) -> Result<Option<Vec<TableColumn>>, String> {
        Ok(self.0.lock().unwrap().tables.iter().find(|(name, ..)| name == table).map(|(_, columns, _)| columns.clone()))
    }

    fn search(&mut self, table: &str, sql: &str, control: &ApplyControl, _timeout: std::time::Duration) -> Result<FdRows, SearchFail> {
        {
            let mut state = self.0.lock().unwrap();
            state.searched.push((table.to_owned(), sql.to_owned()));
            state.in_flight += 1;
            state.max_in_flight = state.max_in_flight.max(state.in_flight);
        }
        let outcome = (|| {
            let started = std::time::Instant::now();
            loop {
                if control.is_cancelled() {
                    return Err(SearchFail::Cancelled);
                }
                let (hold, delay) = {
                    let state = self.0.lock().unwrap();
                    (state.hold, state.delay_ms)
                };
                if !hold && started.elapsed() >= std::time::Duration::from_millis(delay) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
            let state = self.0.lock().unwrap();
            if state.timeouts.contains(table) {
                return Err(SearchFail::TimedOut);
            }
            if let Some(message) = state.errors.get(table) {
                return Err(SearchFail::Failed(message.clone()));
            }
            Ok(state.tables.iter().find(|(name, ..)| name == table).map(|(.., rows)| rows.clone()).unwrap_or_default())
        })();
        self.0.lock().unwrap().in_flight -= 1;
        outcome
    }
}

impl Drop for FdSession {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
}

fn fd_column(name: &str, data_type: &str, primary_key: bool) -> TableColumn {
    TableColumn { name: name.into(), data_type: data_type.into(), nullable: true, primary_key, ..TableColumn::default() }
}

fn fd_row(values: &[Option<&str>]) -> Vec<Option<String>> {
    values.iter().map(|value| value.map(str::to_owned)).collect()
}

/// customers (2 hits) and orders (1 hit) have rows; products has none; notes has no primary key; logs has nothing to search.
fn fd_server() -> FdState {
    let keyed = |text: &[&str]| -> Vec<TableColumn> { std::iter::once(fd_column("id", "integer", true)).chain(text.iter().map(|name| fd_column(name, "text", false))).collect() };
    let server = FdServer { tables: vec![
        ("customers".into(), keyed(&["name", "email"]), vec![fd_row(&[Some("12"), Some("Acme Corporation"), None]), fd_row(&[Some("48"), Some("Zed"), Some("billing@acme.example")])]),
        ("events".into(), keyed(&["payload"]), Vec::new()),
        ("logs".into(), vec![fd_column("id", "integer", true), fd_column("created", "timestamp", false)], Vec::new()),
        ("notes".into(), vec![fd_column("note", "text", false)], vec![fd_row(&[Some("acme says hi")])]),
        ("orders".into(), keyed(&["note"]), vec![fd_row(&[Some("3021"), Some("Deliver to the Acme dock")])]),
        ("products".into(), keyed(&["title"]), Vec::new()),
    ], ..FdServer::default() };
    std::sync::Arc::new(std::sync::Mutex::new(server))
}

fn fd_wire(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, server: &FdState) {
    let server = server.clone();
    app.update(visual, |this, _| {
        this.find_data_injected = Some(std::sync::Arc::new(move |_: &crate::app::data_transfer::Namespace| -> Result<Box<dyn FindSession>, String> {
            let mut state = server.lock().unwrap();
            if state.refuse_sessions > 0 {
                state.refuse_sessions -= 1;
                return Err("could not connect".to_owned());
            }
            state.opened += 1;
            drop(state);
            Ok(Box::new(FdSession(server.clone())))
        }) as std::sync::Arc<InjectedFind>);
    });
}

fn fd_schema(name: &str) -> NavigatorNodeId {
    NavigatorNodeId::Schema { connection: OA_PG.into(), database: "warehouse".into(), schema: name.into() }
}

struct FdRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    server: FdState,
}

/// The PostgreSQL fixture with the scripted server wired in.
fn fd_rig(cx: &mut TestAppContext) -> FdRig<'_> {
    let (app, visual, _, _) = oa_pg(cx);
    let server = fd_server();
    fd_wire(&app, visual, &server);
    FdRig { app, visual, server }
}

impl FdRig<'_> {
    fn view(&mut self) -> gpui::Entity<crate::app::find_data::FindDataView> {
        self.app.read_with(self.visual, |this, _| this.find_datas.values().next().cloned().expect("a Find Data tab is open"))
    }

    fn snapshot(&mut self) -> Snapshot {
        let view = self.view();
        view.read_with(self.visual, |view, cx| view.snapshot(cx))
    }

    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    fn open(&mut self) {
        oa_menu_on(&self.app, self.visual, &fd_schema("public"), "object-menu-find-data");
        let view = self.view();
        wait_until(self.visual, "the tables to be read", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).tables_loading));
        settle(self.visual);
    }

    fn type_text(&mut self, text: &str) {
        self.click("find-text");
        self.visual.simulate_input(text);
        settle(self.visual);
    }

    fn wait_finished(&mut self) {
        let view = self.view();
        wait_until(self.visual, "the search to end", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).searching));
        settle(self.visual);
    }

    fn find(&mut self, text: &str) {
        self.type_text(text);
        self.click("find-run");
        self.wait_finished();
    }

    fn sql_of(&self, table: &str) -> Option<String> {
        self.server.lock().unwrap().searched.iter().find(|(name, _)| name == table).map(|(_, sql)| sql.clone())
    }

    fn table_tabs(&mut self) -> Vec<(String, String, String)> {
        self.app.read_with(self.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.query_mode.is_table_data()).map(|tab| (tab.collection.clone(), tab.applied_where.clone(), tab.table_where.clone())).collect())
    }

    fn double_click(&mut self, selector: &'static str) {
        let center = self.visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is drawn")).center();
        double_click(self.visual, center);
    }
}

// ---- offering it ---------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_schema_menu_and_the_palette_command_open_a_find_data_tab_that_reads_the_tables(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    let (kind, connection) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.connection_id.clone())
    });
    assert_eq!((kind, connection.as_str()), (TabKind::FindData, OA_PG));
    for selector in ["find-data-view", "find-text", "find-run", "find-cancel", "find-mode", "find-case", "find-json", "find-connection", "find-namespace", "find-tables", "find-empty"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // At this width the scope controls are one row: the mode, the connection, the schema and the tables button share a top edge.
    let top = |rig: &mut FdRig<'_>, selector: &'static str| rig.visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}")).origin.y.as_f32();
    let mode = top(&mut rig, "find-mode");
    for selector in ["find-connection", "find-namespace", "find-tables", "find-case", "find-json"] {
        let y = top(&mut rig, selector);
        assert!((y - mode).abs() < 8.0, "{selector} is on the row of the mode ({y} against {mode})");
    }
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.namespace.map(|namespace| (namespace.database, namespace.schema)), Some(("warehouse".to_owned(), "public".to_owned())));
    assert_eq!(snapshot.tables.iter().map(|(name, on)| (name.as_str(), *on)).collect::<Vec<_>>(), [("customers", true), ("events", true), ("logs", true), ("notes", true), ("orders", true), ("products", true)]);
    // The tables were read on a session of their own, and it is let go of; nothing was searched.
    let state = rig.server.lock().unwrap();
    assert_eq!((state.opened, state.closed, state.searched.len()), (1, 1, 0));
    drop(state);
    // Offered where it can search: a schema, not a Redis or Mongo connection, and not a table row.
    assert!(rig.app.read_with(rig.visual, |this, _| {
        !this.find_data_supported(crate::ui_fixture::MONGO_ID)
            && !this.object_menu_items(&NavigatorNodeId::Database { connection: crate::ui_fixture::MONGO_ID.into(), database: "sample".into() }).contains(&crate::app::object_actions::ObjectMenuItem::FindData)
            && !this.object_menu_items(&oa_pg_object("orders")).contains(&crate::app::object_actions::ObjectMenuItem::FindData)
            && this.object_menu_items(&fd_schema("public")).contains(&crate::app::object_actions::ObjectMenuItem::FindData)
    }));
    // The palette command: the schema selected in the navigator.
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tabs().iter().map(|tab| tab.id).collect::<Vec<_>>().into_iter().for_each(|id| this.close_tab(id, cx));
        this.navigator.select(fd_schema("public"));
    });
    assert!(rig.app.read_with(rig.visual, |this, _| this.find_datas.is_empty()), "closing the tab drops its view");
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::FindData.run(this, window, cx)));
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().kind), TabKind::FindData);
}

#[gpui::test]
fn the_palette_lists_find_data_in_database_and_enter_opens_it_on_the_selected_schema(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    cx.update(|cx| cx.set_reduce_motion(true));
    let (app, visual) = palette_app(cx);
    let server = fd_server();
    fd_wire(&app, visual, &server);
    let mut rig = FdRig { app, visual, server };
    rig.app.update(rig.visual, |this, _| this.navigator.select(fd_schema("public")));
    palette_open(rig.visual);
    palette_type(rig.visual, "find data in");
    let found = palette_snapshot(&rig.app, rig.visual);
    assert_eq!(palette_titles(&found, "Actions").first().map(String::as_str), Some("Find Data in Database"), "{found:?}");
    rig.visual.simulate_keystrokes("enter");
    palette_settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().kind), TabKind::FindData);
    let view = rig.view();
    wait_until(rig.visual, "the tables to be read", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).tables_loading));
    assert_eq!(rig.snapshot().namespace.map(|namespace| namespace.schema), Some("public".to_owned()));
}

// ---- searching -------------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn typing_a_text_and_pressing_find_lists_the_hits_grouped_by_table_with_their_progress(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    rig.server.lock().unwrap().delay_ms = 25;
    rig.find("acme");
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.text, "acme");
    assert_eq!(snapshot.phase, "Done");
    assert_eq!((snapshot.searched, snapshot.total, snapshot.hits), (6, 6, 4));
    // Tables with nothing found are not listed; the others are, with their hits.
    let mut groups: Vec<(String, usize)> = snapshot.groups.iter().map(|(table, hits, error)| (table.clone(), *hits + usize::from(error.is_some()))).collect();
    groups.sort();
    assert_eq!(groups, [("customers".to_owned(), 2), ("notes".to_owned(), 1), ("orders".to_owned(), 1)]);
    assert_eq!(snapshot.rows, 3 + 4, "a header per table and a row per hit");
    for row in 0..snapshot.rows {
        let hit: &'static str = Box::leak(format!("find-hit-{row}").into_boxed_str());
        let header: &'static str = Box::leak(format!("find-header-{row}").into_boxed_str());
        assert!(rig.visual.debug_bounds(hit).is_some() || rig.visual.debug_bounds(header).is_some(), "row {row} is drawn");
    }
    assert!(rig.visual.debug_bounds("find-progress").is_some());
    // The statement of each table: read-only, the dialect's predicate, the literal escaped, limited.
    let sql = rig.sql_of("customers").unwrap();
    assert_eq!(sql, "SELECT \"id\", \"name\", \"email\"\nFROM \"public\".\"customers\"\nWHERE \"name\" ILIKE '%acme%' ESCAPE '!'\n   OR \"email\" ILIKE '%acme%' ESCAPE '!'\nLIMIT 50");
    assert!(rig.sql_of("logs").is_none(), "a table with nothing to search for gets no statement");
    // Two sessions at most, both let go of at the end.
    let state = rig.server.lock().unwrap();
    assert_eq!(state.max_in_flight, 2, "two tables are searched at once");
    assert_eq!(state.searched.len(), 5);
    assert_eq!(state.opened, 1 + 2);
    assert_eq!(state.closed, state.opened, "every session is let go of");
}

#[gpui::test]
fn the_mode_select_the_case_box_and_the_json_box_change_the_statement_and_regex_is_only_offered_where_the_server_has_it(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    // The Select: opens with the four modes under Contains, applies Regex, closes, reopens on it.
    rig.click("find-mode");
    assert_eq!(open_menu_pitch(rig.visual, "find-mode", 120.0, false, SELECT_ITEM_PITCH), Some(OpenMenu { rows: 4, cursor: Some(0) }));
    click_select_option(rig.visual, "find-mode", 22.0, 3);
    assert_eq!(rig.snapshot().mode, crate::app::find_data::sql::MatchMode::Regex);
    assert_eq!(open_menu_pitch(rig.visual, "find-mode", 120.0, false, SELECT_ITEM_PITCH), None, "choosing closes it");
    rig.click("find-mode");
    assert_eq!(open_menu_pitch(rig.visual, "find-mode", 120.0, false, SELECT_ITEM_PITCH), Some(OpenMenu { rows: 4, cursor: Some(3) }));
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    rig.click("find-case");
    rig.find("^ac.e");
    assert!(rig.snapshot().case_sensitive);
    assert!(rig.sql_of("customers").unwrap().contains("\"name\" ~ '^ac.e'"), "{:?}", rig.sql_of("customers"));
    // Whole word, case-insensitive: a word boundary.
    rig.click("find-case");
    rig.click("find-mode");
    open_menu_pitch(rig.visual, "find-mode", 120.0, false, SELECT_ITEM_PITCH);
    click_select_option(rig.visual, "find-mode", 22.0, 1);
    rig.server.lock().unwrap().searched.clear();
    rig.click("find-run");
    rig.wait_finished();
    assert!(rig.sql_of("customers").unwrap().contains("\"name\" ~* '\\y\\^ac\\.e\\y'"), "{:?}", rig.sql_of("customers"));
    // SQLite has no regular expressions: its connection's Select does not offer one.
    rig.app.update(rig.visual, |this, cx| {
        this.saved_connections.push(SavedConnection {
            id: uuid::Uuid::new_v4(),
            name: "Local file".into(),
            uri: "sqlite:///tmp/local.db".into(),
            kind: ConnectionKind::Sqlite,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        });
        cx.notify();
    });
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tabs().iter().map(|tab| tab.id).collect::<Vec<_>>().into_iter().for_each(|id| this.close_tab(id, cx));
    });
    rig.open();
    rig.click("find-connection");
    let names = rig.snapshot().connection;
    assert!(!names.is_empty());
    let rows = open_menu_pitch(rig.visual, "find-connection", 150.0, false, SELECT_ITEM_PITCH).map(|menu| menu.rows).unwrap_or(0);
    assert!(rows >= 2, "{rows}");
    let sqlite = rig.app.read_with(rig.visual, |this, _| this.find_data_connections().iter().position(|connection| connection.name == "Local file").unwrap());
    click_select_option(rig.visual, "find-connection", 22.0, sqlite);
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.connection, "Local file");
    assert_eq!(snapshot.modes.len(), 3, "{:?}", snapshot.modes);
    assert!(!snapshot.modes.contains(&crate::app::find_data::sql::MatchMode::Regex));
    assert_eq!(snapshot.mode, crate::app::find_data::sql::MatchMode::Contains, "a regex that is not offered falls back");
}

#[gpui::test]
fn the_table_filter_limits_what_is_searched(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    assert!(rig.visual.debug_bounds("find-tables-panel").is_none());
    rig.click("find-tables");
    for selector in ["find-tables-panel", "find-all", "find-none", "find-table-0", "find-table-5"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // None, then check customers (row 0) only.
    rig.click("find-none");
    assert!(rig.snapshot().tables.iter().all(|(_, on)| !on));
    rig.type_text("acme");
    rig.click("find-run");
    let snapshot = rig.snapshot();
    assert!(snapshot.notice.is_some_and(|(text, failed)| failed && text.contains("at least one")), "nothing checked: asked to check one");
    assert!(rig.server.lock().unwrap().searched.is_empty());
    rig.click("find-table-0");
    assert_eq!(rig.snapshot().tables.iter().filter(|(_, on)| *on).map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["customers"]);
    rig.click("find-run");
    rig.wait_finished();
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.searched, snapshot.total), (1, 1));
    assert_eq!(rig.server.lock().unwrap().searched.iter().map(|(table, _)| table.clone()).collect::<Vec<_>>(), ["customers"]);
    // All again.
    rig.click("find-all");
    assert!(rig.snapshot().tables.iter().all(|(_, on)| *on));
}

// ---- cancelling ----------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn cancel_stops_the_search_after_the_statements_in_flight_and_lets_go_of_the_sessions(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    rig.server.lock().unwrap().hold = true;
    rig.type_text("acme");
    rig.click("find-run");
    let server = rig.server.clone();
    wait_until(rig.visual, "both lanes to be searching", |_| server.lock().unwrap().in_flight == 2);
    assert!(rig.snapshot().searching);
    rig.click("find-cancel");
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.phase, "Cancelled");
    assert!(!snapshot.searching);
    // The statements in flight end by themselves and the sessions go; no further table started.
    wait_until(rig.visual, "the sessions to be let go", |_| {
        let state = server.lock().unwrap();
        state.in_flight == 0 && state.closed == state.opened
    });
    assert_eq!(server.lock().unwrap().searched.len(), 2, "only the two in flight were started");
    assert!(rig.visual.debug_bounds("find-progress").is_some());
    // Find works again.
    server.lock().unwrap().hold = false;
    rig.click("find-run");
    rig.wait_finished();
    assert_eq!(rig.snapshot().phase, "Done");
}

#[gpui::test]
fn closing_the_tab_cancels_the_search(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    rig.server.lock().unwrap().hold = true;
    rig.type_text("acme");
    rig.click("find-run");
    let server = rig.server.clone();
    wait_until(rig.visual, "the searches to start", |_| server.lock().unwrap().in_flight == 2);
    let tab = rig.app.read_with(rig.visual, |this, _| *this.find_datas.keys().next().unwrap());
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    assert!(rig.app.read_with(rig.visual, |this, _| this.find_datas.is_empty()));
    wait_until(rig.visual, "the sessions to be let go", |_| {
        let state = server.lock().unwrap();
        state.in_flight == 0 && state.closed == state.opened
    });
    assert_eq!(server.lock().unwrap().searched.len(), 2, "nothing more was started");
}

// ---- Production -----------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_production_connection_asks_first_and_is_searched_one_table_at_a_time(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.app.update(rig.visual, |this, _| {
        this.connection_policy.set_profile(OA_PG, engine_connect::profile::ConnectionProfile { type_id: engine_connect::profile::PRODUCTION.into(), ..Default::default() });
    });
    rig.open();
    rig.server.lock().unwrap().delay_ms = 15;
    rig.type_text("acme");
    rig.click("find-run");
    // The question is asked; nothing is searched until it is answered.
    assert!(rig.visual.debug_bounds("find-confirm-subject").is_some(), "the confirmation is shown");
    assert!(rig.visual.debug_bounds("find-confirm-run").is_some() && rig.visual.debug_bounds("find-confirm-cancel").is_some());
    assert!(!rig.snapshot().searching);
    assert!(rig.server.lock().unwrap().searched.is_empty());
    rig.click("find-confirm-cancel");
    assert!(rig.visual.debug_bounds("find-confirm-subject").is_none());
    assert!(rig.server.lock().unwrap().searched.is_empty(), "declined: nothing was searched");
    rig.click("find-run");
    rig.click("find-confirm-run");
    rig.wait_finished();
    assert_eq!(rig.snapshot().phase, "Done");
    let state = rig.server.lock().unwrap();
    assert_eq!(state.max_in_flight, 1, "one table at a time");
    assert_eq!(state.searched.len(), 5);
    assert_eq!(state.opened, 1 + 1, "one session for the search");
    assert_eq!(state.closed, state.opened);
}

// ---- failing ---------------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_table_that_fails_or_times_out_shows_why_under_its_name_and_the_search_goes_on(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    {
        let mut state = rig.server.lock().unwrap();
        state.errors.insert("orders".into(), "permission denied for table orders".into());
        state.timeouts.insert("events".into());
    }
    rig.find("acme");
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.phase, "Done");
    assert_eq!((snapshot.searched, snapshot.total), (6, 6), "every table was tried");
    let mut groups = snapshot.groups.clone();
    groups.sort();
    assert_eq!(
        groups,
        [
            ("customers".to_owned(), 2, None),
            ("events".to_owned(), 0, Some("Timed out after 5 s.".to_owned())),
            ("notes".to_owned(), 1, None),
            ("orders".to_owned(), 0, Some("permission denied for table orders".to_owned())),
        ]
    );
    // Inline: an error line under the table's header, and the tables after it were searched.
    let errors = (0..snapshot.rows).filter(|row| rig.visual.debug_bounds(Box::leak(format!("find-error-{row}").into_boxed_str())).is_some()).count();
    assert_eq!(errors, 2);
    assert_eq!(rig.snapshot().hits, 3);
}

// ---- opening a hit --------------------------------------------------------------------------------------------------------------

/// The index of the list row of the hit `n` of the table `table` (the rows are in the order the tables answered).
fn fd_hit_row(rig: &mut FdRig<'_>, table: &str, n: usize) -> usize {
    let snapshot = rig.snapshot();
    let mut at = 0;
    for (name, hits, error) in &snapshot.groups {
        if name == table {
            return at + 1 + n;
        }
        at += 1 + hits + usize::from(error.is_some());
    }
    panic!("{table} has hits");
}

#[gpui::test]
fn double_clicking_a_hit_opens_its_table_filtered_by_primary_key_and_enter_does_too(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    rig.find("acme");
    // The table has a tab with no filter: it is the one that gets the row's.
    rig.app.update(rig.visual, |this, _| this.open_sql_table_tab("customers", OA_PG, "warehouse", "public", "customers"));
    let find = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::FindData).unwrap().id);
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(find, cx));
    settle(rig.visual);
    let row = fd_hit_row(&mut rig, "customers", 1);
    let selector: &'static str = Box::leak(format!("find-hit-{row}").into_boxed_str());
    rig.double_click(selector);
    let tabs = rig.table_tabs();
    assert_eq!(tabs, [("customers".to_owned(), "\"id\" = 48".to_owned(), "\"id\" = 48".to_owned())], "the second customer, by its key, in the tab that had no filter");
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().kind), TabKind::Query);
    // Back in the search: a click selects, Enter opens; the tab now has a filter, so another row opens a new tab.
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(find, cx));
    settle(rig.visual);
    let first: &'static str = Box::leak(format!("find-hit-{}", fd_hit_row(&mut rig, "customers", 0)).into_boxed_str());
    rig.click(first);
    assert_eq!(rig.snapshot().selected, Some(fd_hit_row(&mut rig, "customers", 0)));
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    let mut tabs = rig.table_tabs();
    tabs.sort();
    assert_eq!(tabs.len(), 2, "{tabs:?}");
    assert_eq!(tabs[0].1, "\"id\" = 12");
    assert_eq!(tabs[1].1, "\"id\" = 48", "the first one is as it was");
    // The same row again: its tab is shown, not a third.
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(find, cx));
    settle(rig.visual);
    rig.double_click(first);
    assert_eq!(rig.table_tabs().len(), 2);
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(find, cx));
    settle(rig.visual);
    // A table without a primary key: the value of the cell that matched.
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(find, cx));
    settle(rig.visual);
    let notes: &'static str = Box::leak(format!("find-hit-{}", fd_hit_row(&mut rig, "notes", 0)).into_boxed_str());
    rig.double_click(notes);
    assert!(rig.table_tabs().contains(&("notes".to_owned(), "\"note\" = 'acme says hi'".to_owned(), "\"note\" = 'acme says hi'".to_owned())), "{:?}", rig.table_tabs());
}

#[gpui::test]
fn a_table_tab_that_has_a_filter_of_the_users_is_left_alone_and_the_row_opens_in_a_new_tab(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    rig.find("acme");
    // The user's own tab of customers, with a WHERE of theirs.
    let (tab, _) = rig.app.update(rig.visual, |this, _| this.open_sql_table_tab("customers", OA_PG, "warehouse", "public", "customers"));
    rig.app.update(rig.visual, |this, _| {
        let tab = this.workspace.tab_mut(tab).unwrap();
        tab.applied_where = "country = 'VN'".into();
        tab.table_where = "country = 'VN'".into();
    });
    let find = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::FindData).unwrap().id);
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(find, cx));
    settle(rig.visual);
    let row = fd_hit_row(&mut rig, "customers", 0);
    let selector: &'static str = Box::leak(format!("find-hit-{row}").into_boxed_str());
    rig.double_click(selector);
    let mut tabs = rig.table_tabs();
    tabs.sort();
    assert_eq!(
        tabs,
        [
            ("customers".to_owned(), "\"id\" = 12".to_owned(), "\"id\" = 12".to_owned()),
            ("customers".to_owned(), "country = 'VN'".to_owned(), "country = 'VN'".to_owned()),
        ],
        "a new tab; the user's filter stays"
    );
}

#[gpui::test]
fn copy_sql_copies_the_select_of_a_table_and_shows_it(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    rig.find("50%_off");
    // The literal is escaped for LIKE (wildcards and the escape character), and it is what is copied.
    assert!(rig.snapshot().sql_shown.is_none());
    let selector: &'static str = Box::leak(format!("find-copy-{}", 0).into_boxed_str());
    assert!(rig.visual.debug_bounds(selector).is_some(), "a header with a Copy SQL button");
    rig.click(selector);
    let copied = rig.visual.read_from_clipboard().and_then(|item| item.text()).unwrap();
    assert!(copied.starts_with("SELECT \"") && copied.ends_with("LIMIT 50;") && copied.contains("'%50!%!_off%'"), "{copied}");
    assert_eq!(rig.snapshot().sql_shown.as_deref(), Some(copied.as_str()));
    assert!(rig.visual.debug_bounds("find-sql").is_some());
}

// ---- many tables ---------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_search_with_hundreds_of_tables_draws_only_the_rows_in_view(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        state.tables = (0..400)
            .map(|n| (format!("table_{n:03}"), vec![fd_column("id", "integer", true), fd_column("name", "text", false)], vec![fd_row(&[Some("1"), Some("an acme row")]), fd_row(&[Some("2"), Some("acme again")])]))
            .collect();
    }
    rig.open();
    assert_eq!(rig.snapshot().tables.len(), 400);
    rig.find("acme");
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.searched, snapshot.hits, snapshot.rows), (400, 800, 1200));
    assert!(rig.visual.debug_bounds("find-header-0").is_some());
    assert!(rig.visual.debug_bounds("find-hit-900").is_none(), "a row far out of view is not built");
    let state = rig.server.lock().unwrap();
    assert_eq!(state.closed, state.opened);
}

// ---- the form ------------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_regex_that_does_not_compile_is_refused_at_the_input_before_any_session_opens(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    rig.click("find-mode");
    open_menu_pitch(rig.visual, "find-mode", 120.0, false, SELECT_ITEM_PITCH);
    click_select_option(rig.visual, "find-mode", 22.0, 3);
    rig.type_text("(");
    rig.click("find-run");
    let snapshot = rig.snapshot();
    assert!(snapshot.input_error.as_deref().is_some_and(|error| error.contains("regular expression")), "{snapshot:?}");
    assert!(rig.visual.debug_bounds("find-input-error").is_some(), "said under the input");
    assert_eq!(rig.server.lock().unwrap().opened, 1, "only the table list was read");
    assert!(!snapshot.searching);
    // Typing again clears it, and a good pattern searches.
    rig.type_text("x");
    assert!(rig.snapshot().input_error.is_none());
    rig.click("find-text");
    rig.visual.simulate_keystrokes("secondary-a");
    rig.visual.simulate_input("^ac");
    settle(rig.visual);
    rig.click("find-run");
    rig.wait_finished();
    assert_eq!(rig.snapshot().phase, "Done");
    // An empty text is said at the input too.
    rig.click("find-text");
    rig.visual.simulate_keystrokes("secondary-a backspace");
    settle(rig.visual);
    rig.click("find-run");
    assert!(rig.snapshot().input_error.is_some() && rig.visual.debug_bounds("find-input-error").is_some());
}

#[gpui::test]
fn the_table_list_has_a_name_filter_sizes_to_the_names_and_scrolls_within_a_cap(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        let long = "a_table_whose_name_is_very_long_".repeat(5);
        state.tables.push((long, vec![fd_column("id", "integer", true), fd_column("name", "text", false)], Vec::new()));
        for n in 0..60 {
            state.tables.push((format!("zz_table_{n:02}"), vec![fd_column("id", "integer", true)], Vec::new()));
        }
    }
    rig.open();
    rig.click("find-tables");
    // Capped, with a scroll: the far rows are not built.
    let panel = rig.visual.debug_bounds("find-tables-panel").unwrap();
    assert!(panel.size.height.as_f32() <= 36.0 + 240.0 + 2.0, "{:?}", panel.size);
    assert!(rig.visual.debug_bounds("find-table-60").is_none(), "a row far out of view is not built");
    // Each row is as wide as its name, the very long one cut at the cap.
    let name = rig.visual.debug_bounds("find-table-1").unwrap();
    assert!(name.size.width.as_f32() < 260.0, "{:?}", name.size);
    // The filter: a few letters of a name.
    rig.click("find-tables-filter");
    rig.visual.simulate_input("ZZ_TABLE_0");
    settle(rig.visual);
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.tables_shown.len(), 10, "{:?}", snapshot.tables_shown);
    assert!(snapshot.tables_shown.iter().all(|name| name.starts_with("zz_table_0")));
    // None / All act on what is shown.
    rig.click("find-none");
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.tables.iter().filter(|(_, on)| !on).count(), 10);
    assert!(snapshot.tables.iter().find(|(name, _)| name == "customers").unwrap().1, "a table the filter hides is untouched");
    rig.click("find-all");
    assert!(rig.snapshot().tables.iter().all(|(_, on)| *on));
}

#[gpui::test]
fn a_lane_that_cannot_open_its_session_leaves_the_tables_to_the_other_and_a_search_with_no_session_fails_and_ends(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    rig.server.lock().unwrap().refuse_sessions = 1;
    rig.find("acme");
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.phase.as_str(), snapshot.searched, snapshot.hits), ("Done", 6, 4), "the other lane did all of it: {snapshot:?}");
    // No session at all: the search says why, and is over (Find works again, the lanes are let go of).
    rig.server.lock().unwrap().refuse_sessions = 2;
    rig.click("find-run");
    rig.wait_finished();
    let snapshot = rig.snapshot();
    assert!(snapshot.phase.starts_with("Failed") && snapshot.phase.contains("could not connect"), "{snapshot:?}");
    assert_eq!(snapshot.lanes, 0, "nothing is left to cancel");
    assert!(rig.visual.debug_bounds("find-empty").is_some());
    rig.click("find-run");
    rig.wait_finished();
    assert_eq!(rig.snapshot().phase, "Done");
}

#[gpui::test]
fn a_table_headers_copy_button_keeps_clear_of_the_hits_scrollbar(cx: &mut TestAppContext) {
    let mut rig = fd_rig(cx);
    rig.open();
    rig.find("acme");
    set_scrollbar_mode(rig.visual, gpui_component::scroll::ScrollbarMode::Always);
    rig.visual.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(330.0)));
    settle(rig.visual);
    let rows: usize = rig.snapshot().groups.iter().map(|(_, hits, error)| 1 + hits + usize::from(error.is_some())).sum();
    let last: &'static str = d3_sel(format!("find-hit-{}", rows - 1));
    let status = rig.visual.debug_bounds("find-header-0").expect("the first table's header");
    assert!(rig.visual.debug_bounds(last).is_none_or(|last| last.bottom() > gpui::px(330.0)), "the hits overflow: {status:?}");
    rig.visual.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new())));
    click_right_edge(rig.visual, "find-copy-0");
    let copied = rig.visual.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
    assert!(copied.starts_with("SELECT"), "the statement was copied: {copied:?}");
}
