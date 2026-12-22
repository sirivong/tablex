//! The Server Dashboard tab: its entity, its clock, and how it looks.
//!
//! One timer per tab, at the interval chosen (the tab's only task besides the sample in flight); pausing drops it, closing the tab
//! drops it with the session. A sample runs on the tab's session, off the UI thread, one at a time (a tick that finds one running
//! waits for the next), and a watchdog cancels a sample that takes too long. The histories are bounded (`series::ChartHistory`: 15
//! minutes, nothing persisted); a card is a few strings and one `SeriesPlot` element, with no entity, listener or timer of its own.
//!
//! A failed or cancelled sample is a gap in every chart and one line of text at the top: the same message again changes nothing, and
//! the next good sample clears it. The tab keeps sampling while it is not the shown one (the history must not have holes); closing it,
//! pausing it and closing its connection stop the reading.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{Entity, SharedString, Subscription, Task, WeakEntity};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{ActiveTheme, IndexPath};

use super::engine::{Family, Sample, Top, TopQuery};
use super::plot::{axis_top, SeriesPlot, WallClock};
use super::replication::{self, Replication};
use super::series::{eval_chart, format_value, ChartDef, ChartHistory, Raw, Unit};
use super::engine::Clock;
use super::session::{real_clock, release, with_session, Cancel, SessionSource, Slot};
use super::super::*;
use crate::sql_account::catalog::ReadError;

/// The refresh choices, in seconds.
const INTERVALS: [u64; 5] = [1, 2, 5, 10, 30];
/// The interval a new tab starts with.
const DEFAULT_INTERVAL: u64 = 5;
/// How long a sample may take before it is cancelled.
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(10);
/// The height of a card's plot.
const PLOT_HEIGHT: f32 = 84.0;

/// The title of a chart in the interface language.
fn chart_title(id: &str) -> std::borrow::Cow<'static, str> {
    match id {
        "sessions" => t!("dashboard.chart_sessions"),
        "tps" => t!("dashboard.chart_tps"),
        "rows_read" => t!("dashboard.chart_rows_read"),
        "rows_written" => t!("dashboard.chart_rows_written"),
        "cache_hit" => t!("dashboard.chart_cache_hit"),
        "blocks_read" => t!("dashboard.chart_blocks_read"),
        "locks_waiting" => t!("dashboard.chart_locks_waiting"),
        "longest_query" => t!("dashboard.chart_longest_query"),
        "db_size" => t!("dashboard.chart_db_size"),
        "threads" => t!("dashboard.chart_threads"),
        "qps" => t!("dashboard.chart_qps"),
        "bp_hit" => t!("dashboard.chart_bp_hit"),
        "slow_queries" => t!("dashboard.chart_slow_queries"),
        "lock_waits" => t!("dashboard.chart_lock_waits"),
        "traffic" => t!("dashboard.chart_traffic"),
        "running_queries" => t!("dashboard.chart_running_queries"),
        "connections" => t!("dashboard.chart_connections"),
        "memory" => t!("dashboard.chart_memory"),
        "failed_queries" => t!("dashboard.chart_failed_queries"),
        "rows_inserted" => t!("dashboard.chart_rows_inserted"),
        "clients" => t!("dashboard.chart_clients"),
        "ops" => t!("dashboard.chart_ops"),
        "hit_ratio" => t!("dashboard.chart_hit_ratio"),
        "keys" => t!("dashboard.chart_keys"),
        "ops_read" => t!("dashboard.chart_ops_read"),
        "ops_write" => t!("dashboard.chart_ops_write"),
        "docs_read" => t!("dashboard.chart_docs_read"),
        "docs_written" => t!("dashboard.chart_docs_written"),
        "wt_cache" => t!("dashboard.chart_wt_cache"),
        "active_clients" => t!("dashboard.chart_active_clients"),
        "batch_requests" => t!("dashboard.chart_batch_requests"),
        "page_life" => t!("dashboard.chart_page_life"),
        "lock_wait_rate" => t!("dashboard.chart_lock_wait_rate"),
        "deadlocks" => t!("dashboard.chart_deadlocks"),
        "executions" => t!("dashboard.chart_executions"),
        "physical_io" => t!("dashboard.chart_physical_io"),
        "redo" => t!("dashboard.chart_redo"),
        "parses" => t!("dashboard.chart_parses"),
        "commits" => t!("dashboard.chart_commits"),
        "lock_events" => t!("dashboard.chart_lock_events"),
        "sort_overflows" => t!("dashboard.chart_sort_overflows"),
        "log_used" => t!("dashboard.chart_log_used"),
        "tx_gap" => t!("dashboard.chart_tx_gap"),
        "repl_lag" => t!("replication.lag_chart"),
        other => other.to_owned().into(),
    }
}

/// The name of a series in the interface language (the engine tables keep it in English).
fn series_label(english: &str) -> std::borrow::Cow<'static, str> {
    match english {
        "Active" => t!("dashboard.s_active"),
        "Idle" => t!("dashboard.s_idle"),
        "Idle in transaction" => t!("dashboard.s_idle_in_transaction"),
        "Returned" => t!("dashboard.s_returned"),
        "Fetched" => t!("dashboard.s_fetched"),
        "Inserted" => t!("dashboard.s_inserted"),
        "Updated" => t!("dashboard.s_updated"),
        "Deleted" => t!("dashboard.s_deleted"),
        "Connected" => t!("dashboard.s_connected"),
        "Running" => t!("dashboard.s_running"),
        "In" => t!("dashboard.s_in"),
        "Out" => t!("dashboard.s_out"),
        "Query" => t!("dashboard.s_query"),
        "Getmore" => t!("dashboard.s_getmore"),
        "Used" => t!("dashboard.s_used"),
        "Maximum" => t!("dashboard.s_maximum"),
        "Readers" => t!("dashboard.s_readers"),
        "Writers" => t!("dashboard.s_writers"),
        "Reads" => t!("dashboard.s_reads"),
        "Writes" => t!("dashboard.s_writes"),
        "Total" => t!("dashboard.s_total"),
        "Hard" => t!("dashboard.s_hard"),
        "Read" => t!("dashboard.s_read"),
        "Committed" => t!("dashboard.s_committed"),
        "Rolled back" => t!("dashboard.s_rolled_back"),
        "Lock waits" => t!("dashboard.s_lock_waits"),
        "Deadlocks" => t!("dashboard.s_deadlocks"),
        "Lock timeouts" => t!("dashboard.s_lock_timeouts"),
        "Available" => t!("dashboard.s_available"),
        "Sequential" => t!("dashboard.s_sequential"),
        "Indexed" => t!("dashboard.s_indexed"),
        other => other.to_owned().into(),
    }
}

/// One card: what it draws and the history behind it.
struct ChartState {
    def: &'static ChartDef,
    title: SharedString,
    /// What the tooltip names each series by (a one-series card is named by its title).
    labels: Vec<SharedString>,
    /// Shared with the plot element: a sample changes it in place while no frame holds it.
    history: Rc<ChartHistory>,
}

pub(in crate::app) struct DashboardView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    connection: String,
    family: Family,
    charts: Vec<ChartState>,
    /// Top queries (PostgreSQL with `pg_stat_statements`); `None`: the card is hidden.
    top: Option<Vec<TopQuery>>,
    /// The Replication section as the last good sample read it, and the history of its lag (a card of its own, in the section).
    repl: Replication,
    lag: ChartState,
    /// The scroll of the cards (the sweep scrolls it to the Replication section).
    scroll: gpui::ScrollHandle,
    /// The reading before the last good one: counters need two.
    prev: Option<Raw>,
    /// The dashboard's clock at its first point, and the local time it was.
    wall: Option<WallClock>,
    interval_select: Entity<SelectState<Vec<SharedString>>>,
    interval: u64,
    paused: bool,
    /// The one clock: `None` while paused or disconnected.
    timer: Option<Task<()>>,
    session: Slot,
    cancel: Cancel,
    /// The clock of the last sample's source: what stamps a gap.
    clock: Clock,
    /// A sample is running: no other starts until it ends.
    loading: bool,
    /// Counts the times the connection closed under the tab: a sample asked for before is dropped.
    released: u64,
    /// The watchdog of the sample in flight.
    watchdog: Option<Task<()>>,
    /// The sample in flight took too long and was given up on: what it answers is dropped.
    abandoned: bool,
    samples: usize,
    error: Option<String>,
    disconnected: bool,
    _subscriptions: Vec<Subscription>,
}

impl DashboardView {
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, connection: String, family: Family, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let charts = family
            .charts()
            .iter()
            .map(|def| ChartState {
                def,
                title: chart_title(def.id).into_owned().into(),
                labels: def.series.iter().map(|series| SharedString::from(if series.label.is_empty() { chart_title(def.id).into_owned() } else { series_label(series.label).into_owned() })).collect(),
                history: Rc::new(ChartHistory::new(def.series.len())),
            })
            .collect();
        let lag_title: SharedString = chart_title(replication::LAG_KEY).into_owned().into();
        let lag = ChartState { def: &replication::LAG_CHART, labels: vec![lag_title.clone()], title: lag_title, history: Rc::new(replication::lag_history()) };
        let labels: Vec<SharedString> = INTERVALS.iter().map(|seconds| SharedString::from(format!("{seconds} s"))).collect();
        let at = INTERVALS.iter().position(|seconds| *seconds == DEFAULT_INTERVAL).unwrap_or(0);
        let interval_select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(at)), window, cx));
        let subscriptions = vec![cx.subscribe(&interval_select, |this: &mut Self, _, event: &SelectEvent<Vec<SharedString>>, cx| {
            if let SelectEvent::Confirm(Some(label)) = event {
                if let Some(seconds) = INTERVALS.iter().find(|seconds| format!("{seconds} s") == label.as_ref()) {
                    this.set_interval(*seconds, cx);
                }
            }
        })];
        Self {
            root,
            tab_id,
            connection,
            family,
            charts,
            top: None,
            repl: Replication::default(),
            lag,
            scroll: gpui::ScrollHandle::new(),
            prev: None,
            wall: None,
            interval_select,
            interval: DEFAULT_INTERVAL,
            paused: false,
            timer: None,
            session: Slot::default(),
            cancel: Cancel::default(),
            clock: real_clock(),
            loading: false,
            released: 0,
            watchdog: None,
            abandoned: false,
            samples: 0,
            error: None,
            disconnected: false,
            _subscriptions: subscriptions,
        }
    }

    /// Where the tab's session comes from, asked of the app (not while the app is being updated: `start` is handed it instead).
    fn source(&self, cx: &gpui::App) -> Result<SessionSource, String> {
        self.root.read_with(cx, |root, _| root.dashboard_source(&self.connection)).unwrap_or_else(|_| Err(t!("dashboard.window_closing").into_owned()))
    }

    // ---- sampling --------------------------------------------------------------------------------------------

    /// The first sample and the clock, with what the app made.
    pub(in crate::app) fn start(&mut self, source: Result<SessionSource, String>, cx: &mut Context<Self>) {
        self.start_timer(cx);
        self.sample(source, cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let source = self.source(cx);
        // A source is only made for an open connection.
        self.disconnected &= source.is_err();
        self.sample(source, cx);
    }

    fn sample(&mut self, source: Result<SessionSource, String>, cx: &mut Context<Self>) {
        // One at a time: a slow server is asked once, not once per tick.
        if self.loading || self.disconnected {
            return;
        }
        self.loading = true;
        let clock = source.as_ref().map_or_else(|_| real_clock(), SessionSource::clock);
        self.clock = Arc::clone(&clock);
        let (slot, cancel, family, released) = (Arc::clone(&self.session), Arc::clone(&self.cancel), self.family, self.released);
        self.watchdog = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAMPLE_TIMEOUT).await;
            let _ = this.update(cx, |this, cx| this.timed_out(cx));
        }));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || {
                    let result = with_session(&slot, source, &cancel, |live| {
                        let (session, probe) = live.session();
                        family.sample(session, probe, &clock)
                    });
                    (clock(), result)
                })
                .await
            });
            let (at, result) = work.await;
            let _ = this.update(cx, |this, cx| this.sampled(released, at, result, cx));
        })
        .detach();
    }

    /// The sample in flight has taken too long: cancel it (the statement of a SQL server), and show a gap and why, once.
    fn timed_out(&mut self, cx: &mut Context<Self>) {
        if !self.loading || self.abandoned {
            return;
        }
        self.abandoned = true;
        // The cancel is a round trip to the server: off the UI thread.
        super::session::cancel_off_thread(&self.cancel);
        let at = (self.clock)();
        self.fail(at, t!("dashboard.timed_out", seconds = SAMPLE_TIMEOUT.as_secs()).into_owned(), cx);
    }

    fn sampled(&mut self, released: u64, at: f64, result: Result<Sample, ReadError>, cx: &mut Context<Self>) {
        if released != self.released {
            return;
        }
        self.loading = false;
        self.watchdog = None;
        if std::mem::take(&mut self.abandoned) {
            // Its gap and its message were shown when it was given up on.
            return;
        }
        match result {
            Ok(sample) => self.take(sample, cx),
            Err(error) => self.fail(at, error.to_string(), cx),
        }
    }

    fn wall_at(&mut self, at: f64) {
        self.wall.get_or_insert_with(|| WallClock { at, local: chrono::Local::now() });
    }

    fn take(&mut self, sample: Sample, cx: &mut Context<Self>) {
        let Sample { raw, top, repl } = sample;
        self.wall_at(raw.at);
        Rc::make_mut(&mut self.lag.history).push(raw.at, &[repl.lag()]);
        self.repl = repl;
        for chart in &mut self.charts {
            let values = eval_chart(chart.def, &raw, self.prev.as_ref());
            Rc::make_mut(&mut chart.history).push(raw.at, &values);
        }
        self.prev = Some(raw);
        match top {
            Top::Hidden => self.top = None,
            Top::Keep => {}
            Top::Rows(rows) => self.top = Some(rows),
        }
        self.error = None;
        self.samples += 1;
        cx.notify();
    }

    /// A gap in every chart, and `message` at the top.
    fn fail(&mut self, at: f64, message: String, cx: &mut Context<Self>) {
        self.wall_at(at);
        for chart in &mut self.charts {
            Rc::make_mut(&mut chart.history).push(at, &[]);
        }
        Rc::make_mut(&mut self.lag.history).push(at, &[]);
        self.error = Some(message);
        self.samples += 1;
        cx.notify();
    }

    // ---- the clock -------------------------------------------------------------------------------------------

    fn set_interval(&mut self, seconds: u64, cx: &mut Context<Self>) {
        self.interval = seconds;
        if !self.paused && !self.disconnected {
            self.start_timer(cx);
        }
        cx.notify();
    }

    fn start_timer(&mut self, cx: &mut Context<Self>) {
        let every = crate::auto_refresh::interval_duration(self.interval);
        self.timer = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(every).await;
            if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                break;
            }
        }));
    }

    /// Pause stops the reading (no timer, no query); Resume reads at once and starts the clock again.
    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        self.paused = !self.paused;
        if self.paused {
            self.timer = None;
        } else if !self.disconnected {
            self.start_timer(cx);
            self.refresh(cx);
        }
        cx.notify();
    }

    /// The connection closed: the tab lets go of its session, stops its clock and says so. What it shows stays as it was read.
    pub(in crate::app) fn connection_released(&mut self, cx: &mut Context<Self>) {
        self.disconnected = true;
        self.released += 1;
        self.loading = false;
        self.abandoned = false;
        self.watchdog = None;
        self.cancel = Cancel::default();
        self.timer = None;
        release(&mut self.session);
        self.error = Some(t!("dashboard.connection_closed").into_owned());
        cx.notify();
    }

    /// The connection is open again: the tab reads again, and the clock starts again unless the tab is paused.
    pub(in crate::app) fn connection_reopened(&mut self, source: Result<SessionSource, String>, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.disconnected) {
            return;
        }
        self.error = None;
        // The next sample may be another server's (the connection was edited meanwhile): no rate is worked out across the two, and
        // what only the old one said is not shown as the new one's.
        self.prev = None;
        self.top = None;
        self.repl = Replication::default();
        if self.paused {
            cx.notify();
        } else {
            self.start(source, cx);
        }
    }

    /// Test seam: takes `sample` as if the server had answered it (the sweep fills 15 minutes of history without waiting for them).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn feed(&mut self, sample: Sample, cx: &mut Context<Self>) {
        self.take(sample, cx);
    }

    /// Test seam: scrolls the cards to their end, where the Replication section is (the layout must have run once so the end is known).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn scroll_to_end_for_capture(&self, cx: &mut Context<Self>) {
        self.scroll.set_offset(gpui::point(px(0.0), -self.scroll.max_offset().y));
        cx.notify();
    }

    /// Test seam: stops the clock (the sweep moves fake time a long way; a tick must not read over the history it feeds).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn stop_clock(&mut self) {
        self.timer = None;
    }

    /// Test seam: a reading that failed at `at`.
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn feed_failure(&mut self, at: f64, message: String, cx: &mut Context<Self>) {
        self.fail(at, message, cx);
    }

    /// Where the cancel of the statement in flight is kept (tests put a cancel there).
    #[cfg(test)]
    pub(in crate::app) fn cancel_slot(&self) -> Cancel {
        Arc::clone(&self.cancel)
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> Snapshot {
        Snapshot {
            charts: self
                .charts
                .iter()
                .map(|chart| ChartSnapshot {
                    id: chart.def.id,
                    title: chart.title.to_string(),
                    values: chart.history.series.iter().map(|series| series.iter().copied().collect()).collect(),
                    extent: chart.history.extent.clone(),
                    current: (0..chart.def.series.len()).map(|series| chart.history.current(series)).collect(),
                })
                .collect(),
            interval: self.interval,
            paused: self.paused,
            timer_running: self.timer.is_some(),
            loading: self.loading,
            error: self.error.clone(),
            samples: self.samples,
            top: self.top.clone(),
            replication: self.repl.clone(),
            lag: self.lag.history.series[0].iter().copied().collect(),
            disconnected: self.disconnected,
        }
    }

    // ---- drawing ---------------------------------------------------------------------------------------------

    fn card(&self, chart: &ChartState, index: usize, cx: &gpui::App) -> gpui::Div {
        let (def, history) = (chart.def, &chart.history);
        let id = def.id;
        let theme = cx.theme();
        let colors = vec![theme.chart_1, theme.chart_2, theme.chart_3];
        let multi = def.series.len() > 1;
        let value_of = |series: usize| history.current(series).map_or_else(|| "\u{2014}".to_owned(), |value| format_value(def.unit, value));
        let extent = history.extent.iter().flatten().fold(None, |extent: Option<(f64, f64)>, (lo, hi)| Some(extent.map_or((*lo, *hi), |(a, b)| (a.min(*lo), b.max(*hi)))));
        let range = match extent {
            Some((lo, hi)) => t!("dashboard.range", min = format_value(def.unit, lo), max = format_value(def.unit, hi)).into_owned(),
            None if self.samples == 0 => t!("dashboard.reading").into_owned(),
            None => t!("dashboard.not_available").into_owned(),
        };
        let plot = SeriesPlot {
            history: Rc::clone(history),
            unit: def.unit,
            colors: colors.clone(),
            labels: chart.labels.clone(),
            top: axis_top(def.unit, history.highest()),
            id: ("dashboard-plot", index).into(),
            grid: theme.chart_grid,
            background: theme.background,
            wall: self.wall.unwrap_or(WallClock { at: 0.0, local: chrono::Local::now() }),
        };
        div()
            .debug_selector(move || format!("dashboard-card-{id}"))
            .w(px(300.0))
            .flex_grow(1.0)
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(12.0)).text_color(theme::text_muted()).child(chart.title.clone()))
                    .when(!multi, |this| this.child(div().debug_selector(move || format!("dashboard-value-{id}")).text_size(px(16.0)).child(value_of(0)))),
            )
            .when(multi, |this| {
                this.child(div().flex().flex_wrap().gap_x(px(12.0)).gap_y(px(2.0)).children((0..def.series.len()).map(|series| {
                    div()
                        .debug_selector(move || format!("dashboard-value-{id}-{series}"))
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .text_size(px(12.0))
                        .child(div().size(px(8.0)).rounded_full().bg(colors[series % colors.len()]))
                        .child(div().text_color(theme::text_muted()).child(chart.labels[series].clone()))
                        .child(div().child(value_of(series)))
                })))
            })
            .child(div().debug_selector(move || format!("dashboard-plot-{id}")).h(px(PLOT_HEIGHT)).w_full().child(plot))
            .child(div().debug_selector(move || format!("dashboard-range-{id}")).text_size(px(11.0)).text_color(theme::text_faint()).child(range))
    }

    fn top_card(&self, rows: &[TopQuery]) -> gpui::Div {
        let cell = |width: f32| div().w(px(width)).flex_shrink_0().text_right().truncate();
        div()
            .debug_selector(|| "dashboard-top".into())
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(8.0))
                    .child(div().text_size(px(12.0)).child(t!("dashboard.top_queries")))
                    .child(div().text_size(px(11.0)).text_color(theme::text_faint()).child(t!("dashboard.top_queries_note"))),
            )
            .child(
                div()
                    .flex()
                    .gap(px(10.0))
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(div().flex_1().min_w_0().child(t!("dashboard.col_query")))
                    .child(cell(70.0).child(t!("dashboard.col_calls")))
                    .child(cell(90.0).child(t!("dashboard.col_total")))
                    .child(cell(80.0).child(t!("dashboard.col_mean")))
                    .child(cell(80.0).child(t!("dashboard.col_rows"))),
            )
            .children(rows.iter().enumerate().map(|(at, row)| {
                div()
                    .debug_selector(move || format!("dashboard-top-row-{at}"))
                    .flex()
                    .gap(px(10.0))
                    .text_size(px(11.5))
                    .child(div().flex_1().min_w_0().truncate().child(row.query.clone()))
                    .child(cell(70.0).child(format_value(Unit::Count, row.calls)))
                    .child(cell(90.0).child(format_value(Unit::Millis, row.total_ms)))
                    .child(cell(80.0).child(format_value(Unit::Millis, row.mean_ms)))
                    .child(cell(80.0).child(format_value(Unit::Count, row.rows)))
            }))
    }
}

/// What the tests read of a tab.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) charts: Vec<ChartSnapshot>,
    pub(in crate::app) interval: u64,
    pub(in crate::app) paused: bool,
    pub(in crate::app) timer_running: bool,
    pub(in crate::app) loading: bool,
    pub(in crate::app) error: Option<String>,
    /// Good samples and failed ones.
    pub(in crate::app) samples: usize,
    pub(in crate::app) top: Option<Vec<TopQuery>>,
    pub(in crate::app) replication: Replication,
    /// The history of the worst lag, every point of it (`None`: a gap).
    pub(in crate::app) lag: Vec<Option<f64>>,
    pub(in crate::app) disconnected: bool,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct ChartSnapshot {
    pub(in crate::app) id: &'static str,
    pub(in crate::app) title: String,
    /// Per series, every point of the history (`None`: a gap).
    pub(in crate::app) values: Vec<Vec<Option<f64>>>,
    pub(in crate::app) extent: Vec<Option<(f64, f64)>>,
    pub(in crate::app) current: Vec<Option<f64>>,
}

impl Drop for DashboardView {
    /// Closing the tab ends its session (off the UI thread) and, with the tasks, its clock.
    fn drop(&mut self) {
        release(&mut self.session);
    }
}

impl Render for DashboardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let paused = self.paused;
        let subtitle = match (self.samples, &self.error) {
            (0, None) => t!("dashboard.reading").into_owned(),
            _ if paused => t!("dashboard.paused").into_owned(),
            _ => t!("dashboard.window", seconds = self.interval).into_owned(),
        };
        let cards: Vec<_> = self.charts.iter().enumerate().map(|(index, chart)| self.card(chart, index, cx)).collect();
        let lag_card = self.repl.lag().map(|_| self.card(&self.lag, self.charts.len(), cx));
        let replication = replication::section(&self.repl, lag_card);
        div()
            .id(("dashboard-view", tab_id))
            .debug_selector(|| "dashboard-view".into())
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
                            .child(div().debug_selector(|| "dashboard-title".into()).truncate().text_size(px(13.0)).child(t!("dashboard.title")))
                            .child(div().debug_selector(|| "dashboard-subtitle".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(subtitle)),
                    )
                    .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("dashboard.every")))
                    .child(div().debug_selector(|| "dashboard-interval".into()).w(px(90.0)).child(Select::new(&self.interval_select).small().w_full()))
                    .child(
                        Button::new(("dashboard-pause", tab_id))
                            .debug_selector(|| "dashboard-pause".into())
                            .label(if paused { t!("dashboard.resume") } else { t!("dashboard.pause") })
                            .icon(Icon::empty().path(if paused { "icons/play.svg" } else { "icons/pause.svg" }).size(px(12.0)))
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_pause(cx))),
                    ),
            )
            .children(self.error.clone().map(|text| {
                div()
                    .debug_selector(|| "dashboard-error".into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .text_size(px(11.5))
                    .text_color(theme::danger())
                    .child(t!("dashboard.reading_failed", error = text))
            }))
            .child(
                div()
                    .id(("dashboard-scroll", tab_id))
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(12.0))
                    .child(div().flex().flex_wrap().gap(px(12.0)).children(cards).children(replication).children(self.top.as_ref().map(|rows| self.top_card(rows)))),
            )
    }
}
