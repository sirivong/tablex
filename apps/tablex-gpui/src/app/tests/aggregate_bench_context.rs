// Frame-paced benchmark of the MongoDB Aggregate builder, hosted like `sidebar_bench_context.rs` on GPUI's
// `BenchAppContext`: the real `Root` + `AppRoot` window, headless Metal, one input callback per frame, allocations
// from the crate's counting allocator. Run on demand:
//
//   RUST_MIN_STACK=16777216 cargo test --release -j 4 -p tablex-gpui --features bench aggregate_bench_context -- --ignored --nocapture --test-threads=1
//
// `AGG_BENCH_ONLY=<text>[,<text>]` runs only the cases whose label contains one of them; `AGG_BENCH_REPORT=1` also
// prints GPUI's own report (window draw time, foreground work) of each case; `AGG_BENCH_SECONDS=<n>` measures
// each case for n seconds instead of 2 (long enough to attach a profiler).
//
// A case is a pipeline of N stages (small sample, the fixture answers 20 documents) in a window of a width, and what
// happens in it, one thing per frame:
//
// * typing:  one character typed into the body editor of the first stage (Stages) or into the Text editor.
// * scroll:  one wheel tick over the stage list.
// * idle:    `AppRoot` notified, nothing else changes (the cost of an unrelated notify).
//
// A `-table` case shows the stage outputs as tables instead of the list (the default).
//
// Per frame the table reports time, allocations, bytes, and how many times the `AppRoot`, the aggregate editor, its
// stage cards and the tree rows they list were rendered, and how often the pipeline was re-analysed. No perf
// asserts: the numbers are informational.

const AG_FRAMES: u64 = 120;
static AG_SETTLES: AtomicU64 = AtomicU64::new(0);
const AG_TYPED: &str = "{ active: true, score: { $gt: 10 }, name: \"abc\" }";
const AG_PIPELINE: &str = "[{ $match: { active: true } }, { $group: { _id: \"$status\", total: { $sum: \"$amount\" } } }, { $sort: { total: -1 } }, { $project: { total: 1 } }, { $limit: 5 }]";

/// Five stages of the size a real pipeline has: bodies of 8 to 14 lines once formatted.
const AG_RICH: &str = "[{ $match: { status: { $in: [\"active\", \"pending\", \"review\"] }, createdAt: { $gte: ISODate(\"2024-01-01\"), $lt: ISODate(\"2025-01-01\") }, $or: [{ amount: { $gt: 100 } }, { priority: \"high\" }, { tags: { $all: [\"a\", \"b\"] } }], \"customer.region\": { $nin: [\"x\", \"y\"] } } }, { $group: { _id: { region: \"$customer.region\", status: \"$status\" }, total: { $sum: \"$amount\" }, avg: { $avg: \"$amount\" }, max: { $max: \"$amount\" }, min: { $min: \"$amount\" }, count: { $sum: 1 }, first: { $first: \"$createdAt\" }, last: { $last: \"$createdAt\" }, items: { $push: \"$sku\" } } }, { $project: { region: \"$_id.region\", status: \"$_id.status\", total: 1, avg: { $round: [\"$avg\", 2] }, spread: { $subtract: [\"$max\", \"$min\"] }, count: 1, first: 1, last: 1, itemCount: { $size: \"$items\" } } }, { $sort: { total: -1, count: -1 } }, { $limit: 20 }]";

#[derive(Clone, Copy, PartialEq)]
enum AgAction {
    /// A character into the first stage's body (Stages) or the Text editor.
    Typing,
    /// One wheel tick per frame over the stage list, back and forth.
    Scroll,
    /// `cx.notify()` on AppRoot every frame.
    Idle,
    /// The first stage's body edited once, then 700 ms of turns (sleeping 1 ms between): the turn with the
    /// previews arriving (after the 400 ms debounce) shows as the longest.
    Settle,
    /// A stage added at the end (the previous session's one removed first): the turn that draws its new
    /// card, with the editors it creates, is the longest.
    AddStage,
}

#[derive(Clone, Copy)]
struct AgCase {
    label: &'static str,
    stages: usize,
    text_mode: bool,
    /// Stages of the size of a real pipeline (`AG_RICH`), typed into at the end of the first body.
    rich: bool,
    /// "Suggestions while typing" switched off (what a keystroke costs without the completion request).
    no_completion: bool,
    /// The pipeline was run: its output (the Mongo result of 20 documents) shows beside the editor.
    ran: bool,
    /// The stage outputs show as a table (the default view is the list).
    table: bool,
    width: f32,
    action: AgAction,
}

#[derive(Clone, Copy)]
struct AgStamp {
    at: Instant,
    allocations: u64,
    bytes: u64,
    renders: u64,
    editors: u64,
    cards: u64,
    tree_rows: u64,
    derives: u64,
    editor_ns: u64,
    edit_ns: u64,
    editor_bytes: u64,
    root_ns: u64,
    pane_ns: u64,
}

fn ag_stamp() -> AgStamp {
    use crate::app::aggregate::view::passes;
    let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    AgStamp {
        at: Instant::now(),
        allocations: crate::grid_bench::allocation_count(),
        bytes: crate::grid_bench::allocation_bytes(),
        renders: crate::app::frame_count(),
        editors: count(&passes::EDITOR),
        cards: count(&passes::CARDS),
        tree_rows: count(&passes::TREE_ROWS),
        derives: crate::aggregate::derive_runs() as u64,
        editor_ns: count(&passes::EDITOR_NS),
        edit_ns: count(&passes::EDIT_NS),
        editor_bytes: count(&passes::EDITOR_BYTES),
        root_ns: count(&passes::ROOT_NS),
        pane_ns: count(&passes::PANE_NS),
    }
}

type AgLog = Rc<RefCell<Vec<Vec<AgStamp>>>>;

struct AgSession {
    app: gpui::Entity<AppRoot>,
    tab_id: u64,
    case: AgCase,
    stopped: Arc<AtomicBool>,
    stamps: Vec<AgStamp>,
    log: AgLog,
}

impl Drop for AgSession {
    fn drop(&mut self) {
        self.log.borrow_mut().push(std::mem::take(&mut self.stamps));
    }
}

fn open_aggregate_window(cx: &mut gpui::BenchAppContext<'_, '_>, case: AgCase) -> (gpui::AnyWindowHandle, gpui::Entity<AppRoot>, u64) {
    cx.update(|app| {
        gpui_component::init(app);
        theme::init(app);
        actions::bind_keys(app);
    });
    let scenario = UiScenario {
        kind: crate::ui_scenario::ScenarioKind::ConnectionTree,
        fixture: FixtureKind::Sample,
        delay: Duration::ZERO,
        timeout_delay: Duration::ZERO,
    };
    let task = cx.update(|app| {
        let bounds = gpui::Bounds { origin: gpui::point(gpui::px(0.0), gpui::px(0.0)), size: gpui::size(gpui::px(case.width), gpui::px(850.0)) };
        app.open_window(gpui::WindowOptions { window_bounds: Some(gpui::WindowBounds::Windowed(bounds)), ..Default::default() }, |window, cx| {
            let view = cx.new(|cx| AppRoot::new_for_scenario(scenario, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
    });
    let opened = std::rc::Rc::new(std::cell::RefCell::new(None));
    let sink = opened.clone();
    cx.foreground_executor().spawn(async move { *sink.borrow_mut() = Some(task.await) }).detach();
    let handle = cx.run_until(|| opened.borrow_mut().take()).expect("the benchmark window should open");
    cx.update(|app| app.update_window(handle.into(), |_, window, _| window.activate_window()))
        .expect("the benchmark window should activate");
    let root = handle.entity(&*cx).expect("window root should be alive");
    let app = cx.read(|cx| root.read(cx).view().clone().downcast::<AppRoot>().expect("root should contain AppRoot"));
    cx.settle();
    if case.no_completion {
        // After the app's own settings were applied (they set the global).
        cx.update(|app| app.set_global(crate::app::completion::CompletionPrefs { auto_trigger: false }));
    }

    let tab_id = app.update(cx, |this, cx| {
        this.seed_connection_tree_scenario();
        let id = crate::ui_fixture::MONGO_ID;
        let epoch = this.sessions.begin_connect(id).expect("connect starts");
        this.sessions.finish_connect(id, epoch, Ok(()));
        let mut draft = crate::aggregate::AggregateDraft::new();
        draft.apply_text(if case.rich { AG_RICH } else { AG_PIPELINE }).expect("the pipeline applies");
        // The first `stages` stages of it.
        draft.stages.truncate(case.stages);
        draft.sync_text_from_stages();
        if !case.text_mode {
            draft.set_mode(crate::aggregate::EditorMode::Stages).expect("stages mode");
        }
        let tab_id = this.open_aggregate_tab(id, "fixture_db_0", "fixture_collection_00", draft, cx);
        cx.notify();
        tab_id
    });
    // The first render starts the previews: wait for the debounce and the answers.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        cx.run_until_idle();
        let ready = app.read_with(cx, |this, _| {
            this.aggregate_ui.tab(tab_id).is_some_and(|ui| {
                let all = if case.text_mode { ui.main.is_some() } else { ui.stage_previews.len() == case.stages };
                all && ui.slot(if case.text_mode { crate::app::aggregate::SlotKey::Main } else { crate::app::aggregate::SlotKey::Stage(this.aggregate_draft(tab_id).unwrap().stages[0].id) }).is_some_and(|slot| slot.status == crate::app::aggregate::PreviewStatus::Ready)
                    && ui.stage_previews.values().all(|slot| slot.status == crate::app::aggregate::PreviewStatus::Ready)
            })
        });
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "the previews of the aggregate tab never arrived");
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.settle();
    let handle: gpui::AnyWindowHandle = handle.into();
    if case.table {
        app.update(cx, |this, cx| {
            for id in this.aggregate_draft(tab_id).map(|draft| draft.stages.iter().map(|stage| stage.id).collect::<Vec<_>>()).unwrap_or_default() {
                this.set_stage_view(tab_id, id, crate::app::aggregate::view::AggregateResultView::Table, cx);
            }
        });
        cx.settle();
    }
    if case.ran {
        with_window(cx, handle, |window, cx| app.update(cx, |this, cx| this.run_aggregate(tab_id, window, cx)));
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.read_with(cx, |this, _| this.active_grid().row_count()) == 0 {
            cx.run_until_idle();
            assert!(Instant::now() < deadline, "the run of the aggregate tab never answered");
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.settle();
    }
    (handle, app, tab_id)
}

/// The body of the first stage of `AG_RICH`, as the Stages editor shows it.
fn rich_first_body() -> String {
    let mut draft = crate::aggregate::AggregateDraft::new();
    draft.apply_text(AG_RICH).expect("the pipeline applies");
    draft.stages[0].body.clone()
}

fn run_aggregate_case(case: AgCase, report: &gpui::BenchReport) -> Vec<Vec<AgStamp>> {
    let log: AgLog = Rc::new(RefCell::new(Vec::new()));
    let mut criterion = criterion::Criterion::default()
        .with_measurement(gpui::BenchMeasurement::new(criterion::measurement::WallTime))
        .sample_size(10)
        .warm_up_time(Duration::from_millis(300))
        .measurement_time(Duration::from_secs(std::env::var("AGG_BENCH_SECONDS").ok().and_then(|seconds| seconds.parse().ok()).unwrap_or(2)))
        .without_plots();
    let name: &'static str = case.label;
    criterion.bench_function(name, |bencher| {
        let mut cx = gpui::BenchAppContext::new_with_platform_and_report(
            gpui::bench_platform(
                Some(Box::new(gpui_platform::current_headless_renderer)),
                MAIN_THREAD_TEXT_SYSTEM.get().expect("text system is created by the load-time constructor").clone(),
            ),
            Some(name),
            bencher,
            report.clone(),
        );
        let mut window: Option<(gpui::AnyWindowHandle, gpui::Entity<AppRoot>, u64)> = None;
        let log = log.clone();
        cx.bench_renderer_session(
            Duration::from_secs(120),
            |cx| {
                let (handle, app, tab_id) = window.get_or_insert_with(|| open_aggregate_window(cx, case)).clone();
                let stopped = Arc::new(AtomicBool::new(false));
                (
                    AgSession { app, tab_id, case, stopped: stopped.clone(), stamps: Vec::with_capacity(AG_FRAMES as usize + 1), log: log.clone() },
                    handle,
                    stopped,
                )
            },
            |session, frame, window, cx| {
                session.stamps.push(ag_stamp());
                let done = match session.case.action {
                    AgAction::Typing => frame > AG_TYPED.len() as u64,
                    AgAction::Settle => session.stamps[0].at.elapsed() >= Duration::from_millis(700),
                    AgAction::AddStage => frame >= 12,
                    _ => frame >= AG_FRAMES,
                };
                if done {
                    session.stopped.store(true, Ordering::Release);
                    return;
                }
                let app = session.app.clone();
                let tab_id = session.tab_id;
                match session.case.action {
                    AgAction::Idle => app.update(cx, |_, cx| cx.notify()),
                    AgAction::AddStage => {
                        if frame == 0 {
                            app.update(cx, |this, cx| {
                                let draft = this.aggregate_draft(tab_id).expect("draft");
                                if draft.stages.len() > session.case.stages {
                                    let last = draft.stages[draft.stages.len() - 1].id;
                                    this.aggregate_delete_stage(tab_id, last, window, cx);
                                }
                                this.aggregate_add_stage(tab_id, None, window, cx);
                            });
                        } else {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    AgAction::Settle => {
                        if frame == 0 {
                            // A different body each session, so the preview request is not the same.
                            let body = if AG_SETTLES.fetch_add(1, Ordering::Relaxed) % 2 == 1 { "{ active: false }" } else { "{ active: true }" };
                            app.update(cx, |this, cx| {
                                let first = this.aggregate_draft(tab_id).expect("draft").stages[0].id;
                                this.aggregate_draft_mut(tab_id).expect("draft").set_stage_body(first, body);
                                this.aggregate_edited(tab_id, cx);
                            });
                        } else {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    AgAction::Typing => {
                        if frame == 0 {
                            // Focus the (emptied) editor; this frame is not counted.
                            let editor = app.read_with(cx, |this, _| {
                                let ui = this.aggregate_ui.tab(tab_id).expect("aggregate ui");
                                if session.case.text_mode {
                                    ui.text_editor.clone().expect("text editor")
                                } else {
                                    let first = this.aggregate_draft(tab_id).expect("draft").stages[0].id;
                                    ui.stages[&first].body.clone()
                                }
                            });
                            let start = match (session.case.rich, session.case.text_mode) { (false, _) => String::new(), (true, true) => format!("{AG_RICH}\n// "), (true, false) => format!("{}\n// ", rich_first_body()) };
                            editor.update(cx, |state, cx| state.set_value(start, window, cx));
                            let handle = editor.read(cx).focus_handle(cx);
                            window.focus(&handle, cx);
                        } else {
                            let ch = AG_TYPED.chars().nth(frame as usize - 1).unwrap().to_string();
                            let keystroke = gpui::Keystroke { modifiers: Default::default(), key: ch.clone(), key_char: Some(ch) };
                            window.dispatch_keystroke(keystroke, cx);
                        }
                    }
                    AgAction::Scroll => {
                        // Over the right padding of the list, so no card's editor takes the wheel.
                        let at = gpui::point(gpui::px(session.case.width - 5.0), gpui::px(250.0));
                        if frame == 0 {
                            window.simulate_mouse_move(at, cx);
                        }
                        // Down for 30 ticks, then up again.
                        let down = (frame / 30) % 2 == 0;
                        let dy = if down { -12.0 } else { 12.0 };
                        window.dispatch_event(
                            gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                                position: at,
                                delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(dy))),
                                modifiers: Default::default(),
                                touch_phase: gpui::TouchPhase::Moved,
                                source: Default::default(),
                            }),
                            cx,
                        );
                    }
                }
            },
        );
        cx.teardown();
    });
    let sessions = log.borrow().clone();
    sessions
}

struct AgSummary {
    frames: usize,
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
    allocs: f64,
    kib: f64,
    renders: f64,
    editors: f64,
    cards: f64,
    tree_rows: f64,
    derives: f64,
    /// Milliseconds per frame building the editor's elements, and in the edit tail.
    editor_ms: f64,
    edit_ms: f64,
    /// KiB per frame allocated while the editor's elements were built (the rest is layout, paint, other views).
    editor_kib: f64,
    /// Milliseconds per frame building the window root's and the pane views' elements.
    root_ms: f64,
    pane_ms: f64,
}

/// `AGG_BENCH_KEYS=1`: what each typed character cost (mean and worst of the warm sessions), to see which keys are slow.
fn ag_print_keys(label: &str, sessions: &[Vec<AgStamp>]) {
    let warm = if sessions.len() > 1 { &sessions[1..] } else { sessions };
    eprintln!("per key, {label}: char mean-ms worst-ms");
    for (at, ch) in AG_TYPED.chars().enumerate() {
        // Frame `at + 1` types the character; its cost is up to the next stamp.
        let times: Vec<f64> = warm
            .iter()
            .filter_map(|stamps| Some(stamps.get(at + 2)?.at.duration_since(stamps.get(at + 1)?.at).as_secs_f64() * 1000.0))
            .collect();
        if times.is_empty() {
            continue;
        }
        let mean = times.iter().sum::<f64>() / times.len() as f64;
        let worst = times.iter().copied().fold(0.0, f64::max);
        eprintln!("  {:>3} {ch:?} {mean:>7.3} {worst:>7.3}", at + 1);
    }
}

/// Warm sessions (every one after the first); the first frame of a typing session (focus) is left out.
fn ag_summarise(sessions: &[Vec<AgStamp>], skip: usize) -> AgSummary {
    let warm = if sessions.len() > 1 { &sessions[1..] } else { sessions };
    let (mut times, mut allocs) = (Vec::new(), Vec::new());
    let (mut bytes, mut renders, mut editors, mut cards, mut rows, mut derives) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut editor_ns, mut edit_ns, mut editor_bytes) = (0u64, 0u64, 0u64);
    let (mut root_ns, mut pane_ns) = (0u64, 0u64);
    for stamps in warm {
        for pair in stamps.windows(2).skip(skip) {
            times.push(pair[1].at.duration_since(pair[0].at).as_secs_f64() * 1000.0);
            allocs.push(pair[1].allocations - pair[0].allocations);
            bytes += pair[1].bytes - pair[0].bytes;
            renders += pair[1].renders - pair[0].renders;
            editors += pair[1].editors - pair[0].editors;
            cards += pair[1].cards - pair[0].cards;
            rows += pair[1].tree_rows - pair[0].tree_rows;
            derives += pair[1].derives - pair[0].derives;
            editor_ns += pair[1].editor_ns - pair[0].editor_ns;
            edit_ns += pair[1].edit_ns - pair[0].edit_ns;
            editor_bytes += pair[1].editor_bytes - pair[0].editor_bytes;
            root_ns += pair[1].root_ns - pair[0].root_ns;
            pane_ns += pair[1].pane_ns - pair[0].pane_ns;
        }
    }
    assert!(!times.is_empty(), "the benchmark recorded no frames");
    times.sort_by(f64::total_cmp);
    let n = times.len() as f64;
    AgSummary {
        frames: times.len(),
        p50_ms: percentile(&times, 0.50),
        p95_ms: percentile(&times, 0.95),
        max_ms: *times.last().unwrap(),
        allocs: allocs.iter().sum::<u64>() as f64 / n,
        kib: bytes as f64 / n / 1024.0,
        renders: renders as f64 / n,
        editors: editors as f64 / n,
        cards: cards as f64 / n,
        tree_rows: rows as f64 / n,
        derives: derives as f64 / n,
        editor_ms: editor_ns as f64 / n / 1e6,
        edit_ms: edit_ns as f64 / n / 1e6,
        editor_kib: editor_bytes as f64 / n / 1024.0,
        root_ms: root_ns as f64 / n / 1e6,
        pane_ms: pane_ns as f64 / n / 1e6,
    }
}

#[test]
#[ignore = "on-demand render benchmark; run with --features bench --release --ignored --nocapture"]
fn aggregate_bench_context() {
    let case = |label, stages, text_mode, width, action| AgCase { label, stages, text_mode, rich: false, no_completion: false, ran: false, table: false, width, action };
    let quiet = |case: AgCase| AgCase { label: Box::leak(format!("{}-nocompl", case.label).into_boxed_str()), no_completion: true, ..case };
    let rich = |case: AgCase| AgCase { label: Box::leak(format!("{}-rich", case.label).into_boxed_str()), rich: true, ..case };
    let table = |case: AgCase| AgCase { label: Box::leak(format!("{}-table", case.label).into_boxed_str()), table: true, ..case };
    let ran = |case: AgCase| AgCase { label: Box::leak(format!("{}-ran", case.label).into_boxed_str()), ran: true, ..case };
    let cases = [
        case("typing-stages-3-wide", 3, false, 1400.0, AgAction::Typing),
        case("typing-stages-5-wide", 5, false, 1400.0, AgAction::Typing),
        case("typing-stages-3-narrow", 3, false, 1000.0, AgAction::Typing),
        case("typing-text-3-wide", 3, true, 1400.0, AgAction::Typing),
        case("scroll-stages-3-wide", 3, false, 1400.0, AgAction::Scroll),
        case("scroll-stages-5-wide", 5, false, 1400.0, AgAction::Scroll),
        case("scroll-stages-3-narrow", 3, false, 1000.0, AgAction::Scroll),
        case("idle-stages-3-wide", 3, false, 1400.0, AgAction::Idle),
        case("idle-text-3-wide", 3, true, 1400.0, AgAction::Idle),
        ran(case("typing-stages-3-wide", 3, false, 1400.0, AgAction::Typing)),
        ran(case("typing-text-3-wide", 3, true, 1400.0, AgAction::Typing)),
        ran(case("scroll-stages-3-wide", 3, false, 1400.0, AgAction::Scroll)),
        ran(case("idle-stages-3-wide", 3, false, 1400.0, AgAction::Idle)),
        rich(case("typing-stages-5-wide", 5, false, 1400.0, AgAction::Typing)),
        rich(case("scroll-stages-5-wide", 5, false, 1400.0, AgAction::Scroll)),
        rich(case("idle-stages-5-wide", 5, false, 1400.0, AgAction::Idle)),
        rich(case("typing-text-5-wide", 5, true, 1400.0, AgAction::Typing)),
        quiet(case("typing-stages-3-wide", 3, false, 1400.0, AgAction::Typing)),
        quiet(case("typing-text-3-wide", 3, true, 1400.0, AgAction::Typing)),
        table(case("typing-stages-3-wide", 3, false, 1400.0, AgAction::Typing)),
        table(case("scroll-stages-3-wide", 3, false, 1400.0, AgAction::Scroll)),
        table(case("idle-stages-3-wide", 3, false, 1400.0, AgAction::Idle)),
        case("typing-stages-3-xl", 3, false, 2400.0, AgAction::Typing),
        case("addstage-stages-3-wide", 3, false, 1400.0, AgAction::AddStage),
        case("settle-stages-3-wide", 3, false, 1400.0, AgAction::Settle),
        rich(case("settle-stages-5-wide", 5, false, 1400.0, AgAction::Settle)),
        ran(case("settle-stages-3-wide", 3, false, 1400.0, AgAction::Settle)),
    ];
    let only = std::env::var("AGG_BENCH_ONLY").ok();
    let show_report = std::env::var("AGG_BENCH_REPORT").is_ok();
    let mut rows = Vec::new();
    for case in cases {
        if only.as_deref().is_some_and(|only| !only.split(',').any(|part| case.label.contains(part))) {
            continue;
        }
        let report = gpui::BenchReport::with_frame_budget_nanos(16_600_000);
        let sessions = run_aggregate_case(case, &report);
        if show_report {
            report.print(case.label);
        }
        let skip = usize::from(case.action == AgAction::Typing);
        if case.action == AgAction::Typing && std::env::var("AGG_BENCH_KEYS").is_ok() {
            ag_print_keys(case.label, &sessions);
        }
        rows.push((case.label, ag_summarise(&sessions, skip), sessions.len()));
    }
    eprintln!("aggregate builder frame times, warm sessions only ({AG_FRAMES} frames per scroll/idle session)");
    eprintln!(
        "{:>28} {:>6} {:>7} {:>7} {:>7} {:>9} {:>8} {:>7} {:>7} {:>7} {:>9} {:>9} {:>9} {:>8} {:>9} {:>8} {:>8}",
        "case", "frames", "p50 ms", "p95 ms", "max ms", "allocs/fr", "KiB/fr", "root/fr", "edit/fr", "card/fr", "treerow", "derive/fr", "build ms", "tail ms", "build KiB", "root ms", "pane ms"
    );
    for (label, s, sessions) in &rows {
        eprintln!(
            "{:>28} {:>6} {:>7.3} {:>7.3} {:>7.3} {:>9.0} {:>8.1} {:>7.2} {:>7.2} {:>7.2} {:>9.1} {:>9.2} {:>9.3} {:>8.3} {:>9.1} {:>8.3} {:>8.3}   ({sessions} sessions)",
            label, s.frames, s.p50_ms, s.p95_ms, s.max_ms, s.allocs, s.kib, s.renders, s.editors, s.cards, s.tree_rows, s.derives, s.editor_ms, s.edit_ms, s.editor_kib, s.root_ms, s.pane_ms,
        );
    }
}
