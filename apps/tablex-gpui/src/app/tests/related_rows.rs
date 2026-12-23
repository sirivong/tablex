// "Related rows" under the Row tab of a table-data tab (the PostgreSQL fixture's `orders`, keys as in `fk_nav`): the rows the
// selected row's keys point at, the counts of the rows that point at it (over a scripted session that logs what it is sent),
// and the click that opens them. Nothing is sent while the section is not on screen. Row 2 is `customer-002` / `active`, id 3.

use crate::app::find_data::{FindSession, InjectedFind, SearchFail};
use crate::app::results::related_rows::{Section, DEBOUNCE};
use crate::app::structure_edit::apply::ApplyControl;

#[derive(Default)]
struct RrServer {
    sent: Vec<String>,
    /// Sessions opened and let go of.
    opened: usize,
    closed: usize,
    /// A statement waits here until it is cancelled or the flag is cleared.
    hold: bool,
    cancelled: usize,
}

type RrState = std::sync::Arc<std::sync::Mutex<RrServer>>;

struct RrSession(RrState);

impl FindSession for RrSession {
    fn tables(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn columns(&mut self, _table: &str) -> Result<Option<Vec<TableColumn>>, String> {
        Ok(None)
    }

    fn search(&mut self, _table: &str, sql: &str, control: &ApplyControl, _timeout: std::time::Duration) -> Result<Vec<Vec<Option<String>>>, SearchFail> {
        self.0.lock().unwrap().sent.push(sql.to_owned());
        while self.0.lock().unwrap().hold {
            if control.is_cancelled() {
                self.0.lock().unwrap().cancelled += 1;
                return Err(SearchFail::Cancelled);
            }
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        if sql.contains("\"audit\"") {
            return Err(SearchFail::Failed("permission denied for table audit".into()));
        }
        let count = if sql.contains("order_lines") { "3" } else if sql.contains("payments") { "1001" } else { "1" };
        Ok(vec![vec![Some(count.to_owned())]])
    }
}

impl Drop for RrSession {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
}

fn rr_props() -> TableProperties {
    fk_props(
        vec![fk_key("orders_name_fk", "public.orders", &["name"], "public.customers", &["name"])],
        vec![
            fk_key("lines_order_fk", "public.order_lines", &["order_id"], "public.orders", &["id"]),
            fk_key("payments_order_fk", "public.payments", &["order_id"], "public.orders", &["id"]),
            fk_key("audit_order_fk", "crm.audit", &["order_id"], "public.orders", &["id"]),
        ],
    )
}

fn rr_app(cx: &mut TestAppContext, props: TableProperties) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, u64, RrState) {
    let (app, visual, tab_id) = fk_app(cx, props);
    let server = RrState::default();
    let shared = server.clone();
    app.update(visual, |this, _| {
        this.find_data_injected = Some(std::sync::Arc::new(move |_: &crate::app::data_transfer::Namespace| -> Result<Box<dyn FindSession>, String> {
            shared.lock().unwrap().opened += 1;
            Ok(Box::new(RrSession(shared.clone())))
        }) as std::sync::Arc<InjectedFind>);
    });
    (app, visual, tab_id, server)
}

fn rr_select(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize) {
    app.update(visual, |this, cx| {
        let tab_id = this.active_id();
        this.select_grid_cell(tab_id, CellPosition { row, column: 0 });
        this.notify_tab(tab_id, cx);
    });
    settle(visual);
}

fn rr_open(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize, panel: CellDetailTab) {
    rr_select(app, visual, row);
    app.update(visual, |this, cx| this.open_cell_detail_tab(this.active_id(), panel, cx));
    settle(visual);
}

fn rr_debounce(visual: &mut gpui::VisualTestContext) {
    visual.dispatcher.allow_parking();
    visual.executor().advance_clock(DEBOUNCE);
    visual.run_until_parked();
}

/// `(table, key, what the right end says)` of every line of the tab.
fn rr_lines(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) -> Vec<(String, String, String)> {
    app.read_with(visual, |this, _| {
        let related = &this.view(tab_id).detail_ui.related;
        match &related.section {
            Some(Section::Lines(lines)) => lines.iter().map(|line| (line.table.to_string(), line.key.to_string(), related.status(line).0.to_string())).collect(),
            Some(Section::Note(note)) => vec![(note.to_string(), String::new(), String::new())],
            None => Vec::new(),
        }
    })
}

fn rr_counted(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) {
    wait_until(visual, "the counts", |visual| !rr_lines(app, visual, tab_id).iter().any(|(.., status)| status == "Counting…"));
    settle(visual);
}

fn rr_sent(server: &RrState) -> Vec<String> {
    server.lock().unwrap().sent.clone()
}

fn rr_line(table: &str, key: &str, status: &str) -> (String, String, String) {
    (table.into(), key.into(), status.into())
}

#[gpui::test]
fn the_row_tab_names_the_referenced_row_and_counts_the_rows_that_point_here(cx: &mut TestAppContext) {
    let (app, visual, tab_id, server) = rr_app(cx, rr_props());
    rr_open(&app, visual, 2, CellDetailTab::Row);
    // The referenced row needs no query; the counts wait for the selection to rest.
    assert_eq!(
        rr_lines(&app, visual, tab_id),
        [rr_line("customers", "name = customer-002", ""), rr_line("order_lines", "", "Counting…"), rr_line("payments", "", "Counting…"), rr_line("crm.audit", "", "Counting…")]
    );
    assert!(rr_sent(&server).is_empty());
    rr_debounce(visual);
    rr_counted(&app, visual, tab_id);
    let counted: Vec<String> = rr_lines(&app, visual, tab_id).into_iter().map(|(.., status)| status).collect();
    assert_eq!(counted, ["", "3 rows", "1000+ rows", "permission denied for table audit"]);
    assert_eq!(rr_sent(&server)[0], "SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM \"public\".\"order_lines\" WHERE \"order_id\" = 3 LIMIT 1001) AS s");
    assert_eq!((rr_sent(&server).len(), server.lock().unwrap().opened), (3, 1), "one session for the three");
    for selector in ["related-rows", "related-row-0", "related-row-1", "related-row-2", "related-row-3"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // Another row and back: the first row's counts are kept, the refused one is asked again, on the same session.
    rr_select(&app, visual, 1);
    rr_debounce(visual);
    rr_counted(&app, visual, tab_id);
    assert_eq!(rr_sent(&server).len(), 6);
    rr_select(&app, visual, 2);
    rr_debounce(visual);
    rr_counted(&app, visual, tab_id);
    assert_eq!(rr_sent(&server).len(), 7, "only `audit`: {:?}", rr_sent(&server));
    assert_eq!(rr_lines(&app, visual, tab_id)[1].2, "3 rows");
    // Refresh loads the page again (and closes the panel): opened on the row again, everything is counted again.
    app.update(visual, |this, cx| this.run_tab_query(tab_id, cx));
    settle(visual);
    rr_open(&app, visual, 2, CellDetailTab::Row);
    rr_debounce(visual);
    rr_counted(&app, visual, tab_id);
    assert_eq!(rr_sent(&server).len(), 10, "{:?}", rr_sent(&server));
}

#[gpui::test]
fn a_click_on_a_line_opens_those_rows(cx: &mut TestAppContext) {
    let (app, visual, tab_id, _server) = rr_app(cx, rr_props());
    rr_open(&app, visual, 2, CellDetailTab::Row);
    rr_debounce(visual);
    rr_counted(&app, visual, tab_id);
    for (selector, expected) in [("related-row-0", ("customers", "\"name\" = 'customer-002'")), ("related-row-1", ("order_lines", "\"order_id\" = 3"))] {
        app.update(visual, |this, cx| {
            this.workspace.activate_tab(tab_id);
            this.notify_chrome(cx);
        });
        settle(visual);
        fk_click(visual, selector);
        let (id, collection, schema, filter) = fk_active(&app, visual);
        assert_ne!(id, tab_id);
        assert_eq!((collection.as_str(), schema.as_deref(), filter.as_str()), (expected.0, Some("public"), expected.1));
    }
}

#[gpui::test]
fn a_section_that_is_not_on_screen_sends_no_query(cx: &mut TestAppContext) {
    let (app, visual, tab_id, server) = rr_app(cx, rr_props());
    let rest = |visual: &mut gpui::VisualTestContext| {
        rr_debounce(visual);
        std::thread::sleep(std::time::Duration::from_millis(30));
        visual.run_until_parked();
        assert_eq!(rr_sent(&server), Vec::<String>::new());
        assert_eq!(server.lock().unwrap().opened, 0);
    };
    // No panel, then the panel on another of its tabs.
    rr_select(&app, visual, 2);
    rest(visual);
    rr_open(&app, visual, 2, CellDetailTab::Details);
    rest(visual);
    // The Row tab left again before the debounce is over.
    rr_open(&app, visual, 2, CellDetailTab::Row);
    app.update(visual, |this, cx| this.open_cell_detail_tab(tab_id, CellDetailTab::Details, cx));
    settle(visual);
    rest(visual);
    // The data tab left before the debounce is over: the section is built, and nothing is sent.
    app.update(visual, |this, cx| this.open_cell_detail_tab(tab_id, CellDetailTab::Row, cx));
    settle(visual);
    app.update(visual, |this, cx| {
        let schema = crate::app::data_transfer::Namespace { connection: this.workspace.tab(tab_id).unwrap().connection_id.clone(), database: "warehouse".into(), schema: "public".into() };
        this.workspace.open_query_tab_with_metadata("other", TabMetadata { connection_id: schema.connection, database: schema.database, ..Default::default() });
        this.notify_chrome(cx);
    });
    settle(visual);
    rest(visual);
    // Back on it: now it is on screen.
    app.update(visual, |this, cx| {
        this.workspace.activate_tab(tab_id);
        this.notify_chrome(cx);
    });
    settle(visual);
    rr_debounce(visual);
    rr_counted(&app, visual, tab_id);
    assert_eq!(rr_sent(&server).len(), 3);
    // Closing the panel lets go of the session.
    app.update(visual, |this, cx| this.close_cell_detail_panel(tab_id, cx));
    settle(visual);
    wait_until(visual, "the session to close", |_| server.lock().unwrap().closed == 1);
}

#[gpui::test]
fn moving_the_selection_cancels_the_count_in_flight(cx: &mut TestAppContext) {
    let (app, visual, tab_id, server) = rr_app(cx, rr_props());
    server.lock().unwrap().hold = true;
    rr_open(&app, visual, 2, CellDetailTab::Row);
    rr_debounce(visual);
    wait_until(visual, "the first statement", |_| rr_sent(&server).len() == 1);
    rr_select(&app, visual, 1);
    wait_until(visual, "the cancel", |_| server.lock().unwrap().cancelled == 1);
    assert!(rr_sent(&server)[0].contains("= 3 "));
    server.lock().unwrap().hold = false;
    rr_debounce(visual);
    rr_counted(&app, visual, tab_id);
    let sent = rr_sent(&server);
    assert_eq!(sent.len(), 4, "the rest of the row that was left is not sent: {sent:?}");
    assert!(sent[1..].iter().all(|sql| sql.contains("\"order_id\" = 2 ")), "{sent:?}");
    assert_eq!(rr_lines(&app, visual, tab_id)[1].2, "3 rows");
}

#[gpui::test]
fn a_key_that_cannot_be_followed_says_why_and_an_unsaved_row_is_not_counted(cx: &mut TestAppContext) {
    let props = fk_props(
        vec![
            fk_key("orders_pair_fk", "public.orders", &["name", "status"], "public.pairs", &["name", "status"]),
            fk_key("orders_ghost_fk", "public.orders", &["ghost"], "public.ghosts", &["id"]),
        ],
        vec![fk_key("lines_status_fk", "public.order_lines", &["status"], "public.orders", &["status"])],
    );
    let (app, visual, tab_id, server) = rr_app(cx, props);
    // Row 0 has no status.
    rr_open(&app, visual, 0, CellDetailTab::Row);
    assert_eq!(
        rr_lines(&app, visual, tab_id),
        [rr_line("pairs", "", "The key value is NULL"), rr_line("ghosts", "", "Column ghost is not in this result"), rr_line("order_lines", "", "The key value is NULL")]
    );
    rr_debounce(visual);
    assert!(rr_sent(&server).is_empty());
    rr_select(&app, visual, 2);
    assert_eq!(rr_lines(&app, visual, tab_id)[0], rr_line("pairs", "name = customer-002, status = active", ""));
    // A staged edit is not the saved value: the lines keep the saved one.
    app.update(visual, |this, cx| {
        let runtime = this.workspace.runtime_mut(tab_id).unwrap();
        runtime.set_pending_cell_text(CellPosition { row: 2, column: 1 }, "typed".into());
        this.view_mut(tab_id).detail_ui.related.invalidate();
        this.notify_tab(tab_id, cx);
    });
    settle(visual);
    assert_eq!(rr_lines(&app, visual, tab_id)[0].1, "name = customer-002, status = active");
    // A row staged for insert is not saved: one line, nothing sent.
    app.update(visual, |this, cx| {
        let request = crate::staged_sql::InsertRowRequest { database: "warehouse".into(), schema: "public".into(), table: "orders".into(), values: Default::default() };
        let row = this.workspace.runtime_mut(tab_id).unwrap().stage_insert(request, Some(2));
        this.select_grid_cell(tab_id, CellPosition { row, column: 0 });
        this.notify_tab(tab_id, cx);
    });
    settle(visual);
    let sent = rr_sent(&server).len();
    assert_eq!(rr_lines(&app, visual, tab_id), [rr_line("Apply the new row to see its related rows", "", "")]);
    rr_debounce(visual);
    assert_eq!(rr_sent(&server).len(), sent);
}

#[gpui::test]
fn a_table_without_keys_and_a_kind_without_foreign_keys_have_no_section(cx: &mut TestAppContext) {
    let (app, visual, tab_id, server) = rr_app(cx, fk_props(Vec::new(), Vec::new()));
    rr_open(&app, visual, 2, CellDetailTab::Row);
    assert!(visual.debug_bounds("cell-detail-row-panel").is_some() && visual.debug_bounds("related-rows").is_none());
    app.update(visual, |this, cx| {
        let props = &mut this.workspace.runtime_mut(tab_id).unwrap().columns_panel.props;
        let key = props.key.clone().unwrap();
        assert!(props.finish(&key, Ok(rr_props())));
        this.notify_tab(tab_id, cx);
    });
    settle(visual);
    assert!(visual.debug_bounds("related-rows").is_some());
    app.update(visual, |this, cx| {
        let connection = this.workspace.tab(tab_id).unwrap().connection_id.clone();
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&connection)).unwrap().kind = ConnectionKind::Clickhouse;
        this.notify_tab(tab_id, cx);
    });
    settle(visual);
    assert!(visual.debug_bounds("related-rows").is_none());
    rr_debounce(visual);
    assert!(rr_sent(&server).is_empty());
}
