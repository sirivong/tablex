// ```chart blocks of an answer, drawn in the real panel under the production theme
// (included by `assistant_panel.rs`, whose rig it uses).

fn chart_block(kind: &str, title: &str, x: serde_json::Value, series: serde_json::Value) -> String {
    let data = serde_json::json!({"kind": kind, "title": title, "x": x, "series": series});
    format!("```chart\n{data}\n```")
}

fn months_block(kind: &str) -> String {
    chart_block(
        kind,
        "Revenue by month",
        serde_json::json!(["Jan", "Feb", "Mar"]),
        serde_json::json!([{"name": "revenue", "values": [1200, 980, 1430]}]),
    )
}

/// Sends a message from the composer and waits for the answer to be drawn.
fn ask_for_answer(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    text: &str,
) {
    let panel = panel_of(app, visual);
    visual.update(|window, cx| panel.update(cx, |panel, cx| panel.focus_composer(window, cx)));
    visual.simulate_input(text);
    visual.simulate_keystrokes("enter");
    wait_chat(visual, "the answer", |visual| !is_running(app, visual));
    settle(visual);
    settle(visual);
}

/// The app with the dock open and a provider that answers `answers` in turn.
fn chart_app<'a>(
    cx: &'a mut TestAppContext,
    answers: &[String],
) -> (gpui::Entity<AppRoot>, &'a mut gpui::VisualTestContext, Armed) {
    cx.dispatcher.allow_parking();
    let (app, visual) = assistant_app(cx);
    let steps = answers.iter().map(|answer| say(answer)).collect();
    let armed = arm(&app, visual, steps, Some("read"), true);
    open_dock(&app, visual);
    (app, visual, armed)
}

/// An empty chat about the same connection, so the next answer is the only one on screen.
fn fresh_chat(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    app.update(visual, |this, cx| {
        let chat = this.assistant_chat(cx);
        let scope = engine_ai::Scope {
            connection_id: WAREHOUSE.into(),
            database: Some("warehouse".into()),
            schema: Some("public".into()),
        };
        chat.update(cx, |chat, cx| chat.new_chat(Some(scope), "warehouse", cx));
        this.assistant_sync(cx);
    });
    settle(visual);
}

fn bounds_of(
    visual: &mut gpui::VisualTestContext,
    selector: &str,
) -> gpui::Bounds<gpui::Pixels> {
    visual
        .debug_bounds(leak(selector.to_owned()))
        .unwrap_or_else(|| panic!("{selector} is drawn"))
}

/// The card is whole: its fixed height, a plot with room in it and its buttons inside.
fn assert_card(visual: &mut gpui::VisualTestContext, kind: &str) {
    let card = bounds_of(visual, &format!("assistant-chart-{kind}"));
    assert_eq!(f32::from(card.size.height), 300.0, "{kind}");
    let plot = bounds_of(visual, "assistant-chart-plot");
    assert!(
        f32::from(plot.size.height) >= 130.0,
        "{kind}: plot {plot:?}"
    );
    assert!(f32::from(plot.size.width) >= 180.0, "{kind}: plot {plot:?}");
    for button in ["assistant-chart-copy", "assistant-chart-png", "assistant-chart-svg"] {
        let button = bounds_of(visual, button);
        assert!(
            button.left() >= card.left() && button.right() <= card.right(),
            "{kind}: {button:?} in {card:?}"
        );
        assert!(button.bottom() <= card.bottom(), "{kind}");
    }
    let dock = bounds_of(visual, "assistant-panel");
    assert!(
        card.left() >= dock.left() && card.right() <= dock.right(),
        "{kind}: {card:?} in {dock:?}"
    );
}

#[gpui::test]
fn every_kind_of_chart_block_is_drawn_in_the_answer(cx: &mut TestAppContext) {
    let kinds = ["bar", "line", "area", "scatter", "pie"];
    let answers: Vec<String> = kinds
        .iter()
        .map(|kind| {
            let block = if *kind == "scatter" {
                chart_block(
                    kind,
                    "Size and price",
                    serde_json::json!([1, 2, 3]),
                    serde_json::json!([{"name": "price", "values": [10, 14, 22]}]),
                )
            } else {
                months_block(kind)
            };
            format!("Here it is.\n\n{block}\n")
        })
        .collect();
    let (app, visual, _armed) = chart_app(cx, &answers);
    for kind in kinds {
        ask_for_answer(&app, visual, kind);
        assert_card(visual, kind);
        assert!(!shown(visual, "assistant-chart-invalid"), "{kind}");
        assert!(!shown(visual, "assistant-chart-placeholder"), "{kind}");
        // Legend: a pie names its slices, one series needs none.
        assert_eq!(shown(visual, "chart-legend"), kind == "pie", "{kind}");
    }
}

#[gpui::test]
fn several_series_and_bar_groups_have_a_legend(cx: &mut TestAppContext) {
    let series = serde_json::json!([
        {"name": "new", "values": [1, 2]},
        {"name": "returning", "values": [3, null]}
    ]);
    let answer = chart_block("bar", "Customers", serde_json::json!(["a", "b"]), series);
    let (app, visual, _armed) = chart_app(cx, &[answer]);
    ask_for_answer(&app, visual, "draw");
    assert_card(visual, "bar");
    assert!(shown(visual, "chart-legend"));
}

/// A pie with the longest legend it can have, in a dock `width` wide.
fn a_chart_fits_at(cx: &mut TestAppContext, width: f32) {
    let names: Vec<String> = (0..20)
        .map(|n| format!("customer number {n} of a long list"))
        .collect();
    let pie = chart_block(
        "pie",
        &"A very long title of a chart ".repeat(10),
        serde_json::json!(names),
        serde_json::json!([{"name": "revenue", "values": (1..=20).collect::<Vec<_>>()}]),
    );
    cx.dispatcher.allow_parking();
    let (app, visual) = assistant_app(cx);
    let _armed = arm(&app, visual, vec![say(&pie)], Some("read"), true);
    // The dock takes its width when it opens.
    app.update(visual, |this, _| this.assistant.dock.width = width);
    open_dock(&app, visual);
    ask_for_answer(&app, visual, "draw");
    let dock = bounds_of(visual, "assistant-panel");
    assert!(
        (f32::from(dock.size.width) - width).abs() < 2.0,
        "the dock is {width} wide: {dock:?}"
    );
    assert_card(visual, "pie");
    let card = bounds_of(visual, "assistant-chart-pie");
    assert!(
        f32::from(card.size.width) > width - 80.0,
        "the card takes the panel's width: {card:?} at {width}"
    );
}

#[gpui::test]
fn the_chart_fits_the_narrowest_dock(cx: &mut TestAppContext) {
    a_chart_fits_at(cx, crate::sidebar_preferences::ASSISTANT_WIDTH_MIN);
}

#[gpui::test]
fn the_chart_fits_the_widest_dock(cx: &mut TestAppContext) {
    a_chart_fits_at(cx, crate::sidebar_preferences::ASSISTANT_WIDTH_MAX);
}

/// Where the card drawn as `selector` is in its transcript row: (its offset from the row's top,
/// its height).
fn place_in_row(visual: &mut gpui::VisualTestContext, selector: &str) -> Option<(f32, f32)> {
    let card = visual.debug_bounds(leak(selector.to_owned()))?;
    (0..12).find_map(|ix| {
        let row = visual.debug_bounds(leak(format!("assistant-item-{ix}")))?;
        row.contains(&card.center()).then(|| {
            (
                f32::from(card.top() - row.top()),
                f32::from(card.size.height),
            )
        })
    })
}

#[gpui::test]
fn a_streamed_block_waits_in_a_placeholder_as_tall_as_the_chart(cx: &mut TestAppContext) {
    let document = format!(
        "Revenue dipped in February.\n\n{}\n\nThat is the whole picture.\n",
        months_block("bar")
    );
    let deltas: Vec<String> = document
        .as_bytes()
        .chunks(5)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect();
    let middle = deltas.len() / 2;
    cx.dispatcher.allow_parking();
    let (app, visual) = assistant_app(cx);
    let armed = arm(
        &app,
        visual,
        vec![Step::Say {
            reasoning: vec![],
            text: deltas,
            tools: vec![],
        }],
        Some("read"),
        true,
    );
    *armed.provider.pace.lock().unwrap() = Duration::from_millis(8);
    // The stream stops in the middle of the block until a frame has shown it, however slow the machine draws.
    let (seen, gate) = std::sync::mpsc::channel();
    *armed.provider.hold.lock().unwrap() = Some((middle, gate));
    open_dock(&app, visual);
    visual.simulate_input("draw it");
    visual.simulate_keystrokes("enter");
    // What each frame showed where the chart goes: (the chart itself, its place in its row).
    let mut frames: Vec<(bool, (f32, f32))> = Vec::new();
    wait_chat(visual, "the stream", |visual| {
        assert!(
            !shown(visual, "assistant-chart-invalid"),
            "an unfinished block is never called invalid"
        );
        if let Some(place) = place_in_row(visual, "assistant-chart-placeholder") {
            frames.push((false, place));
            let _ = seen.send(());
        }
        if let Some(place) = place_in_row(visual, "assistant-chart-bar") {
            frames.push((true, place));
        }
        !is_running(&app, visual)
    });
    settle(visual);
    settle(visual);
    assert_card(visual, "bar");
    assert!(!shown(visual, "assistant-chart-placeholder"));
    frames.push((
        true,
        place_in_row(visual, "assistant-chart-bar").expect("the chart's row"),
    ));
    assert!(
        frames.iter().any(|(chart, _)| !chart),
        "the placeholder was seen: {frames:?}"
    );
    let (top, height) = frames[0].1;
    assert_eq!(height, 300.0);
    assert!(
        frames
            .iter()
            .all(|(_, place)| (place.0 - top).abs() < 0.5 && place.1 == height),
        "the chart takes the placeholder's room: {frames:?}"
    );
    // Once written, the chart's row holds the chart and its spacing, nothing that came and went.
    assert!(
        !shown(visual, "assistant-chart-invalid"),
        "one chart and no leftover"
    );
}

#[gpui::test]
fn stopping_inside_a_block_leaves_its_source_and_says_it_is_unfinished(cx: &mut TestAppContext) {
    let (release, gate) = std::sync::mpsc::channel::<()>();
    cx.dispatcher.allow_parking();
    let (app, visual) = assistant_app(cx);
    let _armed = arm(
        &app,
        visual,
        vec![Step::Wait {
            text: "```chart\n{\"kind\":\"bar\",\"x\":[\"a\"".into(),
            gate,
        }],
        Some("read"),
        true,
    );
    open_dock(&app, visual);
    visual.simulate_input("draw");
    visual.simulate_keystrokes("enter");
    wait_chat(visual, "the placeholder", |visual| {
        shown(visual, "assistant-chart-placeholder")
    });
    assert_eq!(
        f32::from(bounds_of(visual, "assistant-chart-placeholder").size.height),
        300.0
    );
    click(visual, "assistant-stop".into());
    wait_chat(visual, "the stop", |visual| {
        !is_running(&app, visual) && shown(visual, "assistant-chart-invalid")
    });
    assert!(!shown(visual, "assistant-chart-placeholder"));
    assert!(shown(visual, "assistant-chart-why"));
    drop(release);
}

#[gpui::test]
fn a_block_that_cannot_be_drawn_shows_its_source_and_why(cx: &mut TestAppContext) {
    let deep = "[".repeat(5_000);
    let huge = format!(
        "{{\"kind\":\"bar\",\"x\":[\"a\"],\"series\":[{{\"name\":\"n\",\"values\":[1]}}],\"pad\":\"{}\"}}",
        "p".repeat(70 * 1024)
    );
    let blocks = [
        "not json".to_owned(),
        deep,
        huge,
        r#"{"kind":"bar","x":["a"],"series":[{"name":"n","values":[NaN]}]}"#.to_owned(),
        r#"{"kind":"bar","x":["a"],"series":[{"name":"n","values":[1e999]}]}"#.to_owned(),
        r#"{"kind":"line","x":["a","b"],"series":[{"name":"n","values":[1e308,-1e308]}]}"#.to_owned(),
        r#"{"kind":"pie","x":["a","b"],"series":[{"name":"n","values":[1,-1]}]}"#.to_owned(),
        r#"{"kind":"bar","x":["a","b"],"series":[{"name":"n","values":[1]}]}"#.to_owned(),
        String::new(),
    ];
    let answers: Vec<String> = blocks
        .iter()
        .map(|block| format!("```chart\n{block}\n```"))
        .collect();
    let (app, visual, _armed) = chart_app(cx, &answers);
    for (n, block) in blocks.iter().enumerate() {
        ask_for_answer(&app, visual, &format!("draw {n}"));
        assert!(shown(visual, "assistant-chart-invalid"), "block {n}");
        assert!(shown(visual, "assistant-chart-why"), "block {n}");
        for kind in ["bar", "line", "pie"] {
            assert!(!shown(visual, &format!("assistant-chart-{kind}")), "block {n}");
        }
        click(visual, "assistant-chart-source-copy".into());
        let copied = visual
            .cx
            .read_from_clipboard()
            .and_then(|item| item.text());
        // (The clipboard holds nothing for an empty block.)
        assert_eq!(copied.unwrap_or_default(), *block, "block {n}");
        fresh_chat(&app, visual);
    }
}

/// Data a model could write that is valid JSON and odd: every one is drawn or refused, and none
/// brings the app down.
#[gpui::test]
fn odd_but_valid_data_is_drawn_without_a_panic(cx: &mut TestAppContext) {
    let one = |values: serde_json::Value| serde_json::json!([{"name": "n", "values": values}]);
    let long = "\u{1F600}line\nbreak\r\u{2028}\u{202E}".repeat(200);
    let blocks = [
        chart_block("bar", &long, serde_json::json!([long, long]), one(serde_json::json!([0, 0]))),
        chart_block("bar", "negative", serde_json::json!(["a", "b"]), one(serde_json::json!([-5, -1e21]))),
        chart_block("line", "one point", serde_json::json!(["a"]), one(serde_json::json!([1e21]))),
        chart_block("area", "gaps", serde_json::json!([1, 2, 3]), one(serde_json::json!([null, 1e-12, null]))),
        chart_block("scatter", "one", serde_json::json!([1e15]), one(serde_json::json!([1e15]))),
        chart_block("scatter", "same", serde_json::json!([1, 1.0000000000000002]), one(serde_json::json!([1, 1]))),
        chart_block("scatter", "far", serde_json::json!(["9999-12-31"]), one(serde_json::json!([1]))),
        chart_block("pie", "one slice", serde_json::json!([""]), one(serde_json::json!([1e-12]))),
        chart_block(
            "bar",
            "two hundred",
            serde_json::json!((0..200).collect::<Vec<_>>()),
            serde_json::Value::Array(
                (0..8)
                    .map(|n| serde_json::json!({"name": format!("s{n}"), "values": vec![n; 200]}))
                    .collect(),
            ),
        ),
    ];
    let answers: Vec<String> = blocks.to_vec();
    let (app, visual, _armed) = chart_app(cx, &answers);
    for n in 0..blocks.len() {
        ask_for_answer(&app, visual, &format!("draw {n}"));
        assert!(shown(visual, "assistant-chart-plot"), "block {n}");
        assert!(!shown(visual, "assistant-chart-invalid"), "block {n}");
        // Hovering walks the tooltip's arithmetic over the same numbers.
        let plot = bounds_of(visual, "assistant-chart-plot");
        for at in [0.0f32, 0.5, 0.99] {
            let point = gpui::point(
                plot.left() + plot.size.width * at,
                plot.top() + plot.size.height * 0.5,
            );
            visual.simulate_mouse_move(point, None, Default::default());
            settle(visual);
        }
        fresh_chat(&app, visual);
    }
}

#[gpui::test]
fn a_chart_block_in_the_users_own_message_is_not_drawn(cx: &mut TestAppContext) {
    let (app, visual, armed) = chart_app(cx, &["No chart here.".to_owned()]);
    let panel = panel_of(&app, visual);
    let message = months_block("bar");
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel
                .composer()
                .update(cx, |composer, cx| composer.set_value(message.clone(), window, cx));
            panel.focus_composer(window, cx);
        })
    });
    visual.simulate_keystrokes("enter");
    wait_chat(visual, "the answer", |visual| !is_running(&app, visual));
    settle(visual);
    assert_eq!(armed.provider.calls(), 1);
    assert!(items_of(&app, visual)
        .iter()
        .any(|item| matches!(item, ChatItem::User(text) if text.contains("```chart"))));
    for selector in ["assistant-chart-bar", "assistant-chart-invalid", "assistant-chart-placeholder"] {
        assert!(!shown(visual, selector), "{selector}");
    }
}

#[gpui::test]
fn the_data_and_the_picture_are_handed_out(cx: &mut TestAppContext) {
    let block = chart_block(
        "bar",
        "Revenue by month",
        serde_json::json!(["Jan, early", "Feb"]),
        serde_json::json!([{"name": "revenue \"net\"", "values": [1200.5, null]}]),
    );
    let answer = format!("It fell.\n\n{block}\n");
    let (app, visual, _armed) = chart_app(cx, std::slice::from_ref(&answer));
    ask_for_answer(&app, visual, "draw");
    let clipboard = |visual: &mut gpui::VisualTestContext| {
        visual
            .cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default()
    };

    click(visual, "assistant-chart-copy".into());
    assert_eq!(
        clipboard(visual),
        "x,\"revenue \"\"net\"\"\"\n\"Jan, early\",1200.5\nFeb,\n"
    );

    // "Copy answer" keeps the block as the text it was.
    let ix = items_of(&app, visual)
        .iter()
        .position(|item| matches!(item, ChatItem::Assistant(_)))
        .unwrap();
    click_debug_button(visual, leak(format!("assistant-copy-answer-{ix}")));
    assert_eq!(clipboard(visual), answer);

    let dir = tempfile::tempdir().unwrap();
    // A dialog that is closed writes nothing.
    click_debug_button(visual, "assistant-chart-svg");
    visual.simulate_new_path_selection(|_| None);
    settle(visual);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

    for (button, name) in [("assistant-chart-svg", "out.svg"), ("assistant-chart-png", "out.png")] {
        let path = dir.path().join(name);
        click_debug_button(visual, button);
        let chosen = path.clone();
        visual.simulate_new_path_selection(move |_| Some(chosen.clone()));
        wait_chat(visual, name, |_| path.exists());
        settle(visual);
        let bytes = std::fs::read(&path).unwrap();
        if name.ends_with("svg") {
            let svg = String::from_utf8(bytes).unwrap();
            assert!(svg.starts_with("<svg") && svg.contains("Revenue by month"), "{svg:.200}");
        } else {
            assert!(bytes.starts_with(b"\x89PNG"), "a PNG");
        }
    }
}

#[gpui::test]
fn the_chart_has_a_label_with_its_kind_and_title(cx: &mut TestAppContext) {
    let (app, visual, _armed) = chart_app(cx, &[months_block("line")]);
    visual.simulate_accessibility_activation();
    ask_for_answer(&app, visual, "draw");
    visual.update(|window, cx| window.draw(cx).clear(cx));
    let tree = visual
        .update(|window, _| window.debug_a11y_tree_json())
        .expect("an accessibility tree");
    assert!(tree.contains("Line chart: Revenue by month"), "{tree:.2000}");
}

#[gpui::test]
fn a_reopened_conversation_draws_its_chart_again(cx: &mut TestAppContext) {
    let (app, visual, _armed, _dir, store) = kept_app(cx, vec![], "read", 0);
    let header = store::Header::start(
        "charted".into(),
        "revenue".into(),
        "anthropic",
        "claude-test",
        AgentAccess::Read,
    );
    let answer = format!("Here.\n\n{}\n", months_block("area"));
    let conversation = stored_conversation("draw revenue", &answer);
    store
        .write(WAREHOUSE, &store::encode(&header, &conversation).unwrap())
        .unwrap();
    app.update(visual, |this, cx| this.assistant_refresh_history(true, cx));
    wait_history(&app, visual, 1);
    open_history_menu(visual);
    click(visual, "assistant-history-row-0".into());
    wait_chat(visual, "the conversation", |visual| {
        shown(visual, "assistant-chart-area")
    });
    settle(visual);
    assert_card(visual, "area");
    // The stored text is the model's, unchanged: an older app shows it as code.
    assert!(items_of(&app, visual)
        .iter()
        .any(|item| matches!(item, ChatItem::Assistant(text) if *text == answer)));
}

#[gpui::test]
fn the_chart_scenarios_draw_their_charts(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = scenario_app(cx, "assistant-chart");
    wait_chat(visual, "the answer", |visual| !is_running(&app, visual));
    settle(visual);
    settle(visual);
    assert!(shown(visual, "assistant-chart-line"), "the last one is in view");
    let answer = items_of(&app, visual)
        .into_iter()
        .find_map(|item| match item {
            ChatItem::Assistant(text) => Some(text),
            _ => None,
        })
        .expect("an answer");
    assert_eq!(answer.matches("```chart").count(), 2);
}

#[gpui::test]
fn the_pie_scenario_draws_its_pie(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = scenario_app(cx, "assistant-chart-pie");
    wait_chat(visual, "the answer", |visual| !is_running(&app, visual));
    settle(visual);
    settle(visual);
    assert!(shown(visual, "assistant-chart-pie"));
    assert!(!shown(visual, "assistant-chart-invalid"));
}

/// Scrolls a chat of twenty answers from its end to its start and back, and times each frame.
/// `answer` makes the text of answer `n`. Returns (frames drawn, mean, 95th percentile, worst,
/// chart blocks parsed while scrolling).
///
/// Nothing here reads an element's bounds: a release build records none, and release is what the
/// figures are of.
fn scroll_twenty(
    cx: &mut TestAppContext,
    answer: impl Fn(usize) -> String,
) -> (usize, Duration, Duration, Duration, usize) {
    cx.dispatcher.allow_parking();
    let (app, visual) = assistant_app(cx);
    let steps = (0..20).map(|n| say(&answer(n))).collect();
    let _armed = arm(&app, visual, steps, Some("read"), true);
    visual.dispatch_action(actions::ToggleAssistant);
    settle(visual);
    for n in 0..20 {
        ask_for_answer(&app, visual, &format!("question {n}"));
    }
    assert_eq!(
        items_of(&app, visual)
            .iter()
            .filter(|item| matches!(item, ChatItem::Assistant(_)))
            .count(),
        20
    );
    // In the transcript of the 1300 x 900 window: the dock is at its right.
    let over = gpui::point(gpui::px(1100.0), gpui::px(450.0));
    let parsed = || super::assistant::chart::PARSES.with(std::cell::Cell::get);
    let before = parsed();
    // Frames with nothing new in view parse nothing.
    for _ in 0..30 {
        visual.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
    }
    assert_eq!(parsed(), before, "a redraw parses nothing");
    let mut frames = Vec::new();
    // Up past the first message, then down to the end again (20 charts are about 7 000 px).
    for step in [90.0f32, -90.0] {
        for _ in 0..100 {
            visual.simulate_event(gpui::ScrollEvent {
                position: over,
                delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(step))),
                ..Default::default()
            });
            let started = std::time::Instant::now();
            visual.run_until_parked();
            visual.update(|window, cx| window.draw(cx).clear(cx));
            frames.push(started.elapsed());
        }
    }
    let total: Duration = frames.iter().sum();
    frames.sort();
    let count = frames.len();
    (
        count,
        total / count as u32,
        frames[count * 95 / 100],
        frames[count - 1],
        parsed() - before,
    )
}

/// The figures go to stderr (`--release --no-capture`); the bound only guards against a hang or a
/// cost that grows with the length of the chat.
#[gpui::test]
fn scrolling_a_chat_with_twenty_charts(cx: &mut TestAppContext) {
    let kinds = ["bar", "line", "pie", "scatter", "area"];
    let (frames, mean, p95, worst, parsed) = scroll_twenty(cx, |n| {
        let kind = kinds[n % kinds.len()];
        let count = if n % 2 == 0 { 12 } else { 200 };
        let x: Vec<usize> = (0..count).collect();
        let series: Vec<serde_json::Value> = (0..3)
            .map(|s| {
                serde_json::json!({"name": format!("series {s}"),
                    "values": (0..count).map(|i| (i * 7 + s * 13) % 101 + 1).collect::<Vec<_>>()})
            })
            .collect();
        format!(
            "Chart {n}.\n\n{}\n",
            chart_block(kind, "Twenty", serde_json::json!(x), serde_json::Value::Array(series))
        )
    });
    eprintln!("CHART-SCROLL 20 charts: frames={frames} mean={mean:?} p95={p95:?} worst={worst:?} blocks parsed again={parsed}");
    assert!(parsed >= 20, "the scroll went past the charts: {parsed}");
    assert!(mean < Duration::from_millis(500), "{mean:?}");
}

#[gpui::test]
fn scrolling_a_chat_with_twenty_plain_answers(cx: &mut TestAppContext) {
    let (frames, mean, p95, worst, parsed) = scroll_twenty(cx, |n| {
        format!(
            "Answer {n}.\n\n```sql\nSELECT customer_id, SUM(total)\nFROM orders\nGROUP BY 1;\n```\n\n{}\n",
            "A line of explanation that wraps in the dock.\n\n".repeat(5)
        )
    });
    eprintln!("CHART-SCROLL 20 text answers (baseline): frames={frames} mean={mean:?} p95={p95:?} worst={worst:?}");
    assert_eq!(parsed, 0);
    assert!(mean < Duration::from_millis(500), "{mean:?}");
}

/// The height of each transcript row drawn in the last frame.
fn row_heights(visual: &mut gpui::VisualTestContext) -> Vec<(usize, f32)> {
    (0..40)
        .filter_map(|ix| {
            let row = visual.debug_bounds(leak(format!("assistant-item-{ix}")))?;
            Some((ix, f32::from(row.size.height)))
        })
        .collect()
}

/// A block of 8 series of 200 is longer than the text a view parses in the frame: its row, built
/// again after scrolling back to it, is as tall in its first frame as when the parse is done.
#[gpui::test]
fn a_big_chart_scrolled_back_to_keeps_its_rows_height(cx: &mut TestAppContext) {
    let series: Vec<serde_json::Value> = (0..8)
        .map(|s| serde_json::json!({"name": format!("series {s}"), "values": vec![100 + s; 200]}))
        .collect();
    let block = chart_block(
        "line",
        "Big",
        serde_json::json!((0..200).collect::<Vec<_>>()),
        serde_json::Value::Array(series),
    );
    assert!(block.len() > 4 * 1024, "{}", block.len());
    let answers = vec![format!("Here.\n\n{block}\n"); 4];
    let (app, visual, _armed) = chart_app(cx, &answers);
    for n in 0..4 {
        ask_for_answer(&app, visual, &format!("question {n}"));
    }
    let over = bounds_of(visual, "assistant-transcript-area").center();
    let mut known: std::collections::HashMap<usize, f32> = row_heights(visual).into_iter().collect();
    let mut seen_again = 0;
    for step in [150.0f32, -150.0] {
        for _ in 0..16 {
            // The frame of the scroll, before anything in the background has run.
            visual.update(|window, cx| {
                let event = gpui::ScrollEvent {
                    position: over,
                    delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(step))),
                    ..Default::default()
                };
                window.dispatch_event(gpui::PlatformInput::Scroll(event), cx);
                window.draw(cx).clear(cx);
            });
            for (ix, height) in row_heights(visual) {
                if let Some(before) = known.get(&ix) {
                    seen_again += 1;
                    assert!(
                        (before - height).abs() < 0.5,
                        "row {ix} was {before} px and is {height} px in the frame it comes back in"
                    );
                }
            }
            settle(visual);
            known.extend(row_heights(visual));
        }
    }
    assert!(seen_again > 20, "{seen_again}");
}

/// A long answer that finishes gets a view of its own, which parses in the background: the row
/// does not shrink while it does. Drawn after every task, so no such frame goes unseen.
#[gpui::test]
fn a_big_chart_keeps_its_rows_height_when_the_answer_finishes(cx: &mut TestAppContext) {
    let series: Vec<serde_json::Value> = (0..8)
        .map(|s| serde_json::json!({"name": format!("series {s}"), "values": vec![100 + s; 200]}))
        .collect();
    let block = chart_block(
        "line",
        "Big",
        serde_json::json!((0..200).collect::<Vec<_>>()),
        serde_json::Value::Array(series),
    );
    assert!(block.len() > 4 * 1024, "{}", block.len());
    let (release, gate) = std::sync::mpsc::channel::<()>();
    cx.dispatcher.allow_parking();
    let (app, visual) = assistant_app(cx);
    let _armed = arm(
        &app,
        visual,
        vec![Step::Wait { text: block, gate }],
        Some("read"),
        true,
    );
    open_dock(&app, visual);
    visual.simulate_input("draw");
    visual.simulate_keystrokes("enter");
    wait_chat(visual, "the chart", |visual| shown(visual, "assistant-chart-line"));
    settle(visual);
    let (row, height) = row_heights(visual)
        .into_iter()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .expect("rows");
    assert!(height >= 300.0, "{height}");

    release.send(()).unwrap();
    let started = std::time::Instant::now();
    let mut after = 0;
    let mut seen = Vec::new();
    // (A timer is always pending, the caret's: the end is counted in steps past the run's.)
    while after < 100 {
        assert!(started.elapsed() < Duration::from_secs(20), "the answer finishes");
        // One task, or a move of the clock that runs none: `advance_clock` would run them all.
        if !visual.cx.executor().tick() {
            visual.dispatcher.advance_clock_to_next_timer();
            std::thread::sleep(Duration::from_millis(1));
        }
        if !is_running(&app, visual) {
            after += 1;
        }
        visual.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        if let Some((_, now)) = row_heights(visual).into_iter().find(|(ix, _)| *ix == row) {
            seen.push(now);
        }
    }
    assert!(
        seen.iter().all(|now| *now > height - 0.5),
        "the row was {height} px and shrank: {seen:?}"
    );
}
