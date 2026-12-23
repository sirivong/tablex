//! The tab of one user dashboard: its entity, its runs, its clock and how it looks.
//!
//! * **Runs.** Every widget is a read run off the UI thread (`run`), at most [`MAX_CONCURRENT`] at once, queued by the
//!   `Scheduler`. A run has its own cancel flag and the cancel of its statement; asking for a widget again supersedes the run in
//!   flight (cancelled, its answer dropped); an error shows in that widget only and the others go on.
//! * **Clock.** One timer per dashboard, ticking once a second while any widget reloads on its own (none at all with every refresh
//!   off). It is dropped when the tab is not the shown one or the window is in the background, and starts again when the tab is
//!   drawn again; what is overdue then runs once.
//! * **Drawing.** A widget is the Chart of a result (`results::chart::chart_body`: the same scene, the same plots), a number, or a
//!   virtualised table (`uniform_list`: only the visible rows exist). Nothing is an entity per cell or per point.
//! * **Edit mode** moves (drag the title bar) and resizes (drag the corner) on the 12 column grid; a change is written to the
//!   dashboard's file at once.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use engine_connect::dashboard::{Dashboard, DashboardError, Every, Filter, FilterKind, Store, Widget, MAX_WIDGETS};
use gpui::{Entity, Pixels, Point, SharedString, Subscription, Task, WeakEntity};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::IndexPath;

use super::run::{self, Job, Language, Pool, Runner, Shown, WidgetData};
use super::super::accounts::CancelOperation;
use super::super::results::chart::{chart_body, ChartScene};
use super::super::*;
use crate::user_dashboard::bind::{self, Reads};
use crate::user_dashboard::export::{self, Body, Tile};
use crate::user_dashboard::layout::{self, Rect, COLUMNS};
use crate::user_dashboard::schedule::{Requested, Scheduler};

/// What the UI thread spent in the handler of an answer and in `render` (milliseconds), for the measurement of the tests.
#[cfg(test)]
pub(in crate::app) static UI_TIMES: Mutex<(Vec<f64>, Vec<f64>)> = Mutex::new((Vec::new(), Vec::new()));

/// Records how long `render` took when it ends.
#[cfg(test)]
struct RenderTimer(Instant);

#[cfg(test)]
impl Drop for RenderTimer {
    fn drop(&mut self) {
        UI_TIMES.lock().unwrap().1.push(self.0.elapsed().as_secs_f64() * 1000.0);
    }
}

/// Pixels of one grid row (a widget keeps a gap inside its own box).
pub(in crate::app) const ROW_HEIGHT: f32 = 72.0;
const GAP: f32 = 6.0;
const TICK: std::time::Duration = std::time::Duration::from_secs(1);

/// What a widget shows.
pub(in crate::app) enum Status {
    /// Not asked for yet.
    Idle,
    /// A run is in flight or queued (what was there stays drawn under a thin bar).
    Loading,
    Ready,
    /// Why it has no data: the error, in that widget only.
    Failed(String),
}

pub(in crate::app) struct WidgetState {
    pub(in crate::app) status: Status,
    pub(in crate::app) data: Option<Arc<WidgetData>>,
    scene: Option<Rc<ChartScene>>,
    /// The names of the filters the query writes, known once it ran (until then a filter change runs it).
    uses: Option<Vec<String>>,
    /// The run in flight.
    run: Option<RunHandle>,
    /// Where the rows of a table view are scrolled to.
    table_scroll: gpui::UniformListScrollHandle,
}

struct RunHandle {
    cancelled: Arc<AtomicBool>,
    cancel: Arc<Mutex<Option<CancelOperation>>>,
}

impl WidgetState {
    fn new() -> Self {
        Self { status: Status::Idle, data: None, scene: None, uses: None, run: None, table_scroll: gpui::UniformListScrollHandle::new() }
    }
}

/// A tile being dragged: moved by its title bar, resized by its corner.
#[derive(Clone)]
pub(in crate::app) struct TileDrag {
    id: String,
    resize: bool,
}

struct DragGhost;

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size(px(1.0))
    }
}

struct DragState {
    id: String,
    resize: bool,
    /// Where the pointer was at the first move.
    origin: Option<Point<Pixels>>,
    base: Vec<Rect>,
    preview: Vec<Rect>,
}

/// The control of one filter.
enum FilterControl {
    Input(Entity<InputState>),
    Choice(Entity<SelectState<Vec<SharedString>>>),
}

pub(in crate::app) struct UserDashboardView {
    root: WeakEntity<AppRoot>,
    pub(in crate::app) tab_id: u64,
    store: Store,
    slug: String,
    /// The project folder the dashboard belongs to: connections are the project's slugs.
    project: Option<PathBuf>,
    dashboard: Dashboard,
    /// Why the file cannot be shown (nothing is run, nothing is written).
    broken: Option<String>,
    edit: bool,
    values: BTreeMap<String, String>,
    controls: Vec<(String, FilterControl)>,
    widgets: HashMap<String, WidgetState>,
    scheduler: Scheduler,
    pool: Arc<Pool>,
    runner: Runner,
    /// The runs in flight, superseded ones included: each reports its end to the scheduler, so it must live until it does.
    tasks: HashMap<(String, u64), Task<()>>,
    refresh_select: Entity<SelectState<Vec<SharedString>>>,
    timer: Option<Task<()>>,
    /// The timer was dropped because nothing is shown: drawing again starts it.
    paused_hidden: bool,
    window_active: bool,
    started: Instant,
    drag: Option<DragState>,
    /// Where the pointer was when the drag began (set by the drag's start, read by its first move).
    drag_origin: Option<Point<Pixels>>,
    notice: Option<(String, bool)>,
    /// Runs started and answers shown (tests).
    pub(in crate::app) runs_started: usize,
    _subscriptions: Vec<Subscription>,
}

fn every_labels() -> Vec<SharedString> {
    Every::ALL.iter().map(|every| every_label(*every).into()).collect()
}

pub(in crate::app) fn every_label(every: Every) -> String {
    match every {
        Every::Off => t!("user_dashboard.every_off").into_owned(),
        Every::S30 => "30 s".to_owned(),
        Every::M1 => "1 min".to_owned(),
        Every::M5 => "5 min".to_owned(),
        Every::M15 => "15 min".to_owned(),
    }
}

impl UserDashboardView {
    #[allow(clippy::too_many_arguments)] // the identity of the file, and the seams the tests replace
    pub(in crate::app) fn new(
        root: WeakEntity<AppRoot>,
        tab_id: u64,
        store: Store,
        slug: String,
        project: Option<PathBuf>,
        loaded: Result<Dashboard, DashboardError>,
        runner: Runner,
        pool: Arc<Pool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (mut dashboard, broken) = match loaded {
            Ok(dashboard) => (dashboard, None),
            Err(error) => (Dashboard::new(&slug), Some(error.to_string())),
        };
        // A file written by hand may overlap: the grid is made right in memory (and written when the user changes something).
        let mut rects: Vec<Rect> = dashboard.widgets.iter().map(rect_of).collect();
        layout::settle(&mut rects, None);
        for (widget, rect) in dashboard.widgets.iter_mut().zip(&rects) {
            set_rect(widget, *rect);
        }
        let at = Every::ALL.iter().position(|every| *every == dashboard.every()).unwrap_or(0);
        let refresh_select = cx.new(|cx| SelectState::new(every_labels(), Some(IndexPath::default().row(at)), window, cx));
        let subscriptions = vec![
            cx.subscribe(&refresh_select, |this: &mut Self, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    if let Some(every) = Every::ALL.iter().find(|every| every_label(**every) == label.as_ref()) {
                        this.set_refresh(*every, cx);
                    }
                }
            }),
            // The window going to the background or coming back: drawing again starts the clock.
            cx.observe_window_activation(window, |this: &mut Self, window, cx| {
                this.window_active = window.is_window_active();
                cx.notify();
            }),
        ];
        let values = bind::defaults(&dashboard.filters);
        let widgets = dashboard.widgets.iter().map(|widget| (widget.id.clone(), WidgetState::new())).collect();
        let mut view = Self {
            root,
            tab_id,
            store,
            slug,
            project,
            dashboard,
            broken,
            edit: false,
            values,
            controls: Vec::new(),
            widgets,
            scheduler: Scheduler::default(),
            pool,
            runner,
            tasks: HashMap::new(),
            refresh_select,
            timer: None,
            paused_hidden: false,
            window_active: window.is_window_active(),
            started: Instant::now(),
            drag: None,
            drag_origin: None,
            notice: None,
            runs_started: 0,
            _subscriptions: subscriptions,
        };
        view.build_controls(window, cx);
        view
    }

    // ---- reading what the app knows ---------------------------------------------------------------------------

    pub(in crate::app) fn root_handle(&self) -> WeakEntity<AppRoot> {
        self.root.clone()
    }

    pub(in crate::app) fn runner(&self) -> Runner {
        Arc::clone(&self.runner)
    }

    /// Whether this tab shows the dashboard file `slug` of `store`.
    pub(in crate::app) fn is_file(&self, store: &Store, slug: &str) -> bool {
        self.store.dir() == store.dir() && self.slug == slug
    }

    pub(in crate::app) fn dashboard(&self) -> &Dashboard {
        &self.dashboard
    }

    pub(in crate::app) fn project(&self) -> Option<&std::path::Path> {
        self.project.as_deref()
    }

    pub(in crate::app) fn read_only(&self) -> bool {
        self.dashboard.read_only() || self.broken.is_some()
    }

    fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    // ---- filters ----------------------------------------------------------------------------------------------

    /// One control per filter, from the filters and their current values.
    pub(in crate::app) fn build_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controls.clear();
        self.values.retain(|name, _| self.dashboard.filters.iter().any(|filter| filter.name == *name));
        for filter in self.dashboard.filters.clone() {
            let value = self.values.entry(filter.name.clone()).or_insert_with(|| filter.default.clone()).clone();
            let name = filter.name.clone();
            let control = if filter.filter_kind() == FilterKind::Choice {
                let choices: Vec<SharedString> = filter.choices.iter().map(|choice| SharedString::from(choice.clone())).collect();
                let at = filter.choices.iter().position(|choice| *choice == value).map(|row| IndexPath::default().row(row));
                let select = cx.new(|cx| SelectState::new(choices, at, window, cx));
                let filter_name = name.clone();
                self._subscriptions.push(cx.subscribe(&select, move |this: &mut Self, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                    if let SelectEvent::Confirm(Some(choice)) = event {
                        this.filter_changed(&filter_name, choice.to_string(), cx);
                    }
                }));
                FilterControl::Choice(select)
            } else {
                let placeholder = match filter.filter_kind() {
                    FilterKind::Date => "YYYY-MM-DD",
                    FilterKind::DateRange => "YYYY-MM-DD..YYYY-MM-DD",
                    _ => "",
                };
                let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value));
                let filter_name = name.clone();
                self._subscriptions.push(cx.subscribe(&input, move |this: &mut Self, input, event: &InputEvent, cx| {
                    // Enter or leaving the field applies it: a run per keystroke would ask the server for every letter.
                    if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        let text = input.read(cx).value().to_string();
                        this.filter_changed(&filter_name, text, cx);
                    }
                }));
                FilterControl::Input(input)
            };
            self.controls.push((name, control));
        }
    }

    /// A filter has a new value: the widgets whose query writes it run again.
    pub(in crate::app) fn filter_changed(&mut self, name: &str, text: String, cx: &mut Context<Self>) {
        if self.values.get(name) == Some(&text) {
            return;
        }
        self.values.insert(name.to_owned(), text);
        let affected: Vec<String> = self
            .dashboard
            .widgets
            .iter()
            .filter(|widget| self.widgets.get(&widget.id).is_none_or(|state| state.uses.as_ref().is_none_or(|uses| uses.iter().any(|used| used == name))))
            .map(|widget| widget.id.clone())
            .collect();
        self.request_runs(&affected, cx);
        cx.notify();
    }

    // ---- runs -------------------------------------------------------------------------------------------------

    /// The connection is closing: its sessions are not used again, and a run in flight on one is neither kept nor shown.
    pub(in crate::app) fn connection_released(&self, connection: &str) {
        self.pool.release_connection(connection);
    }

    /// Starts every widget (the first load, and "Refresh").
    pub(in crate::app) fn refresh_all(&mut self, cx: &mut Context<Self>) {
        let all: Vec<String> = self.dashboard.widgets.iter().map(|widget| widget.id.clone()).collect();
        self.request_runs(&all, cx);
    }

    pub(in crate::app) fn request_runs(&mut self, ids: &[String], cx: &mut Context<Self>) {
        if self.broken.is_some() {
            return;
        }
        let now = self.now();
        for id in ids {
            if !self.widgets.contains_key(id) {
                continue;
            }
            if self.scheduler.request(id, now) == Requested::Superseded {
                self.cancel_run(id);
            }
            if let Some(state) = self.widgets.get_mut(id) {
                state.status = Status::Loading;
            }
        }
        self.pump(cx);
        cx.notify();
    }

    fn cancel_run(&mut self, id: &str) {
        if let Some(run) = self.widgets.get_mut(id).and_then(|state| state.run.take()) {
            run.cancelled.store(true, Ordering::Relaxed);
            run::cancel_off_thread(&run.cancel);
        }
    }

    /// Starts what the cap lets start.
    fn pump(&mut self, cx: &mut Context<Self>) {
        for (id, generation) in self.scheduler.start_ready() {
            let Some(widget) = self.dashboard.widgets.iter().find(|widget| widget.id == id).cloned() else {
                self.scheduler.finished(&id, generation);
                continue;
            };
            let cancelled = Arc::new(AtomicBool::new(false));
            let cancel: Arc<Mutex<Option<CancelOperation>>> = Arc::default();
            let job = self.job_for(&widget, Arc::clone(&cancelled), Arc::clone(&cancel), cx);
            self.runs_started += 1;
            let runner = Arc::clone(&self.runner);
            let widget_id = id.clone();
            let task = cx.spawn(async move |this, cx| {
                let result = match job {
                    Ok(job) => cx.background_executor().spawn(async move { smol::unblock(move || runner(job)).await }).await,
                    Err(why) => Err(why),
                };
                let _ = this.update(cx, |this, cx| this.finished(&widget_id, generation, result, cx));
            });
            self.tasks.insert((id.clone(), generation), task);
            if let Some(state) = self.widgets.get_mut(&id) {
                state.run = Some(RunHandle { cancelled, cancel });
            }
        }
    }

    /// Everything a worker needs, resolved here: the connection, the bound statement (checked to be a read), a session spec.
    pub(in crate::app) fn job_for(&mut self, widget: &Widget, cancelled: Arc<AtomicBool>, cancel: Arc<Mutex<Option<CancelOperation>>>, cx: &mut Context<Self>) -> Result<Job, String> {
        let project = self.project.clone();
        let context = self
            .root
            .read_with(cx, |root, _| root.user_dashboard_context(widget, project.as_deref()))
            .map_err(|_| t!("user_dashboard.window_closing").into_owned())??;
        let reads = match &context.language {
            Language::Sql(lex) if context.kind == ConnectionKind::Mssql => Reads::SqlServer(lex),
            Language::Sql(lex) | Language::Kafka(lex) => Reads::Sql(lex),
            Language::Mongo => Reads::Mongo,
            Language::Redis => Reads::Redis,
        };
        let used = bind::filters_used(&widget.query, reads, &self.dashboard.filters);
        if let Some(state) = self.widgets.get_mut(&widget.id) {
            state.uses = Some(used);
        }
        let statement = bind::bind(&widget.query, reads, &self.dashboard.filters, &self.values).map_err(|error| error.to_string())?;
        if let Some(why) = run::refusal(&context.language, &statement) {
            return Err(why);
        }
        let releases = self.pool.releases(&context.connection);
        Ok(Job {
            widget: widget.clone(),
            connection: context.connection,
            kind: context.kind,
            database: widget.database.clone(),
            statement,
            spec: context.spec,
            read_only: context.read_only,
            max_points: 1024,
            cancelled,
            cancel,
            releases,
        })
    }

    fn finished(&mut self, id: &str, generation: u64, result: Result<WidgetData, String>, cx: &mut Context<Self>) {
        #[cfg(test)]
        let began = Instant::now();
        let current = self.scheduler.finished(id, generation);
        self.tasks.remove(&(id.to_owned(), generation));
        if current {
            if let Some(state) = self.widgets.get_mut(id) {
                state.run = None;
                match result {
                    Ok(data) => {
                        state.scene = match &data.shown {
                            Shown::Chart(Ok(model)) => Some(Rc::new(ChartScene::new(Arc::clone(model)))),
                            _ => None,
                        };
                        state.data = Some(Arc::new(data));
                        state.status = Status::Ready;
                    }
                    Err(why) => {
                        state.data = None;
                        state.scene = None;
                        state.status = Status::Failed(why);
                    }
                }
            }
        }
        self.pump(cx);
        cx.notify();
        #[cfg(test)]
        UI_TIMES.lock().unwrap().0.push(began.elapsed().as_secs_f64() * 1000.0);
    }

    /// The refresh clock: asks for the widgets whose interval has passed; drops itself when nothing is shown.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let tab_id = self.tab_id;
        let shown = self.window_active && self.root.read_with(cx, |root, _| root.user_dashboard_shown(tab_id)).unwrap_or(false);
        if !shown {
            self.timer = None;
            self.paused_hidden = true;
            return;
        }
        let intervals: Vec<(String, u64)> = self.dashboard.widgets.iter().filter_map(|widget| self.dashboard.effective_every(widget).seconds().map(|seconds| (widget.id.clone(), seconds))).collect();
        let due = self.scheduler.due(self.now(), true, intervals.iter().map(|(id, seconds)| (id.as_str(), *seconds)));
        if !due.is_empty() {
            self.request_runs(&due, cx);
        }
    }

    /// Whether any widget reloads on its own.
    fn wants_clock(&self) -> bool {
        self.dashboard.widgets.iter().any(|widget| self.dashboard.effective_every(widget) != Every::Off)
    }

    /// Starts the clock when it is wanted and not running.
    pub(in crate::app) fn ensure_clock(&mut self, cx: &mut Context<Self>) {
        if self.timer.is_some() || !self.wants_clock() {
            return;
        }
        self.paused_hidden = false;
        self.timer = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(TICK).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        }));
    }

    /// Whether the clock runs (tests).
    #[cfg(test)]
    pub(in crate::app) fn clock_running(&self) -> bool {
        self.timer.is_some()
    }

    #[cfg(test)]
    pub(in crate::app) fn tick_for_test(&mut self, cx: &mut Context<Self>) {
        self.tick(cx);
    }

    /// Moves the dashboard's clock back in time (tests): the intervals have passed.
    #[cfg(test)]
    pub(in crate::app) fn age_for_test(&mut self, seconds: u64) {
        if let Some(earlier) = self.started.checked_sub(std::time::Duration::from_secs(seconds)) {
            self.started = earlier;
        }
    }

    // ---- the file ---------------------------------------------------------------------------------------------

    /// Writes the dashboard; a refusal (a newer file, a file that does not read) is said and nothing is written.
    pub(in crate::app) fn persist(&mut self, cx: &mut Context<Self>) {
        if self.broken.is_some() {
            self.notice = Some((t!("user_dashboard.not_saved_broken").into_owned(), true));
        } else if let Err(error) = self.store.save(&self.slug, &self.dashboard) {
            self.notice = Some((error.to_string(), true));
        } else {
            self.notice = None;
        }
        cx.notify();
    }

    pub(in crate::app) fn set_refresh(&mut self, every: Every, cx: &mut Context<Self>) {
        self.dashboard.refresh = if every == Every::Off { String::new() } else { every.as_str().to_owned() };
        self.persist(cx);
        self.timer = None;
        self.ensure_clock(cx);
    }

    pub(in crate::app) fn set_filters(&mut self, filters: Vec<Filter>, window: &mut Window, cx: &mut Context<Self>) {
        self.dashboard.filters = filters;
        self.persist(cx);
        self.build_controls(window, cx);
        self.refresh_all(cx);
    }

    /// Adds `widget` (placed on the first free place) or replaces the one with its id; runs it.
    pub(in crate::app) fn apply_widget(&mut self, mut widget: Widget, cx: &mut Context<Self>) {
        let rects: Vec<Rect> = self.dashboard.widgets.iter().filter(|other| other.id != widget.id).map(rect_of).collect();
        match self.dashboard.widgets.iter().position(|other| other.id == widget.id) {
            Some(at) => {
                set_rect(&mut widget, rect_of(&self.dashboard.widgets[at]));
                self.dashboard.widgets[at] = widget.clone();
            }
            None => {
                if self.dashboard.widgets.len() >= MAX_WIDGETS {
                    self.notice = Some((t!("user_dashboard.too_many_widgets", max = MAX_WIDGETS).into_owned(), true));
                    return cx.notify();
                }
                let (w, h) = (widget.layout.w, widget.layout.h);
                let (x, y) = layout::first_free(&rects, w, h);
                set_rect(&mut widget, Rect::new(x, y, w, h));
                self.widgets.insert(widget.id.clone(), WidgetState::new());
                self.dashboard.widgets.push(widget.clone());
            }
        }
        self.persist(cx);
        self.timer = None;
        self.request_runs(std::slice::from_ref(&widget.id), cx);
        self.ensure_clock(cx);
    }

    pub(in crate::app) fn remove_widget(&mut self, id: &str, cx: &mut Context<Self>) {
        self.cancel_run(id);
        self.scheduler.forget(id);
        self.widgets.remove(id);
        self.dashboard.widgets.retain(|widget| widget.id != id);
        let mut rects: Vec<Rect> = self.dashboard.widgets.iter().map(rect_of).collect();
        layout::settle(&mut rects, None);
        for (widget, rect) in self.dashboard.widgets.iter_mut().zip(&rects) {
            set_rect(widget, *rect);
        }
        self.persist(cx);
    }

    // ---- moving and resizing ----------------------------------------------------------------------------------

    fn rects(&self) -> Vec<Rect> {
        match &self.drag {
            Some(drag) => drag.preview.clone(),
            None => self.dashboard.widgets.iter().map(rect_of).collect(),
        }
    }

    /// The pointer moved while a tile is dragged: the grid as it would be dropped here.
    pub(in crate::app) fn drag_move(&mut self, drag: &TileDrag, position: Point<Pixels>, bounds: gpui::Bounds<Pixels>, cx: &mut Context<Self>) {
        if self.dashboard.read_only() {
            return;
        }
        if self.drag.is_none() {
            let base: Vec<Rect> = self.dashboard.widgets.iter().map(rect_of).collect();
            self.drag = Some(DragState { id: drag.id.clone(), resize: drag.resize, origin: None, preview: base.clone(), base });
        }
        let started_at = self.drag_origin.take();
        let Some(state) = self.drag.as_mut() else { return };
        let origin = *state.origin.get_or_insert(started_at.unwrap_or(position));
        let Some(index) = self.dashboard.widgets.iter().position(|widget| widget.id == state.id) else { return };
        let column = f32::from(bounds.size.width) / COLUMNS as f32;
        let dx = layout::cells_moved(f32::from(position.x - origin.x), column);
        let dy = layout::cells_moved(f32::from(position.y - origin.y), ROW_HEIGHT);
        let mut rects = state.base.clone();
        let base = rects[index];
        if state.resize {
            layout::resize_to(&mut rects, index, layout::shifted(base.w, dx), layout::shifted(base.h, dy));
        } else {
            layout::move_to(&mut rects, index, layout::shifted(base.x, dx).min(COLUMNS - 1), layout::shifted(base.y, dy));
        }
        state.preview = rects;
        cx.notify();
    }

    /// The drag ended (dropped, or released anywhere): the previewed grid is kept and written.
    pub(in crate::app) fn drag_end(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.drag.take() else { return };
        if state.preview != state.base {
            for (widget, rect) in self.dashboard.widgets.iter_mut().zip(&state.preview) {
                set_rect(widget, *rect);
            }
            self.persist(cx);
        }
        cx.notify();
    }

    // ---- export -----------------------------------------------------------------------------------------------

    fn tiles(&self) -> Vec<Tile> {
        self.dashboard
            .widgets
            .iter()
            .map(|widget| {
                let state = self.widgets.get(&widget.id);
                let body = match state {
                    Some(WidgetState { status: Status::Failed(why), .. }) => Body::Message { text: why.clone(), error: true },
                    Some(WidgetState { data: Some(data), .. }) => match &data.shown {
                        Shown::Chart(Ok(model)) => Body::Chart(Arc::clone(model)),
                        Shown::Chart(Err(issue)) => Body::Message { text: issue.to_string(), error: false },
                        Shown::Number(value) => Body::Number { value: value.clone().unwrap_or_else(|| "\u{2014}".to_owned()) },
                        Shown::Table => Body::Table {
                            columns: data.source.columns().iter().map(|column| column.name.clone()).collect(),
                            rows: crate::user_dashboard::spec::table_cells(&data.batches, export::TABLE_ROWS_MAX),
                        },
                    },
                    _ => Body::Message { text: t!("user_dashboard.loading").into_owned(), error: false },
                };
                Tile { rect: rect_of(widget), title: widget.title.clone(), body }
            })
            .collect()
    }

    fn filters_line(&self) -> String {
        self.dashboard.filters.iter().filter_map(|filter| self.values.get(&filter.name).filter(|value| !value.is_empty()).map(|value| format!("{} = {value}", filter.name))).collect::<Vec<_>>().join(" · ")
    }

    /// The dashboard as an SVG document (what the export writes).
    #[cfg(test)]
    pub(in crate::app) fn svg(&self) -> String {
        export::compose(&self.dashboard.name, &self.filters_line(), &self.tiles(), &super::super::results::chart::svg_style())
    }

    /// Export PNG / SVG: asks for a file, then renders and writes it off the UI thread.
    pub(in crate::app) fn export(&mut self, png: bool, cx: &mut Context<Self>) {
        let tiles = self.tiles();
        let (title, subtitle) = (self.dashboard.name.clone(), self.filters_line());
        let style = super::super::results::chart::svg_style();
        let name = format!("{}.{}", self.slug, if png { "png" } else { "svg" });
        let prompt = crate::platform::prompt_for_new_path(cx, &crate::platform::save_dialog_dir(), &name);
        cx.spawn(async move |this, cx| {
            let path = match prompt.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return,
                _ => {
                    let _ = this.update(cx, |this, cx| {
                        this.notice = Some((t!("chart.save_dialog_failed").into_owned(), true));
                        cx.notify();
                    });
                    return;
                }
            };
            let shown = path.display().to_string();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let svg = export::compose(&title, &subtitle, &tiles, &style);
                    let bytes = if png { super::super::results::diagram::export::rasterize(&svg).map_err(|error| error.to_string())? } else { svg.into_bytes() };
                    super::super::results::chart::write_beside(&path, &bytes).map_err(|error| error.to_string())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match result {
                    Ok(()) => (t!("chart.saved", format = if png { "PNG" } else { "SVG" }, path = shown).into_owned(), false),
                    Err(error) => (t!("chart.save_failed", path = shown, error = error).into_owned(), true),
                });
                cx.notify();
            });
        })
        .detach();
    }

    // ---- tests ------------------------------------------------------------------------------------------------

    #[cfg(test)]
    pub(in crate::app) fn status_of(&self, id: &str) -> Option<&Status> {
        self.widgets.get(id).map(|state| &state.status)
    }

    /// What the widget shows, as one line (tests): `loading`, `failed: <why>`, `number: <text>` or `ready`.
    #[cfg(test)]
    pub(in crate::app) fn status_text(&self, id: &str) -> String {
        let Some(state) = self.widgets.get(id) else { return "missing".into() };
        match (&state.status, &state.data) {
            (Status::Failed(why), _) => format!("failed: {why}"),
            (Status::Ready, Some(data)) => match &data.shown {
                Shown::Number(value) => format!("number: {}", value.clone().unwrap_or_default()),
                _ => "ready".into(),
            },
            (Status::Idle, _) => "idle".into(),
            _ => "loading".into(),
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn data_of(&self, id: &str) -> Option<Arc<WidgetData>> {
        self.widgets.get(id).and_then(|state| state.data.clone())
    }

    #[cfg(test)]
    pub(in crate::app) fn scheduler_busy(&self) -> (usize, usize) {
        (self.scheduler.running(), self.scheduler.waiting())
    }

    /// Test seam: where the rows of a widget's table are scrolled to.
    #[cfg(test)]
    pub(in crate::app) fn table_scroll_for_test(&self, id: &str) -> gpui::UniformListScrollHandle {
        self.widgets.get(id).map(|state| state.table_scroll.clone()).unwrap_or_default()
    }

    /// The test window is never the active one: tests say what the window is.
    #[cfg(test)]
    pub(in crate::app) fn window_active_for_test(&mut self, active: bool) {
        self.window_active = active;
    }

    /// Edit mode on or off (the sweep).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn set_edit_for_test(&mut self, edit: bool, cx: &mut Context<Self>) {
        self.edit = edit;
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::app) fn drag_active(&self) -> bool {
        self.drag.is_some()
    }

    #[cfg(test)]
    pub(in crate::app) fn edit_mode(&self) -> bool {
        self.edit
    }

    #[cfg(test)]
    pub(in crate::app) fn filter_value(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }
}

impl Drop for UserDashboardView {
    /// Closing the tab cancels what runs and lets go of the sessions.
    fn drop(&mut self) {
        // Whatever is still queued never starts, and what runs ends stale.
        self.scheduler.stop_all();
        let ids: Vec<String> = self.widgets.keys().cloned().collect();
        for id in ids {
            self.cancel_run(&id);
        }
        self.pool.release();
    }
}

pub(in crate::app) fn rect_of(widget: &Widget) -> Rect {
    Rect::new(widget.layout.x, widget.layout.y, widget.layout.w, widget.layout.h)
}

fn set_rect(widget: &mut Widget, rect: Rect) {
    widget.layout.x = rect.x;
    widget.layout.y = rect.y;
    widget.layout.w = rect.w;
    widget.layout.h = rect.h;
}

// ---- drawing -----------------------------------------------------------------------------------------------------

impl UserDashboardView {
    fn control_view(&self, filter: &Filter, cx: &gpui::App) -> gpui::AnyElement {
        let name = filter.name.clone();
        let Some((_, control)) = self.controls.iter().find(|(control_name, _)| *control_name == name) else {
            return div().into_any_element();
        };
        let width = match filter.filter_kind() {
            FilterKind::DateRange => 230.0,
            FilterKind::Date => 120.0,
            FilterKind::Number => 100.0,
            _ => 150.0,
        };
        let shown = if filter.label.is_empty() { filter.name.clone() } else { filter.label.clone() };
        let _ = cx;
        let selector = format!("udash-filter-{name}");
        div()
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .gap(px(5.0))
            .flex_shrink_0()
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).whitespace_nowrap().child(shown))
            .child(div().w(px(width)).child(match control {
                FilterControl::Input(input) => Input::new(input).small().into_any_element(),
                FilterControl::Choice(select) => Select::new(select).with_size(Size::Small).menu_width(px(200.0)).into_any_element(),
            }))
            .into_any_element()
    }

    fn tile(&self, index: usize, rect: Rect, cx: &mut Context<Self>) -> gpui::AnyElement {
        let widget = &self.dashboard.widgets[index];
        let id = widget.id.clone();
        let state = self.widgets.get(&id);
        let loading = state.is_some_and(|state| matches!(state.status, Status::Loading));
        let edit = self.edit && !self.dashboard.read_only();
        let selector_id = id.clone();
        let (edit_id, remove_id, drag_id, resize_id) = (id.clone(), id.clone(), id.clone(), id.clone());
        let mut title_bar = div()
            .id(SharedString::from(format!("udash-handle-{id}")))
            .debug_selector({
                let handle = format!("udash-handle-{id}");
                move || handle.clone()
            })
            .h(px(28.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .child(div().flex_1().min_w_0().truncate().text_size(px(12.0)).text_color(theme::text()).child(widget.title.clone()))
            .when(loading, |bar| bar.child(div().text_size(px(10.0)).text_color(theme::text_faint()).child(t!("user_dashboard.loading"))));
        if edit {
            title_bar = title_bar
                .cursor_grab()
                .on_drag(TileDrag { id: drag_id, resize: false }, {
                    let view = cx.entity().downgrade();
                    move |_, _, window, cx| {
                        let view = view.clone();
                        let at = window.mouse_position();
                        let _ = view.update(cx, |this, _| this.drag_origin = Some(at));
                        cx.new(|cx| {
                            cx.on_release(move |_, app| {
                                let _ = view.update(app, |this, cx| this.drag_end(cx));
                            })
                            .detach();
                            DragGhost
                        })
                    }
                })
                .child(
                    Button::new(SharedString::from(format!("udash-edit-{id}")))
                        .debug_selector({
                            let selector = format!("udash-edit-{id}");
                            move || selector.clone()
                        })
                        .icon(Icon::empty().path("icons/pencil.svg").size(px(12.0)))
                        .compact()
                        .ghost()
                        .tooltip(t!("user_dashboard.edit_widget"))
                        .on_click(cx.listener(move |this, _, window, cx| this.open_widget_editor(Some(edit_id.clone()), window, cx))),
                )
                .child(
                    Button::new(SharedString::from(format!("udash-remove-{id}")))
                        .debug_selector({
                            let selector = format!("udash-remove-{id}");
                            move || selector.clone()
                        })
                        .icon(Icon::empty().path("icons/trash.svg").size(px(12.0)))
                        .compact()
                        .ghost()
                        .tooltip(t!("user_dashboard.remove_widget"))
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_widget(&remove_id, cx))),
                );
        }
        let body = self.tile_body(index, cx);
        let mut tile = div()
            .id(SharedString::from(format!("udash-tile-{id}")))
            .debug_selector(move || format!("udash-widget-{selector_id}"))
            .absolute()
            .left(gpui::relative(rect.x as f32 / COLUMNS as f32))
            .w(gpui::relative(rect.w as f32 / COLUMNS as f32))
            .top(px(rect.y as f32 * ROW_HEIGHT))
            .h(px(rect.h as f32 * ROW_HEIGHT))
            .p(px(GAP))
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .flex_col()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if edit { theme::accent() } else { theme::border() })
                    .bg(theme::surface())
                    .overflow_hidden()
                    .child(title_bar)
                    .child(div().flex_1().min_h_0().px(px(8.0)).pb(px(8.0)).child(body))
                    .when(edit, |tile| {
                        tile.child(
                            div()
                                .id(SharedString::from(format!("udash-resize-{id}")))
                                .debug_selector({
                                    let selector = format!("udash-resize-{id}");
                                    move || selector.clone()
                                })
                                .absolute()
                                .right_0()
                                .bottom_0()
                                .size(px(16.0))
                                .cursor_nwse_resize()
                                .child(Icon::empty().path("icons/grip-vertical.svg").size(px(12.0)).text_color(theme::text_faint()))
                                .on_drag(TileDrag { id: resize_id, resize: true }, {
                                    let view = cx.entity().downgrade();
                                    move |_, _, window, cx| {
                                        let view = view.clone();
                                        let at = window.mouse_position();
                                        let _ = view.update(cx, |this, _| this.drag_origin = Some(at));
                                        cx.new(|cx| {
                                            cx.on_release(move |_, app| {
                                                let _ = view.update(app, |this, cx| this.drag_end(cx));
                                            })
                                            .detach();
                                            DragGhost
                                        })
                                    }
                                }),
                        )
                    }),
            );
        if self.drag.as_ref().is_some_and(|drag| drag.id == widget.id) {
            tile = tile.opacity(0.85);
        }
        tile.into_any_element()
    }

    fn tile_body(&self, index: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let widget = &self.dashboard.widgets[index];
        let Some(state) = self.widgets.get(&widget.id) else { return div().into_any_element() };
        let message = |text: String, error: bool| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px(px(8.0))
                .text_size(px(12.0))
                .text_color(if error { theme::danger() } else { theme::text_muted() })
                .child(text)
                .into_any_element()
        };
        if let Status::Failed(why) = &state.status {
            let selector = format!("udash-error-{}", widget.id);
            return div().debug_selector(move || selector.clone()).size_full().child(message(why.clone(), true)).into_any_element();
        }
        let Some(data) = &state.data else {
            return message(if matches!(state.status, Status::Idle) { String::new() } else { t!("user_dashboard.loading").into_owned() }, false);
        };
        match &data.shown {
            Shown::Number(value) => {
                let selector = format!("udash-number-{}", widget.id);
                div()
                    .debug_selector(move || selector.clone())
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(34.0))
                    .text_color(theme::text())
                    .child(value.clone().unwrap_or_else(|| "\u{2014}".to_owned()))
                    .into_any_element()
            }
            Shown::Chart(Err(issue)) => message(issue.to_string(), false),
            Shown::Chart(Ok(_)) => match &state.scene {
                Some(scene) => {
                    let element = gpui::ElementId::from(SharedString::from(format!("udash-plot-{}", widget.id)));
                    let selector = format!("udash-chart-{}", widget.id);
                    // A column: the chart's own box is `flex_1`, which has no height to take in a plain parent.
                    div().debug_selector(move || selector.clone()).size_full().flex().flex_col().child(chart_body(scene, element, cx)).into_any_element()
                }
                None => div().into_any_element(),
            },
            Shown::Table => self.table_body(&widget.id, data, cx),
        }
    }

    /// A table: a header and a virtualised list, so only the rows on screen are made.
    fn table_body(&self, id: &str, data: &Arc<WidgetData>, cx: &mut Context<Self>) -> gpui::AnyElement {
        let names: Vec<String> = data.source.columns().iter().map(|column| column.name.clone()).collect();
        let rows = data.rows;
        let widget_id = id.to_owned();
        let scroll = self.widgets.get(id).map(|state| state.table_scroll.clone()).unwrap_or_default();
        let list = gpui::uniform_list(
            SharedString::from(format!("udash-table-{id}")),
            rows,
            cx.processor(move |this: &mut Self, range: Range<usize>, _, _| {
                let Some(data) = this.widgets.get(&widget_id).and_then(|state| state.data.clone()) else { return Vec::new() };
                let Some(batch) = data.batches.first() else { return Vec::new() };
                let readers: Vec<crate::grid_arrow::ArrowCellReader<'_>> = batch.columns().iter().map(|column| crate::grid_arrow::ArrowCellReader::new(column.as_ref(), crate::grid_arrow::BinaryDisplay::ByteString)).collect();
                let mut buffer = String::new();
                range
                    .map(|row| {
                        div()
                            .w_full()
                            .h(px(22.0))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(11.5))
                            .children(readers.iter().enumerate().map(|(column, reader)| {
                                let text = if reader.is_null(row) { String::new() } else { reader.text(row, &mut buffer).to_owned() };
                                let selector = format!("udash-td-{widget_id}-{row}-{column}");
                                div().debug_selector(move || selector.clone()).flex_1().min_w_0().truncate().child(text)
                            }))
                    })
                    .collect()
            }),
        )
        .track_scroll(&scroll)
        .size_full();
        // The page around the tiles is a `Scrollable`, whose `ScrollBounce` takes every wheel event over a plain scroll
        // area; wrapped in one too, the table takes part in who owns a gesture.
        let list = gpui_base::ScrollBounce::new(SharedString::from(format!("udash-table-bounce-{id}")), &scroll, list);
        let selector = format!("udash-table-{id}");
        div()
            .debug_selector(move || selector.clone())
            .size_full()
            .flex()
            .flex_col()
            .child(div().h(px(22.0)).flex_shrink_0().flex().items_center().gap(px(8.0)).text_size(px(11.0)).text_color(theme::text_muted()).border_b_1().border_color(theme::border()).children(names.into_iter().enumerate().map(|(column, name)| {
                let selector = format!("udash-th-{id}-{column}");
                div().debug_selector(move || selector.clone()).flex_1().min_w_0().truncate().child(name)
            })))
            .child(div().flex_1().min_h_0().child(list))
            .when(data.truncated, |this| this.child(div().text_size(px(10.0)).text_color(theme::text_faint()).child(t!("user_dashboard.truncated", rows = rows))))
            .into_any_element()
    }
}

impl Render for UserDashboardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        let _timer = RenderTimer(Instant::now());
        // Drawn: the tab is shown, so the clock runs (and catches up with what is overdue) if it was dropped while hidden.
        if self.timer.is_none() && self.window_active {
            self.ensure_clock(cx);
        }
        let tab_id = self.tab_id;
        let read_only = self.dashboard.read_only();
        let edit = self.edit && !read_only;
        let rects = self.rects();
        let height = layout::rows(&rects).max(4) as f32 * ROW_HEIGHT + 2.0 * ROW_HEIGHT;
        let tiles: Vec<gpui::AnyElement> = (0..self.dashboard.widgets.len()).map(|index| self.tile(index, rects.get(index).copied().unwrap_or_else(|| rect_of(&self.dashboard.widgets[index])), cx)).collect();
        let filters: Vec<gpui::AnyElement> = self.dashboard.filters.iter().map(|filter| self.control_view(filter, cx)).collect();
        let subtitle = if let Some(why) = &self.broken {
            why.clone()
        } else if read_only {
            t!("user_dashboard.newer_format").into_owned()
        } else {
            t!("user_dashboard.widgets_count", count = self.dashboard.widgets.len()).into_owned()
        };
        div()
            .id(("udash-view", tab_id))
            .debug_selector(|| "udash-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(
                div()
                    .h(px(48.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .bg(theme::chrome())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Icon::empty().path("icons/layout-dashboard.svg").size(px(16.0)).text_color(theme::accent()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().debug_selector(|| "udash-title".into()).truncate().text_size(px(13.0)).child(self.dashboard.name.clone()))
                            .child(div().debug_selector(|| "udash-subtitle".into()).truncate().text_size(px(11.0)).text_color(if self.broken.is_some() { theme::danger() } else { theme::text_muted() }).child(subtitle)),
                    )
                    .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("user_dashboard.refresh_every")))
                    .child(div().debug_selector(|| "udash-refresh".into()).w(px(100.0)).child(Select::new(&self.refresh_select).small().w_full().disabled(read_only)))
                    .child(
                        Button::new(("udash-refresh-now", tab_id))
                            .debug_selector(|| "udash-refresh-now".into())
                            .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                            .compact()
                            .tooltip(t!("user_dashboard.refresh_now"))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_all(cx))),
                    )
                    .child(
                        Button::new(("udash-filters", tab_id))
                            .debug_selector(|| "udash-filters".into())
                            .label(t!("user_dashboard.filters"))
                            .compact()
                            .disabled(read_only)
                            .on_click(cx.listener(|this, _, window, cx| this.open_filters_editor(window, cx))),
                    )
                    .child(
                        Button::new(("udash-export-png", tab_id))
                            .debug_selector(|| "udash-export-png".into())
                            .label("PNG")
                            .compact()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| this.export(true, cx))),
                    )
                    .child(
                        Button::new(("udash-export-svg", tab_id))
                            .debug_selector(|| "udash-export-svg".into())
                            .label("SVG")
                            .compact()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| this.export(false, cx))),
                    )
                    .when(edit, |bar| {
                        bar.child(
                            Button::new(("udash-add-widget", tab_id))
                                .debug_selector(|| "udash-add-widget".into())
                                .label(t!("user_dashboard.add_widget"))
                                .compact()
                                .on_click(cx.listener(|this, _, window, cx| this.open_widget_editor(None, window, cx))),
                        )
                    })
                    .child(
                        Button::new(("udash-edit-mode", tab_id))
                            .debug_selector(|| "udash-edit-mode".into())
                            .label(if edit { t!("user_dashboard.done") } else { t!("user_dashboard.edit") })
                            .compact()
                            .when(edit, |button| button.primary())
                            .disabled(read_only)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.edit = !this.edit;
                                cx.notify();
                            })),
                    ),
            )
            .when(!filters.is_empty(), |view| {
                view.child(
                    div()
                        .debug_selector(|| "udash-filter-bar".into())
                        .flex_shrink_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_x(px(14.0))
                        .gap_y(px(6.0))
                        .px(px(12.0))
                        .py(px(6.0))
                        .border_b_1()
                        .border_color(theme::border())
                        .children(filters),
                )
            })
            .children(self.notice.clone().map(|(text, error)| {
                div().debug_selector(|| "udash-notice".into()).flex_shrink_0().px(px(12.0)).py(px(5.0)).text_size(px(11.5)).text_color(if error { theme::danger() } else { theme::text_muted() }).child(text)
            }))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    // The official scroll area: a gesture that began on the page stays with it while a table passes
                    // under the cursor (nested plain scroll areas would both scroll).
                    .overflow_y_scrollbar()
                    // Holding a gesture rides on the bounce, which is off by default outside macOS, iOS and Android.
                    .scroll_bounce(true)
                    .id(("udash-scroll", tab_id))
                    // With a tile's own margin, the room its scrollbar needs: a tile's buttons and resize corner stay
                    // clear of it.
                    .pr(crate::ui::SCROLLBAR_GUTTER - px(GAP))
                    .child(
                        div()
                            .id(("udash-grid", tab_id))
                            .debug_selector(|| "udash-grid".into())
                            .relative()
                            .w_full()
                            .h(px(height))
                            .on_drag_move(cx.listener(|this, event: &gpui::DragMoveEvent<TileDrag>, _, cx| {
                                let drag = event.drag(cx).clone();
                                this.drag_move(&drag, event.event.position, event.bounds, cx);
                            }))
                            .children(tiles),
                    ),
            )
    }
}
