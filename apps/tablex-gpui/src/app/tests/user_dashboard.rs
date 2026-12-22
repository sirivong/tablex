// User dashboards: the real list, tab, widget editor, filters, refresh clock, drag and resize, against a scripted reader (a fake
// that answers each statement from a table the tests move, counts how many run at once and can be held), and, at the end,
// `#[ignore]`d live tests against real servers (see `TABLEX_TEST_*`).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::app::command_palette::StaticAction;
use crate::app::user_dashboard::run::{Job, Runner, Shown, WidgetData};
use crate::app::user_dashboard::view::{Status, UserDashboardView};
use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use engine_connect::dashboard::{Dashboard, Every, Filter, FilterKind, Store, Widget};

#[derive(Default)]
struct Fake {
    statements: Mutex<Vec<String>>,
    /// A run waits (until released or cancelled).
    hold: AtomicBool,
    running: AtomicUsize,
    most_running: AtomicUsize,
    cancelled: AtomicUsize,
}

impl Fake {
    fn statements(&self) -> Vec<String> {
        self.statements.lock().unwrap().clone()
    }
}

fn orders_batch() -> RecordBatch {
    let schema = Schema::new(vec![Field::new("day", DataType::Utf8, false), Field::new("orders", DataType::Int64, true)]);
    let columns: Vec<ArrayRef> = vec![Arc::new(StringArray::from(vec!["mon", "tue", "wed"])), Arc::new(Int64Array::from(vec![3, 5, 4]))];
    RecordBatch::try_new(Arc::new(schema), columns).unwrap()
}

fn fake_runner(fake: Arc<Fake>) -> Runner {
    Arc::new(move |job: Job| {
        fake.statements.lock().unwrap().push(job.statement.clone());
        let now = fake.running.fetch_add(1, Ordering::SeqCst) + 1;
        fake.most_running.fetch_max(now, Ordering::SeqCst);
        while fake.hold.load(Ordering::SeqCst) && !job.cancelled.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        fake.running.fetch_sub(1, Ordering::SeqCst);
        if job.cancelled.load(Ordering::Relaxed) {
            fake.cancelled.fetch_add(1, Ordering::SeqCst);
            return Err("Cancelled.".to_owned());
        }
        if job.statement.contains("boom") {
            return Err("relation \"boom\" does not exist".to_owned());
        }
        Ok(WidgetData::new(&job.widget, orders_batch(), &[None, None], false, 1, 512, &job.cancelled))
    })
}

const PG: &str = crate::ui_fixture::POSTGRES_ID;

/// The Postgres fixture app with the scripted reader in place of the driver.
fn dash_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, Arc<Fake>) {
    let (app, visual, _, _) = oa_pg(cx);
    let fake = Arc::new(Fake::default());
    app.update(visual, |this, _| {
        // The Select of the widget editor starts on the first connection: the PostgreSQL one.
        this.saved_connections.sort_by_key(|saved| saved.id.to_string() != PG);
        this.user_dashboards.runner = Some(fake_runner(fake.clone()));
    });
    (app, visual, fake)
}

fn widget(title: &str, query: &str, view: &str, x: u32, y: u32) -> Widget {
    let mut widget = Widget::new(title);
    widget.connection = PG.into();
    widget.database = "warehouse".into();
    widget.query = query.into();
    widget.view = view.into();
    widget.columns.x = "day".into();
    widget.columns.y = vec!["orders".into()];
    widget.layout.x = x;
    widget.layout.y = y;
    widget
}

/// Writes a dashboard to the app's own folder and opens it.
fn open_dashboard(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, dashboard: &Dashboard) -> (gpui::Entity<UserDashboardView>, Store, String) {
    let data = crate::platform::app_data_dir().expect("a data dir");
    let store = Store::general(&data);
    let slug = store.create(dashboard).expect("the file is written");
    let place = app.read_with(visual, |this, _| this.user_dashboard_places().into_iter().next().expect("the general place"));
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_user_dashboard(&place, &slug, window, cx)));
    settle(visual);
    let view = view_of(app, visual);
    wait_ready(visual, &view);
    (view, store, slug)
}

fn view_of(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> gpui::Entity<UserDashboardView> {
    let view = app.read_with(visual, |this, _| this.user_dashboards.views.values().next().cloned().expect("a dashboard tab is open"));
    view.update(visual, |view, _| view.window_active_for_test(true));
    view
}

/// Waits until no widget is loading.
fn wait_ready(visual: &mut gpui::VisualTestContext, view: &gpui::Entity<UserDashboardView>) {
    let view = view.clone();
    wait_until(visual, "the widgets to be read", |visual| {
        view.read_with(visual, |view, _| {
            let (running, waiting) = view.scheduler_busy();
            running == 0 && waiting == 0 && view.dashboard().widgets.iter().all(|widget| !matches!(view.status_of(&widget.id), Some(Status::Loading) | Some(Status::Idle) | None))
        })
    });
    settle(visual);
}

fn sample() -> Dashboard {
    let mut dashboard = Dashboard::new("Sales overview");
    dashboard.widgets.push(widget("Orders per day", "SELECT day, orders FROM sales", "bar", 0, 0));
    dashboard
}

fn selector(prefix: &str, id: &str) -> &'static str {
    Box::leak(format!("{prefix}-{id}").into_boxed_str())
}

// ---- the list and the tab -----------------------------------------------------------------------------------------

#[gpui::test]
fn the_list_creates_opens_renames_duplicates_and_deletes_with_a_confirmation(cx: &mut TestAppContext) {
    let (app, visual, _) = dash_app(cx);
    let data = crate::platform::app_data_dir().expect("a data dir");
    let store = Store::general(&data);
    // From the command palette's command.
    visual.update(|window, cx| app.update(cx, |this, cx| StaticAction::Dashboards.run(this, window, cx)));
    settle(visual);
    assert!(visual.debug_bounds("udash-new-name").is_some() && visual.debug_bounds("udash-list").is_some(), "the list is open");
    oa_type(visual, "udash-new-name", "Created by the list");
    oa_click(visual, "udash-new");
    let (kind, title) = app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.title.clone())
    });
    assert_eq!((kind, title.as_str()), (TabKind::UserDashboard, "Created by the list"));
    assert!(visual.debug_bounds("udash-view").is_some());
    let slug = store.list().iter().find(|entry| entry.name() == "Created by the list").expect("its file").slug().to_owned();
    let file = std::fs::read_to_string(store.dir().join(format!("{slug}.toml"))).unwrap();
    assert!(file.contains("format = 1"), "{file}");

    // Back in the list: it is a row; Open shows the tab that is open; Duplicate adds a copy.
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_dashboards_dialog(window, cx)));
    settle(visual);
    let rows = |visual: &mut gpui::VisualTestContext| (0..8).filter(|index| visual.debug_bounds(selector("udash-row", &index.to_string())).is_some()).count();
    assert_eq!(rows(visual), 1);
    oa_click(visual, "udash-duplicate-0");
    assert_eq!(rows(visual), 2, "the copy is listed");
    assert!(store.list().iter().any(|entry| entry.name() == "Created by the list copy"));

    // Delete asks first; Cancel keeps it, the confirmation deletes it and closes its tab.
    oa_click(visual, "udash-delete-0");
    assert!(store.list().len() >= 2, "nothing is deleted before the confirmation");
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert_eq!(store.list().len(), 2);
    oa_click(visual, "udash-delete-0");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(store.list().len(), 1, "one file is gone");
}

#[gpui::test]
fn a_dashboard_tab_runs_its_widgets_and_each_view_draws_what_it_is(cx: &mut TestAppContext) {
    let (app, visual, fake) = dash_app(cx);
    let mut dashboard = Dashboard::new("Views");
    dashboard.widgets.push(widget("Line", "SELECT 1 AS line", "line", 0, 0));
    dashboard.widgets.push(widget("Number", "SELECT 2 AS number", "number", 6, 0));
    dashboard.widgets.push(widget("Table", "SELECT 3 AS table_view", "table", 0, 4));
    dashboard.widgets.push(widget("Pie", "SELECT 4 AS pie", "pie", 6, 4));
    dashboard.widgets[1].columns.value = "orders".into();
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    let ids: Vec<String> = view.read_with(visual, |view, _| view.dashboard().widgets.iter().map(|widget| widget.id.clone()).collect());
    assert_eq!(fake.statements().len(), 4, "one run per widget");
    for (index, prefix) in [(0, "udash-chart"), (1, "udash-number"), (2, "udash-table"), (3, "udash-chart")] {
        assert!(visual.debug_bounds(selector(prefix, &ids[index])).is_some(), "{prefix} of widget {index}");
    }
    let shown = view.read_with(visual, |view, _| view.data_of(&ids[1]).map(|data| matches!(&data.shown, Shown::Number(Some(text)) if text == "3")));
    assert_eq!(shown, Some(true), "the number is the first row of its column");
}

#[gpui::test]
fn a_widget_added_through_the_editor_runs_and_its_view_changes_with_the_real_select(cx: &mut TestAppContext) {
    let (app, visual, fake) = dash_app(cx);
    let (view, store, slug) = open_dashboard(&app, visual, &Dashboard::new("Editor test"));
    oa_click(visual, "udash-edit-mode");
    oa_click(visual, "udash-add-widget");
    assert!(visual.debug_bounds("udash-field-query").is_some(), "the editor is open");
    oa_type(visual, "udash-field-title", "Orders");
    oa_type(visual, "udash-field-database", "warehouse");
    click_selector(visual, "udash-field-query");
    visual.simulate_input("SELECT day, orders FROM sales");
    settle(visual);
    // The view Select starts on Table: four steps up is Line.
    pick_with_keys(visual, "udash-field-view", -4);
    // Preview runs the query as the widget will.
    oa_click(visual, "udash-preview");
    wait_until(visual, "the preview", |visual| visual.debug_bounds("udash-preview-ready").is_some());
    assert_eq!(fake.statements(), ["SELECT day, orders FROM sales"]);
    oa_click(visual, "udash-editor-save");
    wait_ready(visual, &view);
    let id = view.read_with(visual, |view, _| view.dashboard().widgets[0].id.clone());
    assert!(visual.debug_bounds(selector("udash-chart", &id)).is_some(), "a line chart is drawn");
    let saved = store.load(&slug).unwrap();
    assert_eq!((saved.widgets[0].title.as_str(), saved.widgets[0].view.as_str(), saved.widgets[0].database.as_str()), ("Orders", "line", "warehouse"));
    assert_eq!(saved.widgets[0].query, "SELECT day, orders FROM sales");

    // Edit it: the same Select changes the view to Number; the widget is drawn as one.
    oa_click(visual, selector("udash-edit", &id));
    pick_with_keys(visual, "udash-field-view", -1);
    oa_type(visual, "udash-field-value", "orders");
    oa_click(visual, "udash-editor-save");
    wait_ready(visual, &view);
    assert!(visual.debug_bounds(selector("udash-number", &id)).is_some(), "now a number");
    assert!(visual.debug_bounds(selector("udash-chart", &id)).is_none());
    assert_eq!(store.load(&slug).unwrap().widgets[0].view, "number");
    assert_eq!(fake.statements().len(), 3, "preview, first run, run after the edit");
}

#[gpui::test]
fn a_statement_that_would_change_data_is_refused_in_that_widget_and_never_sent(cx: &mut TestAppContext) {
    let (app, visual, fake) = dash_app(cx);
    let mut dashboard = Dashboard::new("Guard");
    dashboard.widgets.push(widget("Fine", "SELECT day, orders FROM sales", "table", 0, 0));
    dashboard.widgets.push(widget("Delete", "DELETE FROM sales", "table", 6, 0));
    dashboard.widgets.push(widget("Two", "SELECT 1; DROP TABLE sales", "table", 0, 4));
    dashboard.widgets.push(widget("Into", "SELECT * INTO copy FROM sales", "table", 6, 4));
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    let ids: Vec<String> = view.read_with(visual, |view, _| view.dashboard().widgets.iter().map(|widget| widget.id.clone()).collect());
    assert_eq!(fake.statements(), ["SELECT day, orders FROM sales"], "only the read reached the reader");
    for id in &ids[1..] {
        let failed = view.read_with(visual, |view, _| matches!(view.status_of(id), Some(Status::Failed(_))));
        assert!(failed, "{id} is refused");
        assert!(visual.debug_bounds(selector("udash-error", id)).is_some(), "the refusal is drawn in the widget");
    }
    assert!(visual.debug_bounds(selector("udash-table", &ids[0])).is_some(), "the others are drawn");
}

#[gpui::test]
fn an_error_shows_in_its_widget_only_and_the_others_go_on(cx: &mut TestAppContext) {
    let (app, visual, _) = dash_app(cx);
    let mut dashboard = Dashboard::new("Errors");
    dashboard.widgets.push(widget("Good", "SELECT day, orders FROM sales", "bar", 0, 0));
    dashboard.widgets.push(widget("Bad", "SELECT * FROM boom", "bar", 6, 0));
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    let ids: Vec<String> = view.read_with(visual, |view, _| view.dashboard().widgets.iter().map(|widget| widget.id.clone()).collect());
    let statuses = view.read_with(visual, |view, _| (matches!(view.status_of(&ids[0]), Some(Status::Ready)), matches!(view.status_of(&ids[1]), Some(Status::Failed(why)) if why.contains("boom"))));
    assert_eq!(statuses, (true, true));
    assert!(visual.debug_bounds(selector("udash-chart", &ids[0])).is_some() && visual.debug_bounds(selector("udash-error", &ids[1])).is_some());
}

// ---- filters -----------------------------------------------------------------------------------------------------

/// The rig's connection is opened again, on the database at `uri` (the profile was edited while it was closed).
fn reconnect_to(rig: &mut SqlRig<'_>, uri: &str) {
    let (key, handle, uri) = (rig.key.clone(), rig.handle.clone(), uri.to_owned());
    rig.app.update(rig.visual, |this, cx| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().uri = uri.clone();
        let session = handle.connect(&serde_json::json!({ "uri": uri }).to_string()).expect("the driver connects");
        this.driver_runtime.connection_ids.insert(key.clone(), session.connection_id());
        this.driver_runtime.sessions.insert(key.clone(), std::sync::Arc::new(engine_driver_host::SharedDriverSession::new(session)));
        this.driver_runtime.session_handles.insert(key.clone(), handle.clone());
        this.driver_runtime.capabilities.insert(key.clone(), std::sync::Arc::new(handle.capabilities().clone()));
        let attempt = this.sessions.begin_connect(&key).expect("closed");
        this.sessions.finish_connect(&key, attempt, Ok(()));
        cx.notify();
    });
    settle(rig.visual);
}

/// The first cell of each widget's rows, in the order of the file.
fn first_cells(view: &gpui::Entity<UserDashboardView>, visual: &mut gpui::VisualTestContext) -> Vec<String> {
    view.read_with(visual, |view, _| view.dashboard().widgets.iter().map(|widget| view.status_text(&widget.id)).collect())
}

#[gpui::test]
fn a_dashboard_reads_the_new_server_after_its_connection_was_closed_edited_and_opened(cx: &mut TestAppContext) {
    let old = SqliteDb::new("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (11);");
    let new = SqliteDb::new("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (22);");
    let mut rig = SqlRig::sqlite(cx, &old);
    let key = rig.key.clone();
    // A number that takes a while to count, so that a run can be caught in flight.
    let slow = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3000000) SELECT n FROM t WHERE (SELECT count(*) FROM c) > 0";
    let mut widget = Widget::new("Number");
    widget.connection = key.clone();
    widget.database = "main".into();
    widget.query = slow.into();
    widget.view = "number".into();
    widget.columns.value = "n".into();
    let mut dashboard = Dashboard::new("Released");
    dashboard.widgets.push(widget);
    let (view, _, _) = open_dashboard(&rig.app, rig.visual, &dashboard);
    assert_eq!(first_cells(&view, rig.visual), ["number: 11"]);
    let disconnect = |rig: &mut SqlRig<'_>| {
        rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
        settle(rig.visual);
    };
    disconnect(&mut rig);
    reconnect_to(&mut rig, &new.uri());
    click_selector(rig.visual, "udash-refresh-now");
    wait_ready(rig.visual, &view);
    assert_eq!(first_cells(&view, rig.visual), ["number: 22"], "the idle session of the old server is not used");
    // A run in flight when the connection closes: what it read is not shown, and its session is not kept.
    rig.visual.update(|_, cx| view.update(cx, |view, cx| view.refresh_all(cx)));
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    wait_ready(rig.visual, &view);
    assert_eq!(first_cells(&view, rig.visual), [format!("failed: {}", t!("user_dashboard.connection_closed"))]);
    reconnect_to(&mut rig, &old.uri());
    click_selector(rig.visual, "udash-refresh-now");
    wait_ready(rig.visual, &view);
    assert_eq!(first_cells(&view, rig.visual), ["number: 11"]);
}

#[gpui::test]
fn changing_a_filter_runs_again_only_the_widgets_that_use_it(cx: &mut TestAppContext) {
    let (app, visual, fake) = dash_app(cx);
    let mut dashboard = Dashboard::new("Filters");
    let mut region = Filter::new("region", FilterKind::Choice);
    region.default = "EU".into();
    region.choices = vec!["EU".into(), "US".into(), "APAC".into()];
    dashboard.filters.push(region);
    dashboard.filters.push(Filter::new("min", FilterKind::Number));
    dashboard.widgets.push(widget("Regional", "SELECT day, orders FROM sales WHERE region = :region", "bar", 0, 0));
    dashboard.widgets.push(widget("Everything", "SELECT day, orders FROM sales", "bar", 6, 0));
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    assert_eq!(fake.statements().len(), 2);
    assert!(fake.statements().contains(&"SELECT day, orders FROM sales WHERE region = 'EU'".to_owned()), "{:?}", fake.statements());

    // The real Select: open, one step down, Enter.
    pick_with_keys(visual, "udash-filter-region", 1);
    wait_ready(visual, &view);
    assert_eq!(view.read_with(visual, |view, _| view.filter_value("region")).as_deref(), Some("US"));
    let statements = fake.statements();
    assert_eq!(statements.len(), 3, "one run: {statements:?}");
    assert_eq!(statements[2], "SELECT day, orders FROM sales WHERE region = 'US'");

    // A number typed and applied with Enter: no widget writes :min, so nothing runs.
    click_selector(visual, "udash-filter-min");
    visual.simulate_input("12");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(view.read_with(visual, |view, _| view.filter_value("min")).as_deref(), Some("12"));
    assert_eq!(fake.statements().len(), 3);
}

#[gpui::test]
fn a_filter_value_is_written_as_data_and_a_bad_one_stops_that_widget(cx: &mut TestAppContext) {
    let (app, visual, fake) = dash_app(cx);
    let mut dashboard = Dashboard::new("Binding");
    dashboard.filters.push(Filter::new("who", FilterKind::Text));
    dashboard.filters.push(Filter::new("min", FilterKind::Number));
    dashboard.widgets.push(widget("Who", "SELECT day, orders FROM sales WHERE who = :who AND n >= :min", "bar", 0, 0));
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    let id = view.read_with(visual, |view, _| view.dashboard().widgets[0].id.clone());
    click_selector(visual, "udash-filter-who");
    visual.simulate_input("x'; DROP TABLE sales; --");
    visual.simulate_keystrokes("enter");
    wait_ready(visual, &view);
    let sent = fake.statements().last().cloned().unwrap();
    assert!(sent.contains("who = 'x''; DROP TABLE sales; --'") && sent.contains("n >= NULL"), "{sent}");
    click_selector(visual, "udash-filter-min");
    visual.simulate_input("1 OR 1=1");
    visual.simulate_keystrokes("enter");
    wait_ready(visual, &view);
    let failed = view.read_with(visual, |view, _| matches!(view.status_of(&id), Some(Status::Failed(why)) if why.contains("min")));
    assert!(failed, "a number that is not one is refused");
    assert_eq!(fake.statements().len(), 2, "and nothing was sent for it");
}

// ---- runs: cap, cancel, stale -------------------------------------------------------------------------------------

#[gpui::test]
fn twelve_widgets_never_run_more_than_four_at_once_and_all_finish(cx: &mut TestAppContext) {
    let (app, visual, fake) = dash_app(cx);
    fake.hold.store(true, Ordering::SeqCst);
    let mut dashboard = Dashboard::new("Twelve");
    for index in 0..12u32 {
        dashboard.widgets.push(widget(&format!("W{index}"), &format!("SELECT {index}"), "bar", (index % 2) * 6, (index / 2) * 4));
    }
    let data = crate::platform::app_data_dir().expect("a data dir");
    let store = Store::general(&data);
    let slug = store.create(&dashboard).unwrap();
    let place = app.read_with(visual, |this, _| this.user_dashboard_places().into_iter().next().unwrap());
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_user_dashboard(&place, &slug, window, cx)));
    let view = view_of(&app, visual);
    wait_until(visual, "four runs", |visual| fake.running.load(Ordering::SeqCst) == 4 && view.read_with(visual, |view, _| view.scheduler_busy() == (4, 8)));
    assert_eq!(fake.running.load(Ordering::SeqCst), 4);
    fake.hold.store(false, Ordering::SeqCst);
    wait_ready(visual, &view);
    assert_eq!(fake.most_running.load(Ordering::SeqCst), 4, "the cap held");
    assert_eq!(fake.statements().len(), 12);
}

#[gpui::test]
fn asking_again_cancels_the_run_in_flight_and_its_late_answer_is_dropped(cx: &mut TestAppContext) {
    let (app, visual, fake) = dash_app(cx);
    fake.hold.store(true, Ordering::SeqCst);
    let data = crate::platform::app_data_dir().expect("a data dir");
    let store = Store::general(&data);
    let slug = store.create(&sample()).unwrap();
    let place = app.read_with(visual, |this, _| this.user_dashboard_places().into_iter().next().unwrap());
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_user_dashboard(&place, &slug, window, cx)));
    let view = view_of(&app, visual);
    wait_until(visual, "the first run", |visual| fake.running.load(Ordering::SeqCst) == 1 && view.read_with(visual, |view, _| view.scheduler_busy().0 == 1));
    // Refresh now: the run in flight is cancelled, a new one is queued.
    oa_click(visual, "udash-refresh-now");
    wait_until(visual, "the cancel", |_| fake.cancelled.load(Ordering::SeqCst) == 1);
    fake.hold.store(false, Ordering::SeqCst);
    wait_ready(visual, &view);
    let id = view.read_with(visual, |view, _| view.dashboard().widgets[0].id.clone());
    assert!(matches!(view.read_with(visual, |view, _| view.status_of(&id).map(|status| matches!(status, Status::Ready))), Some(true)), "the newest run's answer is shown, not the cancelled one's error");
    assert_eq!(fake.statements().len(), 2);
}

// ---- refresh clock -----------------------------------------------------------------------------------------------

#[gpui::test]
fn the_refresh_menu_sets_the_clock_which_runs_what_is_due_and_pauses_while_hidden(cx: &mut TestAppContext) {
    let (app, visual, fake) = dash_app(cx);
    let (view, store, slug) = open_dashboard(&app, visual, &sample());
    assert!(!view.read_with(visual, |view, _| view.clock_running()), "off: no clock at all");
    // The real Select: Off, 30 s, 1 min...
    pick_with_keys(visual, "udash-refresh", 1);
    assert_eq!(store.load(&slug).unwrap().every(), Every::S30, "the choice is in the file");
    assert!(view.read_with(visual, |view, _| view.clock_running()));
    let before = fake.statements().len();
    // 31 seconds pass on the dashboard's clock: a tick runs the widget again.
    view.update(visual, |view, cx| {
        view.age_for_test(31);
        view.tick_for_test(cx);
    });
    wait_ready(visual, &view);
    assert_eq!(fake.statements().len(), before + 1);
    // Another tab comes to the front: the next tick finds the dashboard hidden, drops the clock and runs nothing.
    app.update(visual, |this, cx| {
        this.workspace.open_tab("Elsewhere");
        cx.notify();
    });
    settle(visual);
    view.update(visual, |view, cx| {
        view.age_for_test(120);
        view.tick_for_test(cx);
    });
    settle(visual);
    assert!(!view.read_with(visual, |view, _| view.clock_running()), "paused while hidden");
    assert_eq!(fake.statements().len(), before + 1, "nothing ran while hidden");
    // Back on screen: drawn again, the clock starts, and what is overdue runs at its next tick.
    let tab_id = view.read_with(visual, |view, _| view.tab_id);
    app.update(visual, |this, cx| this.activate_tab_ui(tab_id, cx));
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.clock_running()), "running again");
    view.update(visual, |view, cx| view.tick_for_test(cx));
    wait_ready(visual, &view);
    assert_eq!(fake.statements().len(), before + 2, "the overdue run happened once");
}

// ---- grid -------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_tile_is_moved_by_its_title_bar_and_resized_by_its_corner_and_the_file_follows(cx: &mut TestAppContext) {
    move_resize_and_remove_tiles(cx, None);
}

#[gpui::test]
fn a_tile_is_moved_by_its_title_bar_and_resized_by_its_corner_and_the_file_follows_with_the_bars_always_shown(cx: &mut TestAppContext) {
    move_resize_and_remove_tiles(cx, Some(gpui_component::scroll::ScrollbarMode::Always));
}

fn move_resize_and_remove_tiles(cx: &mut TestAppContext, bars: Option<gpui_component::scroll::ScrollbarMode>) {
    let (app, visual, _) = dash_app(cx);
    if let Some(mode) = bars {
        set_scrollbar_mode(visual, mode);
    }
    let mut dashboard = Dashboard::new("Grid");
    dashboard.widgets.push(widget("A", "SELECT 1", "table", 0, 0));
    dashboard.widgets.push(widget("B", "SELECT 2", "table", 6, 0));
    let (view, store, slug) = open_dashboard(&app, visual, &dashboard);
    let ids: Vec<String> = view.read_with(visual, |view, _| view.dashboard().widgets.iter().map(|widget| widget.id.clone()).collect());
    assert!(visual.debug_bounds(selector("udash-handle", &ids[0])).is_some());
    oa_click(visual, "udash-edit-mode");
    let grid = visual.debug_bounds("udash-grid").expect("the grid");
    let column = f32::from(grid.size.width) / 12.0;

    // Drag A's title bar two columns right and one row down: it lands on B, which is pushed below it.
    let handle = visual.debug_bounds(selector("udash-handle", &ids[0])).unwrap().center() - gpui::point(gpui::px(30.0), gpui::px(0.0));
    visual.simulate_mouse_down(handle, gpui::MouseButton::Left, Default::default());
    for step in [3.0, 8.0, 14.0] {
        visual.simulate_mouse_move(handle + gpui::point(gpui::px(step), gpui::px(0.0)), Some(gpui::MouseButton::Left), Default::default());
    }
    visual.simulate_mouse_move(handle + gpui::point(gpui::px(column * 6.0), gpui::px(0.0)), Some(gpui::MouseButton::Left), Default::default());
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.drag_active()), "the drag started");
    visual.simulate_mouse_up(handle + gpui::point(gpui::px(column * 6.0), gpui::px(0.0)), gpui::MouseButton::Left, Default::default());
    settle(visual);
    assert!(!view.read_with(visual, |view, _| view.drag_active()), "the drop ended the drag");
    let moved = store.load(&slug).unwrap();
    let place = |id: &str| moved.widgets.iter().find(|widget| widget.id == id).map(|widget| (widget.layout.x, widget.layout.y)).unwrap();
    assert_eq!(place(&ids[0]), (6, 0), "A is where it was dropped");
    assert_eq!(place(&ids[1]), (6, 4), "B was pushed below it");

    // Resize A by its corner: two columns narrower.
    let corner = visual.debug_bounds(selector("udash-resize", &ids[0])).unwrap().center();
    visual.simulate_mouse_down(corner, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_move(corner + gpui::point(gpui::px(-6.0), gpui::px(0.0)), Some(gpui::MouseButton::Left), Default::default());
    visual.simulate_mouse_move(corner + gpui::point(gpui::px(-column * 2.0), gpui::px(0.0)), Some(gpui::MouseButton::Left), Default::default());
    visual.simulate_mouse_up(corner + gpui::point(gpui::px(-column * 2.0), gpui::px(0.0)), gpui::MouseButton::Left, Default::default());
    settle(visual);
    let resized = store.load(&slug).unwrap();
    assert_eq!(resized.widgets.iter().find(|widget| widget.id == ids[0]).map(|widget| widget.layout.w), Some(4));

    // Remove B: gone from the file, and the grid closes up.
    oa_click(visual, selector("udash-remove", &ids[1]));
    assert_eq!(store.load(&slug).unwrap().widgets.len(), 1);
}

// ---- the file ---------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_newer_file_opens_read_only_and_a_broken_one_is_never_written_over(cx: &mut TestAppContext) {
    let (app, visual, _) = dash_app(cx);
    let data = crate::platform::app_data_dir().expect("a data dir");
    let store = Store::general(&data);
    std::fs::create_dir_all(store.dir()).unwrap();
    let newer = "format = 2\nname = \"From the future\"\nnew_key = 1\n[[widget]]\ntitle = \"W\"\nquery = \"SELECT 1\"\nconnection = \"22222222-2222-4222-8222-222222222222\"\n";
    std::fs::write(store.dir().join("future.toml"), newer).unwrap();
    let place = app.read_with(visual, |this, _| this.user_dashboard_places().into_iter().next().unwrap());
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_user_dashboard(&place, "future", window, cx)));
    settle(visual);
    let view = view_of(&app, visual);
    assert!(view.read_with(visual, |view, _| view.read_only()));
    // Edit mode is refused, and nothing a click can do writes the file.
    oa_click(visual, "udash-edit-mode");
    assert!(!view.read_with(visual, |view, _| view.edit_mode()));
    pick_with_keys(visual, "udash-refresh", 1);
    assert_eq!(std::fs::read_to_string(store.dir().join("future.toml")).unwrap(), newer);

    // A file that does not parse: shown with the reason, never overwritten.
    let broken = "name = \"half\n[[widget\n";
    std::fs::write(store.dir().join("broken.toml"), broken).unwrap();
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_user_dashboard(&place, "broken", window, cx)));
    settle(visual);
    assert!(visual.debug_bounds("udash-subtitle").is_some());
    assert_eq!(std::fs::read_to_string(store.dir().join("broken.toml")).unwrap(), broken);
}

#[gpui::test]
fn the_dashboard_exports_as_svg_and_png_with_every_widget(cx: &mut TestAppContext) {
    let (app, visual, _) = dash_app(cx);
    let mut dashboard = Dashboard::new("Export <me>");
    dashboard.widgets.push(widget("Chart", "SELECT 1", "bar", 0, 0));
    dashboard.widgets.push(widget("Number", "SELECT 2", "number", 6, 0));
    dashboard.widgets.push(widget("Rows", "SELECT 3", "table", 0, 4));
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    let svg = view.read_with(visual, |view, _| view.svg());
    assert!(roxmltree::Document::parse(&svg).is_ok(), "well-formed XML");
    for needle in ["Export &lt;me&gt;", "Chart", "Number", "Rows", "mon"] {
        assert!(svg.contains(needle), "{needle}");
    }
    let png = crate::app::results::diagram::export::rasterize(&svg).expect("the PNG renders");
    assert_eq!(&png[1..4], b"PNG");
}

// ---- scrolling the page with a table in it -----------------------------------------------------------------------------

/// A dashboard page taller than the window with one table of 200 rows low on it, and where the table and the page are.
fn page_with_a_table(
    cx: &mut TestAppContext,
) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, gpui::Entity<UserDashboardView>, String) {
    let (app, visual, _) = dash_app(cx);
    let runner: Runner = Arc::new(move |job: Job| Ok(WidgetData::new(&job.widget, big_batch(200), &[None, None, None, None, None], false, 1, 1024, &job.cancelled)));
    app.update(visual, |this, _| this.user_dashboards.runner = Some(runner));
    // The scroll areas hold a gesture and bounce only while motion is not reduced (the test app reduces it).
    visual.update(|_, cx| cx.set_reduce_motion(false));
    visual.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(560.0)));
    let mut dashboard = Dashboard::new("Tall");
    let mut table = widget("Rows", "SELECT x FROM t", "table", 0, 3);
    table.layout.w = 12;
    table.layout.h = 6;
    dashboard.widgets.push(table);
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    let id = view.read_with(visual, |view, _| view.dashboard().widgets[0].id.clone());
    (app, visual, view, id)
}

fn udash_packet(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>, dy: f32, phase: gpui::TouchPhase) {
    visual.simulate_event(gpui::ScrollEvent {
        position: at,
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(dy))),
        touch_phase: phase,
        ..Default::default()
    });
    visual.update(|window, _| window.refresh());
    visual.run_until_parked();
}

/// How far the page (the grid of tiles) and the table have scrolled down.
fn udash_scrolled(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &str) -> (f32, f32) {
    let grid_top = f32::from(visual.debug_bounds("udash-grid").expect("the grid of tiles").top());
    let table = app.read_with(visual, |this, cx| {
        let view = this.user_dashboards.views.values().next().cloned().expect("a dashboard tab is open");
        let view = view.read(cx);
        -f32::from(view.table_scroll_for_test(id).0.borrow().base_handle.offset().y)
    });
    // The page started where the first gesture found it; a test compares two readings.
    (-grid_top, table)
}

#[gpui::test]
fn a_gesture_that_began_on_the_page_keeps_scrolling_the_page_under_a_table(cx: &mut TestAppContext) {
    let (app, visual, _view, id) = page_with_a_table(cx);
    let table = visual.debug_bounds(Box::leak(format!("udash-table-{id}").into_boxed_str())).expect("the table");
    // Above the table, in the empty rows of the grid.
    let start = gpui::point(table.center().x, table.top() - gpui::px(10.0));
    let (page_before, _) = udash_scrolled(&app, visual, &id);
    udash_packet(visual, start, 0.0, gpui::TouchPhase::Started);
    for _ in 0..12 {
        udash_packet(visual, start, -15.0, gpui::TouchPhase::Moved);
    }
    let table = visual.debug_bounds(Box::leak(format!("udash-table-{id}").into_boxed_str())).expect("the table");
    assert!(table.contains(&start), "the table moved under the cursor: {table:?} {start:?}");
    let (page, rows) = udash_scrolled(&app, visual, &id);
    // The page bounces on every platform, so it holds the gesture everywhere.
    assert!(page - page_before > 150.0, "the page scrolled with the whole gesture: {}", page - page_before);
    assert_eq!(rows, 0.0, "the table did not scroll");
    udash_packet(visual, start, 0.0, gpui::TouchPhase::Ended);
}

#[gpui::test]
fn a_gesture_that_begins_on_a_table_scrolls_the_table_and_not_the_page(cx: &mut TestAppContext) {
    let (app, visual, _view, id) = page_with_a_table(cx);
    let table = visual.debug_bounds(Box::leak(format!("udash-table-{id}").into_boxed_str())).expect("the table");
    let at = table.center();
    let (page_before, _) = udash_scrolled(&app, visual, &id);
    udash_packet(visual, at, 0.0, gpui::TouchPhase::Started);
    for _ in 0..4 {
        udash_packet(visual, at, -15.0, gpui::TouchPhase::Moved);
    }
    udash_packet(visual, at, 0.0, gpui::TouchPhase::Ended);
    let (page, rows) = udash_scrolled(&app, visual, &id);
    assert!(rows > 30.0, "the table scrolled: {rows}");
    assert_eq!(page, page_before, "the page stayed");
}

// ---- the measurement: 12 widgets of 10,000 rows ---------------------------------------------------------------------

fn big_batch(rows: usize) -> RecordBatch {
    use arrow_array::Float64Array;
    let regions = ["EU", "US", "APAC", "LATAM", "MEA"];
    let schema = Schema::new(vec![
        Field::new("x", DataType::Int64, false),
        Field::new("y", DataType::Float64, true),
        Field::new("cat", DataType::Utf8, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("n", DataType::Int64, true),
    ]);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from_iter_values(0..rows as i64)),
        Arc::new(Float64Array::from_iter_values((0..rows).map(|i| ((i * 7919) % 1000) as f64))),
        Arc::new(StringArray::from_iter_values((0..rows).map(|i| format!("category-{}", i % 50)))),
        Arc::new(StringArray::from_iter_values((0..rows).map(|i| regions[i % 5]))),
        Arc::new(Int64Array::from_iter_values((0..rows).map(|i| i as i64))),
    ];
    RecordBatch::try_new(Arc::new(schema), columns).unwrap()
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted.get(((sorted.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(0.0)
}

fn summary(label: &str, mut values: Vec<f64>) -> String {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = values.iter().sum::<f64>() / values.len().max(1) as f64;
    format!("{label}: n={} mean={mean:.2} ms p50={:.2} p95={:.2} max={:.2}", values.len(), percentile(&values, 0.5), percentile(&values, 0.95), percentile(&values, 1.0))
}

/// `cargo nextest run -p tablex-gpui --run-ignored only --no-capture -E 'test(twelve_widgets_of_ten_thousand_rows)'` (a debug build: see the report for the optimised dependencies).
#[gpui::test]
#[ignore = "a measurement: prints frame times while 12 widgets of 10,000 rows refresh"]
fn twelve_widgets_of_ten_thousand_rows_measurement(cx: &mut TestAppContext) {
    let (app, visual, _) = dash_app(cx);
    let prepare_ms = Arc::new(Mutex::new(Vec::<f64>::new()));
    let recorded = prepare_ms.clone();
    let runner: Runner = Arc::new(move |job: Job| {
        let batch = big_batch(job.widget.row_limit() as usize);
        let began = std::time::Instant::now();
        let data = WidgetData::new(&job.widget, batch, &[None, None, None, None, None], false, 1, 1024, &job.cancelled);
        recorded.lock().unwrap().push(began.elapsed().as_secs_f64() * 1000.0);
        Ok(data)
    });
    app.update(visual, |this, _| this.user_dashboards.runner = Some(runner));
    let mut dashboard = Dashboard::new("Twelve by ten thousand");
    let views = ["line", "line", "line", "line", "area", "area", "bar", "bar", "pie", "pie", "number", "table"];
    for (index, view) in views.iter().enumerate() {
        let mut widget = widget(&format!("Widget {index}"), &format!("SELECT {index}"), view, (index as u32 % 3) * 4, (index as u32 / 3) * 4);
        widget.layout.w = 4;
        widget.limit = 10_000;
        match *view {
            "line" | "area" => {
                widget.columns.x = "x".into();
                widget.columns.y = vec!["y".into()];
                if index % 2 == 1 {
                    widget.columns.group = "region".into();
                }
            }
            "bar" | "pie" => {
                widget.columns.x = "cat".into();
                widget.columns.y = vec!["y".into()];
                widget.columns.aggregate = "sum".into();
            }
            "number" => widget.columns.value = "n".into(),
            _ => {}
        }
        dashboard.widgets.push(widget);
    }
    crate::app::user_dashboard::view::UI_TIMES.lock().unwrap().0.clear();
    crate::app::user_dashboard::view::UI_TIMES.lock().unwrap().1.clear();
    let first = std::time::Instant::now();
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    println!("first load of 12 x 10,000 rows, to all drawn: {:.0} ms", first.elapsed().as_secs_f64() * 1000.0);

    let frame = |visual: &mut gpui::VisualTestContext| {
        let began = std::time::Instant::now();
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
        began.elapsed().as_secs_f64() * 1000.0
    };
    let idle: Vec<f64> = (0..40).map(|_| frame(visual)).collect();
    println!("{}", summary("idle frames (12 widgets drawn)", idle));

    // Refresh everything and draw frames until every widget has answered: the frames while the runs land.
    crate::app::user_dashboard::view::UI_TIMES.lock().unwrap().0.clear();
    crate::app::user_dashboard::view::UI_TIMES.lock().unwrap().1.clear();
    prepare_ms.lock().unwrap().clear();
    view.update(visual, |view, cx| view.refresh_all(cx));
    let mut refreshing = Vec::new();
    let began = std::time::Instant::now();
    loop {
        refreshing.push(frame(visual));
        let done = view.read_with(visual, |view, _| {
            let (running, waiting) = view.scheduler_busy();
            running == 0 && waiting == 0 && view.dashboard().widgets.iter().all(|widget| matches!(view.status_of(&widget.id), Some(Status::Ready)))
        });
        if done || began.elapsed() > std::time::Duration::from_secs(60) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    println!("refresh of all 12 to all drawn: {:.0} ms", began.elapsed().as_secs_f64() * 1000.0);
    println!("{}", summary("frames while refreshing", refreshing));
    let (answers, renders) = {
        let times = crate::app::user_dashboard::view::UI_TIMES.lock().unwrap();
        (times.0.clone(), times.1.clone())
    };
    println!("{}", summary("UI thread, handling one answer (scene + notify)", answers));
    println!("{}", summary("UI thread, render of the view while refreshing (element tree)", renders));
    println!("{}", summary("worker thread, prepare of one widget (chart_data::prepare)", prepare_ms.lock().unwrap().clone()));
}

// ---- the drawn boxes ----------------------------------------------------------------------------------------------------

/// A dashboard of one chart widget, 4 rows tall: the plot the chart draws must fill the tile body, not be a strip at its top.
fn plot_fills_the_tile(cx: &mut TestAppContext, view: &str) {
    let (app, visual, _) = dash_app(cx);
    let mut dashboard = Dashboard::new("Plot box");
    let mut chart = widget("Chart", "SELECT day, orders FROM sales", view, 0, 0);
    chart.layout.w = 6;
    chart.layout.h = 4;
    dashboard.widgets.push(chart);
    let (view_entity, _, _) = open_dashboard(&app, visual, &dashboard);
    let id = view_entity.read_with(visual, |view, _| view.dashboard().widgets[0].id.clone());
    let tile = visual.debug_bounds(selector("udash-widget", &id)).expect("the tile is drawn");
    let plot = visual.debug_bounds("chart-plot").expect("the chart's plot box is drawn");
    let (tile_h, plot_h) = (f32::from(tile.size.height), f32::from(plot.size.height));
    let (tile_w, plot_w) = (f32::from(tile.size.width), f32::from(plot.size.width));
    // The tile is 4 rows (288 px) with its title bar and padding around the body; the legend takes a line of it.
    assert!(plot_h >= tile_h * 0.55, "{view}: the plot is {plot_h} px tall in a tile of {tile_h} px");
    assert!(plot_w >= tile_w * 0.7, "{view}: the plot is {plot_w} px wide in a tile of {tile_w} px");
    assert!(plot.top() >= tile.top() && plot.bottom() <= tile.bottom(), "{view}: the plot stays inside its tile");
}

#[gpui::test]
fn a_line_plot_fills_its_tile(cx: &mut TestAppContext) {
    plot_fills_the_tile(cx, "line");
}

#[gpui::test]
fn a_bar_plot_fills_its_tile(cx: &mut TestAppContext) {
    plot_fills_the_tile(cx, "bar");
}

#[gpui::test]
fn a_pie_plot_fills_its_tile(cx: &mut TestAppContext) {
    plot_fills_the_tile(cx, "pie");
}

#[gpui::test]
fn the_table_rows_sit_under_their_headers_and_the_editor_controls_are_one_height(cx: &mut TestAppContext) {
    let (app, visual, _) = dash_app(cx);
    let mut dashboard = Dashboard::new("Aligned");
    dashboard.widgets.push(widget("Rows", "SELECT day, orders FROM sales", "table", 0, 0));
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    let id = view.read_with(visual, |view, _| view.dashboard().widgets[0].id.clone());
    // The cells of a row start where their header does (the columns share the width), not packed to the left.
    for column in 0..2 {
        let head = visual.debug_bounds(Box::leak(format!("udash-th-{id}-{column}").into_boxed_str())).expect("a header cell");
        let cell = visual.debug_bounds(Box::leak(format!("udash-td-{id}-0-{column}").into_boxed_str())).expect("a cell of the first row");
        assert!((f32::from(head.left()) - f32::from(cell.left())).abs() < 1.0, "column {column}: header at {:?}, cell at {:?}", head.left(), cell.left());
        assert!((f32::from(head.size.width) - f32::from(cell.size.width)).abs() < 1.0, "column {column} has one width");
    }
    // The editor: Selects and inputs of one row have one height.
    oa_click(visual, "udash-edit-mode");
    oa_click(visual, selector("udash-edit", &id));
    let height = |visual: &mut gpui::VisualTestContext, name: &'static str| f32::from(visual.debug_bounds(name).unwrap_or_else(|| panic!("{name}")).size.height);
    let (title, connection, database) = (height(visual, "udash-field-title"), height(visual, "udash-field-connection"), height(visual, "udash-field-database"));
    assert!((title - connection).abs() < 1.0 && (database - connection).abs() < 1.0, "title {title}, connection {connection}, database {database}");
    let (view_select, refresh, limit) = (height(visual, "udash-field-view"), height(visual, "udash-field-refresh"), height(visual, "udash-field-limit"));
    assert!((refresh - limit).abs() < 1.0 && (view_select - limit).abs() < 1.0, "view {view_select}, refresh {refresh}, limit {limit}");
}

#[gpui::test]
fn a_kafka_widget_runs_one_read_and_refuses_what_changes_the_cluster(cx: &mut TestAppContext) {
    let (app, visual, fake) = dash_app(cx);
    app.update(visual, |this, _| this.saved_connections.iter_mut().find(|saved| saved.matches_id(PG)).unwrap().kind = ConnectionKind::Kafka);
    let mut dashboard = Dashboard::new("Kafka");
    dashboard.widgets.push(widget("Read", "CONSUME orders", "table", 0, 0));
    dashboard.widgets.push(widget("Delete", "DELETE TOPIC orders", "table", 6, 0));
    let (view, _, _) = open_dashboard(&app, visual, &dashboard);
    assert_eq!(fake.statements(), ["CONSUME orders"], "only the read reached the reader");
    let delete = view.read_with(visual, |view, _| view.dashboard().widgets[1].id.clone());
    assert!(visual.debug_bounds(selector("udash-error", &delete)).is_some());
}

#[gpui::test]
fn the_widget_editor_offers_no_nats_connection(cx: &mut TestAppContext) {
    let (app, visual, _) = dash_app(cx);
    app.update(visual, |this, _| {
        for saved in this.saved_connections.iter_mut().filter(|saved| !saved.matches_id(PG)) {
            saved.kind = ConnectionKind::Nats;
        }
    });
    let (view, _, _) = open_dashboard(&app, visual, &Dashboard::new("NATS"));
    oa_click(visual, "udash-edit-mode");
    oa_click(visual, "udash-add-widget");
    oa_type(visual, "udash-field-database", "warehouse");
    click_selector(visual, "udash-field-query");
    visual.simulate_input("SELECT 1");
    settle(visual);
    // Down from the only connection there is to pick: it stays.
    pick_with_keys(visual, "udash-field-connection", 1);
    oa_click(visual, "udash-editor-save");
    wait_ready(visual, &view);
    assert_eq!(view.read_with(visual, |view, _| view.dashboard().widgets[0].connection.clone()), PG);
}
