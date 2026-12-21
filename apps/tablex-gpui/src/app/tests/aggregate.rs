// Real-interaction proofs for the Aggregate tab. Everything runs through the
// production sidebar menu, editors, buttons, dialogs and the shared pipeline
// module against the scenario fixture, whose Mongo "driver" shapes requests
// with the same code as the real driver (preview `$limit`, write stripping,
// paging, write confirmation) and logs every request it serves.

fn agg_calls(
    app: &gpui::Entity<AppRoot>,
    visual: &gpui::VisualTestContext,
) -> Vec<crate::ui_fixture::FixtureAggregateCall> {
    app.read_with(visual, |this, _| {
        this.scenario_ui
            .service
            .as_ref()
            .unwrap()
            .fixture()
            .aggregate_calls()
            .to_vec()
    })
}

fn agg_writes(
    app: &gpui::Entity<AppRoot>,
    visual: &gpui::VisualTestContext,
) -> Vec<(String, String)> {
    app.read_with(visual, |this, _| {
        this.scenario_ui
            .service
            .as_ref()
            .unwrap()
            .fixture()
            .aggregate_writes()
            .to_vec()
    })
}

/// Lets the 400 ms preview debounce fire and the result render.
fn agg_flush(visual: &mut gpui::VisualTestContext) {
    visual
        .cx
        .executor()
        .advance_clock(Duration::from_millis(crate::aggregate::PREVIEW_DEBOUNCE_MS + 50));
    settle(visual);
}

fn agg_open_tab(
    cx: &mut TestAppContext,
) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual) = mongo_admin_app(cx);
    right_click_label(&app, visual, "fixture_collection_00");
    click_debug_button(visual, "mongo-menu-new-aggregation");
    settle(visual);
    (app, visual)
}

/// A window wide enough for the whole header (Create New, Export Data and Export Code as buttons); the
/// narrower tiers have their own test.
fn agg_wide(visual: &mut gpui::VisualTestContext) {
    visual.simulate_resize(gpui::size(gpui::px(1700.0), gpui::px(768.0)));
    settle(visual);
}

fn agg_draft(
    app: &gpui::Entity<AppRoot>,
    visual: &gpui::VisualTestContext,
) -> crate::aggregate::AggregateDraft {
    app.read_with(visual, |this, _| {
        this.workspace
            .active_tab()
            .and_then(|tab| tab.aggregate.clone())
            .expect("active tab is an aggregate tab")
    })
}

/// Replaces the whole text of the Text editor through real keystrokes.
fn agg_type_pipeline(visual: &mut gpui::VisualTestContext, text: &str) {
    let editor = visual.debug_bounds("agg-text-editor").expect("text editor");
    visual.simulate_click(editor.center(), Default::default());
    settle(visual);
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input(text);
    settle(visual);
}

#[gpui::test]
fn new_aggregation_menu_item_opens_aggregate_tabs_after_new_query(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    agg_wide(visual);
    right_click_label(&app, visual, "fixture_collection_00");
    let query = visual.debug_bounds("mongo-menu-new-query").unwrap().origin.y;
    let aggregation = visual
        .debug_bounds("mongo-menu-new-aggregation")
        .expect("New Aggregation entry")
        .origin
        .y;
    let indexes = visual.debug_bounds("mongo-menu-manage-indexes").unwrap().origin.y;
    assert!(query < aggregation && aggregation < indexes, "after New Query, before Manage Indexes");
    click_debug_button(visual, "mongo-menu-new-aggregation");
    settle(visual);
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        assert_eq!(tab.query_mode, Some(QueryMode::MongoAggregate));
        assert_eq!(tab.database, "fixture_db_0");
        assert_eq!(tab.collection, "fixture_collection_00");
        assert_eq!(tab.connection_id, crate::ui_fixture::MONGO_ID);
        assert_eq!(tab.title, "fixture_collection_00 · Untitled");
        assert!(tab.aggregate.is_some());
    });
    for selector in ["agg-tab", "agg-header", "agg-save", "agg-create-new", "agg-export-data", "agg-export-code", "agg-preview-toggle", "agg-mode", "agg-explain", "agg-options", "agg-run", "agg-text-editor", "agg-preview-pane"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector} renders");
    }
    // Several aggregate tabs per collection are allowed.
    right_click_label(&app, visual, "fixture_collection_00");
    click_debug_button(visual, "mongo-menu-new-aggregation");
    settle(visual);
    app.read_with(visual, |this, _| {
        let count = this
            .workspace
            .tabs()
            .iter()
            .filter(|tab| tab.query_mode.is_mongo_aggregate())
            .count();
        assert_eq!(count, 2);
    });
}

#[gpui::test]
fn menu_entry_is_disabled_when_the_driver_cannot_aggregate(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    app.update(visual, |this, _| {
        this.sessions.disconnect(crate::ui_fixture::MONGO_ID);
    });
    right_click_label(&app, visual, "fixture_collection_00");
    click_debug_button(visual, "mongo-menu-new-aggregation");
    settle(visual);
    app.read_with(visual, |this, _| {
        assert!(this
            .workspace
            .tabs()
            .iter()
            .all(|tab| !tab.query_mode.is_mongo_aggregate()));
    });
}

#[gpui::test]
fn first_preview_samples_the_collection_and_edits_are_debounced_into_one_request(
    cx: &mut TestAppContext,
) {
    let (app, visual) = agg_open_tab(cx);
    assert!(agg_calls(&app, visual).is_empty(), "nothing is sent before the debounce");
    agg_flush(visual);
    let calls = agg_calls(&app, visual);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].kind, "mongo_aggregate");
    assert_eq!(calls[0].payload["mode"], "preview");
    assert_eq!(
        calls[0].pipeline,
        vec![bson::doc! { "$limit": 20_i64 }],
        "an empty pipeline previews the first sample_size documents"
    );
    assert!(visual.debug_bounds("agg-preview-subtitle").is_some());
    let subtitle = app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        let ui = this.aggregate_ui.tab(tab).unwrap();
        (ui.slot(super::aggregate::SlotKey::Main).unwrap().docs.len(), ui.slot(super::aggregate::SlotKey::Main).unwrap().status.clone())
    });
    assert_eq!(subtitle.0, 20);
    assert_eq!(subtitle.1, super::aggregate::PreviewStatus::Ready);
    assert!(visual.debug_bounds("agg-tree-row").is_some(), "tree rows render");
    let (tree, row) = (visual.debug_bounds("agg-preview-tree"), visual.debug_bounds("agg-tree-row"));
    if let (Some(tree), Some(row)) = (tree, row) {
        assert!(row.right() <= tree.right() + gpui::px(0.5), "a tree row ends at the pane's edge, its long value in an ellipsis: {row:?} {tree:?}");
    }

    // Typing: several keystrokes inside the debounce window -> one request.
    let editor = visual.debug_bounds("agg-text-editor").unwrap();
    visual.simulate_click(editor.center(), Default::default());
    settle(visual);
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("[{ $match: { active: true } }, { $sort: { count: -1 } }]");
    visual
        .cx
        .executor()
        .advance_clock(Duration::from_millis(crate::aggregate::PREVIEW_DEBOUNCE_MS / 2));
    settle(visual);
    assert_eq!(agg_calls(&app, visual).len(), 1, "still inside the debounce window");
    visual.simulate_input(" ");
    visual
        .cx
        .executor()
        .advance_clock(Duration::from_millis(crate::aggregate::PREVIEW_DEBOUNCE_MS / 2 + 20));
    settle(visual);
    assert_eq!(agg_calls(&app, visual).len(), 1, "typing restarted the timer");
    agg_flush(visual);
    let calls = agg_calls(&app, visual);
    assert_eq!(calls.len(), 2, "exactly one request for the whole burst: {calls:?}");
    assert_eq!(
        calls[1].pipeline,
        vec![
            bson::doc! { "$match": { "active": true } },
            bson::doc! { "$sort": { "count": -1 } },
            bson::doc! { "$limit": 20_i64 },
        ]
    );
    let draft = agg_draft(&app, visual);
    assert!(draft.dirty);
    assert_eq!(draft.stages.len(), 2, "stages followed the valid text");
}

#[gpui::test]
fn invalid_text_shows_line_and_column_and_sends_nothing(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    let before = agg_calls(&app, visual).len();
    agg_type_pipeline(visual, "[\n  { $match: { a: 1 } },\n  { $project: { b: } }\n]");
    agg_flush(visual);
    assert_eq!(agg_calls(&app, visual).len(), before, "no request for an invalid pipeline");
    assert!(visual.debug_bounds("agg-text-error").is_some(), "inline error is visible");
    let message = app.read_with(visual, |this, _| {
        this.aggregate_draft(this.workspace.active_tab().unwrap().id)
            .map(|draft| draft.check().text_error)
            .unwrap()
    });
    let error = message.expect("parse error");
    assert_eq!((error.stage, error.line), (Some(2), 3));
    assert!(error.col > 1);
    assert!(visual.debug_bounds("agg-preview-invalid").is_some() || visual.debug_bounds("agg-tree-row").is_some());
    // Fixing the text clears the error and previews again.
    agg_type_pipeline(visual, "[{ $match: { active: true } }]");
    agg_flush(visual);
    assert!(visual.debug_bounds("agg-text-error").is_none());
    assert_eq!(agg_calls(&app, visual).len(), before + 1);
}

fn agg_stage_ids(
    app: &gpui::Entity<AppRoot>,
    visual: &gpui::VisualTestContext,
) -> Vec<u64> {
    agg_draft(app, visual).stages.iter().map(|stage| stage.id).collect()
}

/// `debug_bounds` for a selector built at run time (leaked: tests only).
fn agg_bounds(
    visual: &mut gpui::VisualTestContext,
    selector: impl Into<String>,
) -> Option<gpui::Bounds<gpui::Pixels>> {
    let selector: &'static str = Box::leak(selector.into().into_boxed_str());
    visual.debug_bounds(selector)
}

fn agg_click(visual: &mut gpui::VisualTestContext, selector: &str) {
    let bounds = agg_bounds(visual, selector.to_string())
        .unwrap_or_else(|| panic!("{selector} should render"));
    visual.simulate_click(bounds.center(), Default::default());
    settle(visual);
}

/// Picks `entry` (`before`, `after`, `duplicate`, `toggle`, `delete`) of a stage's "..." menu through real clicks.
fn agg_stage_menu(visual: &mut gpui::VisualTestContext, stage: u64, entry: &str) {
    agg_click(visual, &format!("agg-stage-more-{stage}"));
    agg_click(visual, &format!("agg-stage-menu-{entry}"));
}

const THREE_STAGES: &str = "[{ $match: { active: true } }, { $sort: { count: -1 } }, { $limit: 5 }]";

/// Opens a tab, loads `THREE_STAGES` through the Text editor and switches to
/// Stages through the real toggle.
fn agg_stages_app(
    cx: &mut TestAppContext,
) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual) = agg_open_tab(cx);
    // Tall enough for every card to be on screen (a card is an editor and a sample of documents).
    let size = visual.update(|window, _| window.viewport_size());
    visual.simulate_resize(gpui::size(size.width, gpui::px(2400.0)));
    settle(visual);
    agg_flush(visual);
    agg_type_pipeline(visual, THREE_STAGES);
    agg_click(visual, "agg-mode-stages");
    agg_flush(visual);
    (app, visual)
}

#[gpui::test]
fn stages_mode_previews_each_expanded_stage_truncated_at_that_stage(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    let ids = agg_stage_ids(&app, visual);
    assert_eq!(ids.len(), 3);
    for id in &ids {
        assert!(agg_bounds(visual, format!("agg-stage-{id}")).is_some(), "card {id}");
        assert!(agg_bounds(visual, format!("agg-stage-body-{id}")).is_some());
        assert!(agg_bounds(visual, format!("agg-stage-operator-{id}")).is_some());
        assert!(agg_bounds(visual, format!("agg-stage-handle-{id}")).is_some());
    }
    assert_eq!(agg_draft(&app, visual).mode, crate::aggregate::EditorMode::Stages);
    // The Stages switch (after the Text-mode request) sent one request per
    // expanded stage, each cut at its stage and capped by $limit.
    let calls = agg_calls(&app, visual);
    let stage_calls: Vec<_> = calls
        .iter()
        .filter(|call| call.payload.get("stage_index").is_some())
        .collect();
    assert_eq!(stage_calls.len(), 3, "{calls:?}");
    let mut by_index: Vec<(u64, usize)> = stage_calls
        .iter()
        .map(|call| (call.payload["stage_index"].as_u64().unwrap(), call.pipeline.len()))
        .collect();
    by_index.sort();
    assert_eq!(by_index, vec![(0, 2), (1, 3), (2, 4)], "stage i keeps i+1 stages plus the cap");
    // Per-stage counts: stage 3 is `$limit: 5` -> 5 documents.
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        let ui = this.aggregate_ui.tab(tab).unwrap();
        let count = |id: u64| ui.slot(super::aggregate::SlotKey::Stage(id)).unwrap().docs.len();
        assert_eq!((count(ids[0]), count(ids[1]), count(ids[2])), (20, 20, 5));
    });
    assert!(agg_bounds(visual, format!("agg-stage-docs-{}", ids[2])).is_some());
}

#[gpui::test]
fn stages_add_disable_delete_and_collapse_update_text_and_previews(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    let ids = agg_stage_ids(&app, visual);
    let sent = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| agg_calls(app, visual).len();

    // Disable the $sort stage: the text loses it and only 2 stages preview.
    let before = sent(&app, visual);
    agg_click(visual, &format!("agg-stage-toggle-{}", ids[1]));
    assert!(!agg_draft(&app, visual).text.contains("$sort"));
    agg_flush(visual);
    let calls = agg_calls(&app, visual);
    assert_eq!(calls.len() - before, 2, "one request per enabled stage: {calls:?}");
    assert!(calls[before..]
        .iter()
        .all(|call| call.pipeline.iter().all(|stage| stage.keys().next().unwrap() != "$sort")));
    assert!(agg_bounds(visual, format!("agg-stage-docs-{}", ids[1])).is_none(), "disabled stage has no preview");
    assert_eq!(agg_draft(&app, visual).disabled_count(), 1);

    // Add a stage after the first one.
    let before = sent(&app, visual);
    agg_stage_menu(visual, ids[0], "after");
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.stages.len(), 4);
    assert_eq!(draft.stages[1].operator, "$match", "new stage follows the first");
    agg_flush(visual);
    assert_eq!(sent(&app, visual) - before, 3, "previews follow the new enabled stage list");

    // Collapse the preview of the last stage: it is no longer requested.
    let last = *agg_stage_ids(&app, visual).last().unwrap();
    agg_click(visual, &format!("agg-stage-preview-toggle-{last}"));
    agg_flush(visual);
    let before = sent(&app, visual);
    agg_stage_menu(visual, agg_stage_ids(&app, visual)[1], "delete");
    agg_flush(visual);
    let calls = agg_calls(&app, visual);
    assert_eq!(calls.len() - before, 1, "only the first stage's preview remains requested: {calls:?}");
    assert_eq!(agg_draft(&app, visual).stages.len(), 3);
    // Expanding again requests it.
    agg_click(visual, &format!("agg-stage-preview-toggle-{last}"));
    agg_flush(visual);
    assert!(agg_bounds(visual, format!("agg-stage-docs-{last}")).is_some());
}

#[gpui::test]
fn dragging_a_stage_handle_reorders_stages_and_the_pipeline(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = agg_stages_app(cx);
    let ids = agg_stage_ids(&app, visual);
    let handle = agg_bounds(visual, format!("agg-stage-handle-{}", ids[2]))
        .expect("grip handle");
    let target = agg_bounds(visual, format!("agg-stage-{}", ids[0]))
        .expect("first stage card");
    let drop_at = gpui::point(target.center().x, target.top() + gpui::px(10.0));
    visual.simulate_mouse_down(handle.center(), gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_move(
        gpui::point(handle.center().x, handle.center().y - gpui::px(12.0)),
        gpui::MouseButton::Left,
        Default::default(),
    );
    visual.simulate_mouse_move(drop_at, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_up(drop_at, gpui::MouseButton::Left, Default::default());
    settle(visual);
    let order: Vec<u64> = agg_stage_ids(&app, visual);
    assert_eq!(order, vec![ids[2], ids[0], ids[1]], "the grabbed stage moved to the target position");
    assert!(agg_draft(&app, visual).text.starts_with("[\n  { $limit: 5 }"));
    let before = agg_calls(&app, visual).len();
    agg_flush(visual);
    let calls = agg_calls(&app, visual);
    assert_eq!(calls.len() - before, 3);
    let pipelines: Vec<String> = calls[before..]
        .iter()
        .map(|call| call.payload["pipeline"].as_str().unwrap().to_string())
        .collect();
    assert!(pipelines.iter().all(|text| text.starts_with("[\n  { $limit: 5 }")), "{pipelines:?}");
}

#[gpui::test]
fn operator_select_changes_the_stage_through_a_real_pick(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    let ids = agg_stage_ids(&app, visual);
    let before = agg_draft(&app, visual).stages[0].operator.clone();
    assert_eq!(before, "$match");
    // Open the Select of the first stage and pick the entry after $match with
    // real keys (the list starts with $match, $group, ...).
    agg_click(visual, &format!("agg-stage-operator-{}", ids[0]));
    visual.simulate_keystrokes("down");
    visual.simulate_keystrokes("enter");
    settle(visual);
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.stages[0].operator, "$group");
    assert_eq!(draft.stages[0].body, "{ active: true }", "text the user wrote is not overwritten by the template");
    assert!(draft.text.contains("$group"));

    // A stage that still holds the previous operator's template follows each pick.
    agg_stage_menu(visual, ids[0], "after");
    let added = agg_stage_ids(&app, visual)[1];
    assert_eq!(agg_draft(&app, visual).stages[1].body, crate::aggregate::stage_template("$match"));
    agg_click(visual, &format!("agg-stage-operator-{added}"));
    visual.simulate_keystrokes("down");
    visual.simulate_keystrokes("enter");
    settle(visual);
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.stages[1].operator, "$group");
    assert_eq!(draft.stages[1].body, crate::aggregate::stage_template("$group"), "an untouched template is replaced");
    assert!(draft.check().is_valid(), "the commented template previews and runs");
    // The Select shows the new choice when reopened.
    app.read_with(visual, |this, cx| {
        let tab = this.workspace.active_tab().unwrap().id;
        let select = &this.aggregate_ui.tab(tab).unwrap().stages[&ids[0]].operator;
        assert_eq!(select.read(cx).selected_value().map(String::as_str), Some("$group"));
    });
}

#[gpui::test]
fn text_and_stages_stay_in_sync_in_both_directions(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    let ids = agg_stage_ids(&app, visual);
    // Disable $sort in Stages, then switch to Text: the text omits it and says so.
    agg_click(visual, &format!("agg-stage-toggle-{}", ids[1]));
    agg_click(visual, "agg-mode-text");
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.mode, crate::aggregate::EditorMode::Text);
    assert!(!draft.text.contains("$sort"));
    assert!(visual.debug_bounds("agg-disabled-notice").is_some(), "disabled stages are announced in Text");
    let editor_text = app.read_with(visual, |this, cx| {
        let tab = this.workspace.active_tab().unwrap().id;
        this.aggregate_ui.tab(tab).unwrap().text_editor.as_ref().unwrap().read(cx).value().to_string()
    });
    assert_eq!(editor_text, draft.text, "the Text editor shows the regenerated pipeline");
    // Edit in Text, back to Stages: the disabled stage is still there.
    agg_type_pipeline(visual, "[{ $match: { active: false } }, { $limit: 9 }]");
    agg_click(visual, "agg-mode-stages");
    let draft = agg_draft(&app, visual);
    let ops: Vec<_> = draft.stages.iter().map(|stage| (stage.operator.as_str(), stage.enabled)).collect();
    assert_eq!(ops, [("$match", true), ("$sort", false), ("$limit", true)]);
    assert_eq!(draft.stages[0].body, "{ active: false }");
    // A broken text refuses the switch and says why.
    agg_click(visual, "agg-mode-text");
    agg_type_pipeline(visual, "[{ $match: ");
    agg_click(visual, "agg-mode-stages");
    assert_eq!(agg_draft(&app, visual).mode, crate::aggregate::EditorMode::Text);
    assert!(visual.debug_bounds("agg-notice").is_some());
}

#[gpui::test]
fn a_new_edit_cancels_the_in_flight_preview_and_ignores_its_late_answer(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    app.update(visual, |this, _| {
        this.scenario_ui
            .service
            .as_mut()
            .unwrap()
            .fixture_mut()
            .set_aggregate_latency(Duration::from_secs(2));
    });
    agg_flush(visual);
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        assert_eq!(this.aggregate_ui.running_count(tab), 1, "request in flight");
    });
    assert_eq!(agg_calls(&app, visual).len(), 1);
    // Edit while it is running: the old request is cancelled.
    agg_type_pipeline(visual, "[{ $match: { active: true } }, { $limit: 3 }]");
    let cancels = app.read_with(visual, |this, _| {
        this.scenario_ui.service.as_ref().unwrap().fixture().aggregate_cancels()
    });
    assert_eq!(cancels, 1, "the stale preview was cancelled");
    agg_flush(visual);
    // Let every answer arrive: only the newest request's result is applied.
    visual.cx.executor().advance_clock(Duration::from_secs(3));
    settle(visual);
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        let slot = this.aggregate_ui.tab(tab).unwrap().slot(super::aggregate::SlotKey::Main).unwrap();
        assert_eq!(slot.docs.len(), 3, "the late answer of the old request did not overwrite the new one");
        assert_eq!(this.aggregate_ui.running_count(tab), 0);
    });
}

#[gpui::test]
fn stage_previews_run_at_most_two_at_a_time(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    agg_type_pipeline(visual, "[{ $match: {} }, { $sort: { count: 1 } }, { $skip: 1 }, { $limit: 4 }]");
    agg_flush(visual);
    app.update(visual, |this, _| {
        this.scenario_ui
            .service
            .as_mut()
            .unwrap()
            .fixture_mut()
            .set_aggregate_latency(Duration::from_secs(2));
    });
    agg_click(visual, "agg-mode-stages");
    agg_flush(visual);
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    app.read_with(visual, |this, _| {
        assert_eq!(this.aggregate_ui.running_count(tab), 2, "two of the four stage previews run");
    });
    let in_first_wave = agg_calls(&app, visual).iter().filter(|call| call.payload.get("stage_index").is_some()).count();
    assert_eq!(in_first_wave, 2);
    visual.cx.executor().advance_clock(Duration::from_secs(2) + Duration::from_millis(50));
    settle(visual);
    let in_second_wave = agg_calls(&app, visual).iter().filter(|call| call.payload.get("stage_index").is_some()).count();
    assert_eq!(in_second_wave, 4, "the queued previews start as slots free up");
    visual.cx.executor().advance_clock(Duration::from_secs(3));
    settle(visual);
    app.read_with(visual, |this, _| assert_eq!(this.aggregate_ui.running_count(tab), 0));
}

fn agg_grid_rows(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> usize {
    app.read_with(visual, |this, _| this.active_grid().row_count())
}

fn full_calls(calls: &[crate::ui_fixture::FixtureAggregateCall]) -> Vec<&crate::ui_fixture::FixtureAggregateCall> {
    calls
        .iter()
        .filter(|call| call.payload["mode"] == "full")
        .collect()
}

#[gpui::test]
fn run_shows_the_full_result_in_the_grid_and_pages_with_skip_and_limit(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    agg_type_pipeline(visual, "[{ $match: { active: true } }]");
    agg_flush(visual);
    assert!(visual.debug_bounds("agg-results").is_none(), "no result area before the first run");
    agg_click(visual, "agg-run");
    assert!(visual.debug_bounds("agg-results").is_some(), "Run opens the result area in the tab");
    let calls = agg_calls(&app, visual);
    let runs = full_calls(&calls);
    assert_eq!(runs.len(), 1);
    // Compass-style window: user stages + $limit page+1 (no $skip on page 1).
    assert_eq!(
        runs[0].pipeline,
        vec![bson::doc! { "$match": { "active": true } }, bson::doc! { "$limit": 201_i64 }]
    );
    // 120 matching documents: one page of 120, no next page.
    assert_eq!(agg_grid_rows(&app, visual), 120);
    assert!(visual.debug_bounds("grid-body-cell-0-0").is_some(), "the normal Mongo grid renders the rows");
    assert!(visual.debug_bounds("page-next").is_some());

    // Pagination: a smaller page size makes a second page; Next runs $skip + $limit.
    app.update(visual, |this, cx| {
        let tab = this.workspace.active_tab().unwrap().id;
        this.set_output_limit(tab, 50, cx);
    });
    settle(visual);
    assert_eq!(agg_grid_rows(&app, visual), 50);
    agg_click(visual, "page-next");
    let calls = agg_calls(&app, visual);
    let last = full_calls(&calls).last().copied().unwrap().clone();
    assert_eq!(
        last.pipeline[1..],
        [bson::doc! { "$skip": 50_i64 }, bson::doc! { "$limit": 51_i64 }]
    );
    assert_eq!(agg_grid_rows(&app, visual), 50);
    agg_click(visual, "page-next");
    assert_eq!(agg_grid_rows(&app, visual), 20, "last page");
    // The result is read-only unless the pipeline is $match/$sort/$skip/$limit with _id.
    assert!(visual.debug_bounds("agg-editability").is_some());
}

#[gpui::test]
fn run_of_an_invalid_pipeline_is_blocked_with_a_message_and_sends_nothing(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: { a: } }]");
    agg_click(visual, "agg-run");
    assert!(full_calls(&agg_calls(&app, visual)).is_empty());
    assert!(visual.debug_bounds("agg-notice").is_some(), "the blocker is explained");
    assert!(visual.debug_bounds("agg-results").is_none());
}

#[gpui::test]
fn out_pipeline_needs_confirmation_and_previews_never_write(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: { active: true } }, { $out: 'copy' }]");
    agg_flush(visual);
    // The preview ran without the $out stage.
    let calls = agg_calls(&app, visual);
    let preview = calls.iter().rev().find(|call| call.payload["mode"] == "preview").unwrap();
    assert!(preview.pipeline.iter().all(|stage| stage.keys().next().unwrap() != "$out"), "{preview:?}");
    assert_eq!(preview.pipeline.last().unwrap(), &bson::doc! { "$limit": 20_i64 });

    // Run asks first; Cancel runs nothing.
    agg_click(visual, "agg-run");
    assert!(visual.debug_bounds("agg-write-warning").is_some(), "confirmation dialog opens");
    assert!(full_calls(&agg_calls(&app, visual)).is_empty(), "nothing ran yet");
    agg_click(visual, "agg-write-cancel");
    assert!(visual.debug_bounds("agg-write-warning").is_none());
    assert!(full_calls(&agg_calls(&app, visual)).is_empty());
    assert!(agg_writes(&app, visual).is_empty());

    // Run again and confirm: the full request carries confirm_write and no
    // window stages after the $out.
    agg_click(visual, "agg-run");
    agg_click(visual, "agg-write-confirm");
    let calls = agg_calls(&app, visual);
    let runs = full_calls(&calls);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].payload["confirm_write"], true);
    assert_eq!(runs[0].pipeline.len(), 2, "no $skip/$limit appended after $out: {:?}", runs[0].pipeline);
    assert_eq!(agg_writes(&app, visual), vec![("$out".to_string(), "copy".to_string())]);
    // Refresh / paging never re-run a writing pipeline implicitly.
    app.update(visual, |this, cx| this.run_active_tab_query(cx));
    settle(visual);
    assert_eq!(agg_writes(&app, visual).len(), 1);
    assert!(visual.debug_bounds("agg-notice").is_some());
}

#[gpui::test]
fn explain_opens_a_dialog_with_the_plan_json_and_strips_writes_for_execution_stats(
    cx: &mut TestAppContext,
) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: { active: true } }, { $out: 'copy' }]");
    agg_click(visual, "agg-explain");
    assert!(visual.debug_bounds("agg-explain-json").is_some(), "plan is shown as JSON");
    let calls = agg_calls(&app, visual);
    let explain = calls.iter().rev().find(|call| call.kind == "mongo_aggregate_explain").unwrap();
    assert_eq!(explain.payload["verbosity"], "queryPlanner");
    assert_eq!(explain.pipeline.len(), 2, "queryPlanner never runs $out, so it stays in the plan");
    agg_click(visual, "agg-explain-close");
    assert!(visual.debug_bounds("agg-explain-json").is_none());
    // executionStats through the dropdown menu: the write stage is stripped.
    agg_open_dropdown(visual, "agg-explain-dropdown");
    agg_click(visual, "agg-explain-stats");
    let calls = agg_calls(&app, visual);
    let stats = calls.iter().rev().find(|call| call.kind == "mongo_aggregate_explain").unwrap();
    assert_eq!(stats.payload["verbosity"], "executionStats");
    assert_eq!(stats.pipeline, vec![bson::doc! { "$match": { "active": true } }], "executionStats would run $out, so it is stripped");
    assert!(visual.debug_bounds("agg-explain-json").is_some());
    agg_click(visual, "agg-explain-close");
    assert!(agg_writes(&app, visual).is_empty(), "explain never writes");
}

fn agg_open_dropdown(visual: &mut gpui::VisualTestContext, selector: &'static str) {
    let trigger = visual.debug_bounds(selector).expect("split button");
    visual.simulate_click(
        gpui::point(trigger.right() - gpui::px(3.0), trigger.center().y),
        Default::default(),
    );
    settle(visual);
}

#[gpui::test]
fn export_code_copies_the_pipeline_as_mongosh(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_wide(visual);
    agg_type_pipeline(visual, "[{ $match: { _id: ObjectId('507f191e810c19729de860ea') } }, { $sort: { zeta: 1, alpha: -1 } }]");
    agg_click(visual, "agg-export-code");
    let copied = visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(
        copied.as_deref(),
        Some("db.fixture_collection_00.aggregate([\n  { $match: { _id: ObjectId(\"507f191e810c19729de860ea\") } },\n  { $sort: { zeta: 1, alpha: -1 } }\n])"),
        "shell syntax, key order preserved"
    );
    assert!(visual.debug_bounds("agg-notice").is_some());
    // An invalid pipeline copies nothing new and says why.
    agg_type_pipeline(visual, "[{ $match: ");
    visual.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("sentinel".into())));
    agg_click(visual, "agg-export-code");
    let copied = visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some("sentinel"));
    let _ = app;
}

#[gpui::test]
fn export_data_writes_the_whole_result_and_surfaces_errors(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_wide(visual);
    agg_type_pipeline(visual, "[{ $match: { active: true } }, { $project: { name: 1, count: 1 } }]");
    agg_click(visual, "agg-export-data");
    agg_click(visual, "agg-export-csv");
    assert!(visual.debug_bounds("agg-export-done").is_some(), "completion is reported");
    let exports = app.read_with(visual, |this, _| {
        this.scenario_ui.service.as_ref().unwrap().fixture().aggregate_exports().to_vec()
    });
    assert_eq!(exports.len(), 1);
    let text = std::fs::read_to_string(&exports[0].1).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next().unwrap(), "_id,name,count");
    assert_eq!(text.lines().count(), 121, "all 120 matching documents, not one page: {}", text.lines().count());
    std::fs::remove_file(&exports[0].1).unwrap();
    // The window stages of a Run are not part of an export: the pipeline is the user's.
    assert!(!exports[0].0.contains("$limit"));
    visual.simulate_keystrokes("escape");
    settle(visual);

    // A failing export is shown, not swallowed.
    app.update(visual, |this, _| {
        this.scenario_ui.service.as_mut().unwrap().fixture_mut().fail_next_aggregate_export("disk full");
    });
    agg_click(visual, "agg-export-data");
    agg_click(visual, "agg-export-json");
    assert!(visual.debug_bounds("agg-export-error").is_some());
    visual.simulate_keystrokes("escape");
    settle(visual);

    // A pipeline that writes cannot be exported.
    agg_type_pipeline(visual, "[{ $match: {} }, { $out: 'copy' }]");
    agg_click(visual, "agg-export-data");
    agg_click(visual, "agg-export-csv");
    assert!(visual.debug_bounds("agg-notice").is_some());
    assert_eq!(app.read_with(visual, |this, _| this.scenario_ui.service.as_ref().unwrap().fixture().aggregate_exports().len()), 1);
    assert!(agg_writes(&app, visual).is_empty());
}

fn agg_set_input(visual: &mut gpui::VisualTestContext, selector: &'static str, text: &str) {
    let bounds = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} renders"));
    visual.simulate_click(bounds.center(), Default::default());
    settle(visual);
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input(text);
    settle(visual);
}

#[gpui::test]
fn options_popover_edits_sample_size_max_time_collation_and_disk_use(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    agg_click(visual, "agg-options");
    assert!(visual.debug_bounds("agg-options-panel").is_some(), "popover opens");
    let panel = visual.debug_bounds("agg-options-panel").unwrap();
    let button = visual.debug_bounds("agg-options").unwrap();
    assert!(panel.top() >= button.bottom(), "anchored below the trigger: {panel:?} {button:?}");
    let viewport = visual.update(|window, _| window.viewport_size());
    assert!(
        panel.right() <= viewport.width && panel.bottom() <= viewport.height,
        "inside the window {viewport:?}: {panel:?}"
    );

    agg_set_input(visual, "agg-opt-sample", "7");
    agg_set_input(visual, "agg-opt-maxtime", "12345");
    agg_set_input(visual, "agg-opt-collation", "{ locale: 'en', strength: 2 }");
    agg_click(visual, "agg-opt-disk");
    let options = agg_draft(&app, visual).options;
    assert_eq!(options.sample_size, 7);
    assert_eq!(options.max_time_ms, 12345);
    assert!(options.allow_disk_use);
    assert_eq!(options.collation, "{ locale: 'en', strength: 2 }");
    agg_flush(visual);
    let last = agg_calls(&app, visual).pop().unwrap();
    assert_eq!(last.payload["sample_size"], 7);
    assert_eq!(last.payload["max_time_ms"], 12345);
    assert_eq!(last.payload["allow_disk_use"], true);
    assert_eq!(last.payload["collation"], "{ locale: 'en', strength: 2 }");
    assert_eq!(last.pipeline.last().unwrap(), &bson::doc! { "$limit": 7_i64 }, "the preview cap follows the sample size");

    // Invalid values are explained and block requests.
    let before = agg_calls(&app, visual).len();
    agg_set_input(visual, "agg-opt-collation", "{ locale");
    assert!(visual.debug_bounds("agg-opt-error").is_some());
    agg_flush(visual);
    assert_eq!(agg_calls(&app, visual).len(), before, "no request with an invalid collation");
    agg_set_input(visual, "agg-opt-sample", "abc");
    assert!(visual.debug_bounds("agg-opt-error").is_some());
    assert_eq!(agg_draft(&app, visual).options.sample_size, 7, "the bad text did not replace the number");
    // Escape closes the popover and the values are still there when reopened.
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(visual.debug_bounds("agg-options-panel").is_none());
}

#[gpui::test]
fn preview_toggle_turns_requests_off_and_on(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    assert_eq!(agg_calls(&app, visual).len(), 1);
    let toggle = visual.debug_bounds("agg-preview-toggle").unwrap();
    // The switch sits at the right edge of the labelled group.
    visual.simulate_click(gpui::point(toggle.right() - gpui::px(10.0), toggle.center().y), Default::default());
    settle(visual);
    assert!(!agg_draft(&app, visual).preview);
    assert!(visual.debug_bounds("agg-preview-off").is_some());
    agg_type_pipeline(visual, "[{ $match: { active: true } }]");
    agg_flush(visual);
    assert_eq!(agg_calls(&app, visual).len(), 1, "no preview request while Preview is off");
    visual.simulate_click(gpui::point(toggle.right() - gpui::px(10.0), toggle.center().y), Default::default());
    agg_flush(visual);
    assert!(agg_draft(&app, visual).preview);
    assert_eq!(agg_calls(&app, visual).len(), 2, "turning it on previews the current pipeline");
}

fn saved_rows(
    app: &gpui::Entity<AppRoot>,
    visual: &gpui::VisualTestContext,
) -> Vec<engine_storage::aggregate::SavedAggregate> {
    app.read_with(visual, |this, _| {
        this.aggregate_store
            .get()
            .and_then(|store| store.as_ref().ok())
            .map(|store| {
                store
                    .list(crate::ui_fixture::MONGO_ID, "fixture_db_0")
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    })
}

/// Save (first time) through the real Save button and dialog.
fn agg_save_as(visual: &mut gpui::VisualTestContext, name: &str) {
    agg_click(visual, "agg-save");
    assert!(visual.debug_bounds("agg-save-name").is_some(), "name dialog opens");
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input(name);
    visual.simulate_keystrokes("enter");
    settle(visual);
    visual.cx.executor().advance_clock(Duration::from_millis(50));
    settle(visual);
}

#[gpui::test]
fn save_writes_the_pipeline_options_and_database_and_retitles_the_tab(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: { active: true } }, { $sort: { count: -1 } }, { $limit: 5 }]");
    agg_click(visual, "agg-mode-stages");
    let ids = agg_stage_ids(&app, visual);
    agg_click(visual, &format!("agg-stage-toggle-{}", ids[1]));
    agg_click(visual, "agg-options");
    agg_set_input(visual, "agg-opt-sample", "11");
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(agg_draft(&app, visual).dirty);

    agg_save_as(visual, "Top active");
    let rows = saved_rows(&app, visual);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!((row.name.as_str(), row.database.as_str(), row.collection.as_str()), ("Top active", "fixture_db_0", "fixture_collection_00"));
    assert_eq!(row.kind, "aggregate");
    assert!(row.pipeline_json.contains("$limit") && !row.pipeline_json.contains("$sort"), "effective pipeline only: {}", row.pipeline_json);
    let options = crate::aggregate::AggregateOptions::from_json(row.options_json.as_deref());
    assert_eq!(options.sample_size, 11);
    assert_eq!(options.disabled.len(), 1);
    assert_eq!(options.disabled[0].operator, "$sort");
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.name.as_deref(), Some("Top active"));
    assert_eq!(draft.saved_id.as_deref(), Some(row.id.as_str()));
    assert!(!draft.dirty);
    app.read_with(visual, |this, _| {
        assert_eq!(this.workspace.active_tab().unwrap().title, "fixture_collection_00 · Top active");
    });
    assert!(visual.debug_bounds("agg-dirty").is_none());

    // Save again updates the same row (no dialog, no duplicate).
    agg_click(visual, "agg-mode-text");
    agg_type_pipeline(visual, "[{ $limit: 3 }]");
    assert!(visual.debug_bounds("agg-dirty").is_some() || agg_draft(&app, visual).dirty);
    agg_click(visual, "agg-save");
    visual.cx.executor().advance_clock(Duration::from_millis(50));
    settle(visual);
    assert!(visual.debug_bounds("agg-save-name").is_none());
    let rows = saved_rows(&app, visual);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, row.id);
    assert_eq!(rows[0].pipeline_json, r#"[{"$limit":3}]"#, "strict JSON for other readers");
    assert!(
        crate::aggregate::AggregateOptions::from_json(rows[0].options_json.as_deref())
            .shell_text
            .is_some_and(|text| text.contains("$limit: 3")),
        "the user's own text is kept alongside"
    );
}

#[gpui::test]
fn save_as_creates_a_second_entry_and_refuses_a_duplicate_name(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: {} }]");
    agg_save_as(visual, "First");
    // Save As through the dropdown menu.
    agg_open_dropdown(visual, "agg-save-dropdown");
    agg_click(visual, "agg-menu-save-as");
    assert!(visual.debug_bounds("agg-save-name").is_some());
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("first");
    visual.simulate_keystrokes("enter");
    settle(visual);
    visual.cx.executor().advance_clock(Duration::from_millis(50));
    settle(visual);
    assert_eq!(saved_rows(&app, visual).len(), 1, "a duplicate name (case-insensitive) is refused");
    assert!(visual.debug_bounds("agg-notice").is_some());
    agg_open_dropdown(visual, "agg-save-dropdown");
    agg_click(visual, "agg-menu-save-as");
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("Second");
    visual.simulate_keystrokes("enter");
    settle(visual);
    visual.cx.executor().advance_clock(Duration::from_millis(50));
    settle(visual);
    let rows = saved_rows(&app, visual);
    assert_eq!(rows.len(), 2);
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.name.as_deref(), Some("Second"), "the tab now edits the copy");
    assert_ne!(rows[0].id, rows[1].id);
    // An empty name is rejected before anything is written.
    agg_open_dropdown(visual, "agg-save-dropdown");
    agg_click(visual, "agg-menu-save-as");
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_keystrokes("backspace");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(saved_rows(&app, visual).len(), 2);
}

#[gpui::test]
fn create_new_opens_a_fresh_pipeline_for_the_same_collection(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_wide(visual);
    agg_type_pipeline(visual, "[{ $match: { active: true } }]");
    agg_click(visual, "agg-create-new");
    app.read_with(visual, |this, _| {
        let tabs: Vec<_> = this
            .workspace
            .tabs()
            .iter()
            .filter(|tab| tab.query_mode.is_mongo_aggregate())
            .collect();
        assert_eq!(tabs.len(), 2);
        let active = this.workspace.active_tab().unwrap();
        assert_eq!(active.collection, "fixture_collection_00");
        let draft = active.aggregate.as_ref().unwrap();
        assert_eq!(draft.text, "[]");
        assert!(draft.saved_id.is_none() && draft.name.is_none());
    });
}

#[gpui::test]
fn saved_aggregations_appear_in_the_sidebar_and_open_rename_and_delete(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: { active: true } }, { $limit: 4 }]");
    agg_click(visual, "agg-mode-stages");
    let ids = agg_stage_ids(&app, visual);
    agg_click(visual, &format!("agg-stage-toggle-{}", ids[1]));
    agg_save_as(visual, "Active only");
    // The collection row is now expandable and lists the group, then the item.
    let expandable = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| {
            this.navigator
                .visible_rows()
                .into_iter()
                .find(|row| row.label == "fixture_collection_00")
                .map(|row| row.expandable)
        })
    };
    assert_eq!(expandable(&app, visual), Some(true), "a collection with saved aggregations can expand");
    let other = app.read_with(visual, |this, _| {
        this.navigator.visible_rows().into_iter().find(|row| row.label == "fixture_collection_01").map(|row| row.expandable)
    });
    assert_eq!(other, Some(true), "other collections expand too: to their Indexes folder");
    expand_sidebar_row(&app, visual, "fixture_collection_00");
    assert!(sidebar_labels(&app, visual).iter().any(|label| label == "Aggregations (1)"), "{:?}", sidebar_labels(&app, visual));
    expand_sidebar_row(&app, visual, "Aggregations (1)");
    assert!(sidebar_labels(&app, visual).iter().any(|label| label == "Active only"));

    // Opening activates the existing tab (no duplicate), closing it and
    // opening again restores pipeline, options and the disabled stage.
    let item = app.read_with(visual, |this, _| {
        this.navigator.visible_rows().into_iter().find(|row| row.label == "Active only").unwrap()
    });
    app.update(visual, |this, cx| this.handle_navigator_click(&item, cx));
    settle(visual);
    app.read_with(visual, |this, _| {
        let count = this.workspace.tabs().iter().filter(|tab| tab.query_mode.is_mongo_aggregate()).count();
        assert_eq!(count, 1, "already open: activated");
    });
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    app.update(visual, |this, cx| this.close_tab(tab, cx));
    settle(visual);
    app.update(visual, |this, cx| this.handle_navigator_click(&item, cx));
    settle(visual);
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.name.as_deref(), Some("Active only"));
    let ops: Vec<_> = draft.stages.iter().map(|stage| (stage.operator.as_str(), stage.enabled)).collect();
    assert_eq!(ops, [("$match", true), ("$limit", false)]);
    assert!(!draft.dirty);

    // Context menu: Rename.
    right_click_label(&app, visual, "Active only");
    assert!(visual.debug_bounds("agg-menu-open").is_some() && visual.debug_bounds("agg-menu-delete").is_some());
    click_debug_button(visual, "agg-menu-rename");
    settle(visual);
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("Renamed");
    visual.simulate_keystrokes("enter");
    settle(visual);
    visual.cx.executor().advance_clock(Duration::from_millis(50));
    settle(visual);
    assert_eq!(saved_rows(&app, visual)[0].name, "Renamed");
    assert!(sidebar_labels(&app, visual).iter().any(|label| label == "Renamed"), "{:?}", sidebar_labels(&app, visual));
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        assert_eq!(tab.title, "fixture_collection_00 · Renamed", "open tabs follow the rename");
    });

    // Delete (with confirmation).
    right_click_label(&app, visual, "Renamed");
    click_debug_button(visual, "agg-menu-delete");
    settle(visual);
    assert!(visual.debug_bounds("agg-delete-confirm").is_some());
    click_debug_button(visual, "agg-delete-confirm");
    visual.cx.executor().advance_clock(Duration::from_millis(50));
    settle(visual);
    assert!(saved_rows(&app, visual).is_empty());
    assert_eq!(expandable(&app, visual), Some(true), "no saved aggregations: the Indexes folder is all that is left to open");
    let draft = agg_draft(&app, visual);
    assert!(draft.saved_id.is_none() && draft.dirty, "the open tab keeps its pipeline but is no longer saved");
}

#[gpui::test]
fn aggregate_tabs_survive_the_session_snapshot_with_disabled_stages_and_options(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: { active: true } }, { $sort: { count: -1 } }, { $limit: 5 }]");
    agg_click(visual, "agg-mode-stages");
    let ids = agg_stage_ids(&app, visual);
    agg_click(visual, &format!("agg-stage-toggle-{}", ids[1]));
    agg_click(visual, "agg-options");
    agg_set_input(visual, "agg-opt-sample", "9");
    visual.simulate_keystrokes("escape");
    settle(visual);
    let snapshot = app.read_with(visual, |this, _| this.workspace.snapshot());
    let json = crate::gpui_session::encode(&snapshot).expect("encode");
    let decoded: crate::gpui_session::GpuiSession = serde_json::from_slice(&json).expect("decode");
    let mut other = crate::workspace::WorkspaceState::default();
    other.restore_snapshot(&decoded, |_| true);
    let tab = other.tabs().iter().find(|tab| tab.query_mode.is_mongo_aggregate()).expect("restored");
    let draft = tab.aggregate.as_ref().unwrap();
    assert_eq!(draft.mode, crate::aggregate::EditorMode::Stages);
    assert_eq!(draft.options.sample_size, 9);
    let ops: Vec<_> = draft.stages.iter().map(|stage| (stage.operator.as_str(), stage.enabled)).collect();
    assert_eq!(ops, [("$match", true), ("$sort", false), ("$limit", true)]);
    assert_eq!(tab.collection, "fixture_collection_00");
    // An old session file without the field still loads (serde default).
    let legacy = r#"{"version":1,"tabs":[{"kind":"query","title":"x","query_mode":"mongoFind"}]}"#;
    let parsed: crate::gpui_session::GpuiSession = serde_json::from_str(legacy).unwrap();
    assert!(parsed.tabs[0].aggregate.is_none());
}

#[gpui::test]
fn rendering_never_parses_and_an_edit_derives_exactly_once(cx: &mut TestAppContext) {
    // Eight stages: with the old per-card `check()` every frame parsed all
    // stages once per card (O(N^2)).
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    agg_type_pipeline(
        visual,
        "[{ $match: { a: 1 } }, { $sort: { b: 1 } }, { $skip: 1 }, { $limit: 9 }, { $match: { c: 2 } }, { $sort: { d: -1 } }, { $skip: 2 }, { $limit: 8 }]",
    );
    agg_click(visual, "agg-mode-stages");
    agg_flush(visual);
    assert_eq!(agg_stage_ids(&app, visual).len(), 8);
    let parses = crate::mongo_aggregate::parse::parser_runs;
    let derives = crate::aggregate::derive_runs;
    let (p0, d0) = (parses(), derives());
    for _ in 0..12 {
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
    }
    assert_eq!(parses(), p0, "12 renders of an unchanged tab parsed nothing");
    assert_eq!(derives(), d0, "and re-derived nothing");

    // One keystroke into a stage body = one edit = one derive.
    let first = agg_stage_ids(&app, visual)[0];
    let body = agg_bounds(visual, format!("agg-stage-body-{first}")).unwrap();
    visual.simulate_click(body.center(), Default::default());
    settle(visual);
    let d1 = derives();
    visual.simulate_input("x");
    settle(visual);
    assert_eq!(derives() - d1, 1, "one edit, one analysis");
    let p1 = parses();
    for _ in 0..12 {
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
    }
    assert_eq!(parses(), p1, "rendering after the edit parses nothing either");
    assert_eq!(derives() - d1, 1);
    // The Text mode (and the Run output badge) are cached the same way.
    agg_click(visual, "agg-mode-text");
    let p2 = parses();
    for _ in 0..6 {
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
    }
    assert_eq!(parses(), p2);
}

#[gpui::test]
fn cancelled_previews_keep_their_slot_until_they_finish(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    agg_type_pipeline(visual, "[{ $match: {} }, { $sort: { count: 1 } }, { $skip: 1 }, { $limit: 4 }]");
    agg_flush(visual);
    app.update(visual, |this, _| {
        this.scenario_ui.service.as_mut().unwrap().fixture_mut().set_aggregate_latency(Duration::from_secs(4));
    });
    agg_click(visual, "agg-mode-stages");
    agg_flush(visual);
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    app.read_with(visual, |this, _| assert_eq!(this.aggregate_ui.running_count(tab), 2));
    let requests = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| agg_calls(app, visual).len();
    let before = requests(&app, visual);
    // Edit a stage: both in-flight previews are cancelled, but the server is
    // still working on them, so no new request may start yet.
    let first = agg_stage_ids(&app, visual)[0];
    let body = agg_bounds(visual, format!("agg-stage-body-{first}")).unwrap();
    visual.simulate_click(body.center(), Default::default());
    settle(visual);
    visual.simulate_input(" ");
    agg_flush(visual);
    let cancels = app.read_with(visual, |this, _| this.scenario_ui.service.as_ref().unwrap().fixture().aggregate_cancels());
    assert_eq!(cancels, 2, "both in-flight previews were cancelled");
    app.read_with(visual, |this, _| assert_eq!(this.aggregate_ui.running_count(tab), 2, "cancelled jobs still hold their slots"));
    assert_eq!(requests(&app, visual), before, "the new generation waits for free slots");
    // When the cancelled requests finish, the queue moves on.
    visual.cx.executor().advance_clock(Duration::from_secs(4) + Duration::from_millis(100));
    settle(visual);
    assert!(requests(&app, visual) > before, "queued previews start once slots free up");
    app.read_with(visual, |this, _| assert!(this.aggregate_ui.running_count(tab) <= 2));
}

#[gpui::test]
fn a_late_answer_of_a_superseded_explain_leaves_the_newer_explain_alone(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: { active: true } }]");
    app.update(visual, |this, _| {
        this.scenario_ui.service.as_mut().unwrap().fixture_mut().set_aggregate_latency(Duration::from_secs(2));
    });
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    agg_click(visual, "agg-explain");
    let first = app.read_with(visual, |this, _| this.aggregate_ui.explain_state(tab)).expect("first explain");
    assert!(first.1, "first explain is in flight");
    visual.cx.executor().advance_clock(Duration::from_secs(1));
    // A second explain while the first is still waiting.
    app.update_in(visual, |this, window, cx| {
        this.explain_aggregate(tab, crate::mongo_aggregate::ExplainVerbosity::ExecutionStats, window, cx);
    });
    settle(visual);
    let second = app.read_with(visual, |this, _| this.aggregate_ui.explain_state(tab)).expect("second explain");
    assert_ne!(second.0, first.0);
    assert!(second.1);
    // The first one's answer arrives now (t = 2.1 s); the second is due at 3 s.
    visual.cx.executor().advance_clock(Duration::from_millis(1100));
    settle(visual);
    assert_eq!(
        app.read_with(visual, |this, _| this.aggregate_ui.explain_state(tab)),
        Some((second.0, true)),
        "the late answer of explain #1 must not mark explain #2 as answered"
    );
    visual.cx.executor().advance_clock(Duration::from_secs(1));
    settle(visual);
    assert_eq!(app.read_with(visual, |this, _| this.aggregate_ui.explain_state(tab)), Some((second.0, false)));
}

#[gpui::test]
fn a_save_that_finishes_after_further_edits_leaves_the_draft_dirty(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: { active: true } }]");
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    // Start the save and edit again before its completion runs.
    app.update(visual, |this, cx| {
        this.commit_aggregate_save(tab, Some("Racy".into()), false, cx);
        this.aggregate_draft_mut(tab).unwrap().apply_text("[{ $limit: 1 }]").unwrap();
    });
    settle(visual);
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.name.as_deref(), Some("Racy"), "the save itself succeeded");
    assert!(draft.saved_id.is_some());
    assert!(draft.dirty, "the text typed during the save is not in the saved row");
    let rows = saved_rows(&app, visual);
    assert!(rows[0].pipeline_json.contains("active"), "{}", rows[0].pipeline_json);
    // A save with no edits in between is clean.
    app.update(visual, |this, cx| this.commit_aggregate_save(tab, None, false, cx));
    settle(visual);
    assert!(!agg_draft(&app, visual).dirty);
}

#[gpui::test]
fn a_failed_store_open_is_reported_once_and_retried_only_by_an_explicit_action(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    app.update(visual, |this, cx| {
        this.aggregate_store = Arc::new(std::sync::OnceLock::from(Err("disk is read-only".to_string())));
        this.refresh_saved_aggregates(crate::ui_fixture::MONGO_ID, "fixture_db_0", cx);
    });
    settle(visual);
    let notice = app.read_with(visual, |this, _| this.sidebar.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("read-only")), "{notice:?}");
    // Further sidebar loads neither retry the open nor repeat the message.
    app.update(visual, |this, cx| {
        this.sidebar.notice = None;
        this.refresh_saved_aggregates(crate::ui_fixture::MONGO_ID, "fixture_db_0", cx);
        this.refresh_saved_aggregates(crate::ui_fixture::MONGO_ID, "fixture_db_1", cx);
    });
    settle(visual);
    app.read_with(visual, |this, _| {
        assert!(this.sidebar.notice.is_none(), "reported once");
        assert!(this.aggregate_store.get().is_some_and(Result::is_err), "the failure is kept, not retried");
    });
    // Save is an explicit action: it retries (and succeeds here).
    agg_type_pipeline(visual, "[{ $match: {} }]");
    agg_save_as(visual, "After retry");
    app.read_with(visual, |this, _| assert!(this.aggregate_store.get().is_some_and(Result::is_ok)));
    assert_eq!(saved_rows(&app, visual).len(), 1);
}

// ---- where the output shows (`results::placement`) ---------------------------------------------

/// Opens an aggregate tab at a size that fits both layouts, runs a pipeline; its id.
fn agg_ran_tab(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, u64) {
    let (app, visual) = agg_open_tab(cx);
    visual.update(|_, cx| actions::bind_keys(cx));
    visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(900.0)));
    settle(visual);
    agg_flush(visual);
    agg_type_pipeline(visual, "[{ $match: { active: true } }]");
    agg_flush(visual);
    agg_click(visual, "agg-run");
    assert!(visual.debug_bounds("agg-results").is_some(), "the output is open");
    let tab = active_tab(&app, visual);
    (app, visual, tab)
}

#[gpui::test]
fn the_aggregate_output_goes_right_below_to_a_tab_and_to_a_window(cx: &mut TestAppContext) {
    use crate::app::results::placement::ResultsPlace;
    let (app, visual, query) = agg_ran_tab(cx);
    let windows = |visual: &mut gpui::VisualTestContext| visual.cx.update(|cx| cx.windows().len());

    // Below (the setting's default): the Results header sits under the pipeline editor.
    let editor = visual.debug_bounds("agg-tab").expect("editor");
    let header = visual.debug_bounds("results-header").expect("Results header");
    assert!(header.top() >= editor.bottom() - gpui::px(1.0), "below: {editor:?} {header:?}");

    // Right: side by side, the editor over the whole height.
    pick_results_place(visual, "right");
    let editor = visual.debug_bounds("agg-tab").expect("editor");
    let header = visual.debug_bounds("results-header").expect("Results header");
    assert!(header.left() >= editor.right() - gpui::px(1.0), "right: {editor:?} {header:?}");
    assert!(editor.size.height > gpui::px(600.0), "the editor has the full height: {editor:?}");
    assert!(visual.debug_bounds("agg-results").is_some());
    pick_results_place(visual, "below");
    let editor = visual.debug_bounds("agg-tab").expect("editor");
    assert!(visual.debug_bounds("results-header").unwrap().top() >= editor.bottom() - gpui::px(1.0));

    // A tab of its own: the output only (no second pipeline editor); a note in the query tab.
    pick_results_place(visual, "tab");
    let host = active_tab(&app, visual);
    assert_ne!(host, query);
    app.read_with(visual, |this, _| assert_eq!(this.results_source(host), Some(query)));
    assert!(visual.debug_bounds("agg-results").is_some(), "the output is in the Results tab");
    assert!(visual.debug_bounds("results-header").is_some());
    assert!(visual.debug_bounds("agg-header").is_none() && visual.debug_bounds("agg-tab").is_none(), "no pipeline editor there");
    activate_tab_by_click(visual, query);
    assert!(visual.debug_bounds("agg-results").is_none(), "shown in one place only");
    assert!(visual.debug_bounds("results-moved-note").is_some(), "the note");
    let editor = visual.debug_bounds("agg-tab").expect("the editor has the panel");
    assert!(editor.size.height > gpui::px(600.0), "{editor:?}");
    click_debug_button(visual, "results-moved-back");
    settle(visual);
    app.read_with(visual, |this, _| assert!(this.workspace.tab(host).is_none()));
    assert!(visual.debug_bounds("agg-results").is_some(), "brought back");

    // A window of its own.
    pick_results_place(visual, "window");
    assert_eq!(windows(visual), 2);
    assert!(visual.debug_bounds("agg-results").is_none() && visual.debug_bounds("results-moved-note").is_some());
    let handle = app.read_with(visual, |this, _| this.results_window(query)).expect("the window");
    let mut other = gpui::VisualTestContext::from_window(handle, &visual.cx);
    settle(&mut other);
    assert!(other.debug_bounds("agg-results").is_some(), "the output renders in the window");
    assert!(other.debug_bounds("agg-header").is_none(), "without a pipeline editor");
    // Closing the window brings the output back below.
    assert!(other.simulate_close());
    other.update(|window, _| window.remove_window());
    settle(visual);
    assert_eq!(windows(visual), 1);
    app.read_with(visual, |this, _| assert_eq!(this.results_place(query), ResultsPlace::Below));
    assert!(visual.debug_bounds("agg-results").is_some(), "back in the tab");
}

#[gpui::test]
fn the_toggle_results_key_hides_the_aggregate_output_and_shows_it_again(cx: &mut TestAppContext) {
    let (app, visual, query) = agg_ran_tab(cx);
    visual.simulate_keystrokes("secondary-6");
    settle(visual);
    assert!(visual.debug_bounds("agg-results").is_none(), "hidden");
    let editor = visual.debug_bounds("agg-tab").expect("editor");
    assert!(editor.size.height > gpui::px(700.0), "the pipeline editor has the panel: {editor:?}");
    app.read_with(visual, |this, _| assert!(this.results_hidden(query)));
    visual.simulate_keystrokes("secondary-6");
    settle(visual);
    assert!(visual.debug_bounds("agg-results").is_some(), "shown again");
    let editor = visual.debug_bounds("agg-tab").expect("editor");
    assert!(visual.debug_bounds("results-header").unwrap().top() >= editor.bottom() - gpui::px(1.0));
    // Before the first run there is nothing to hide, and nothing sticks: a run shows the output.
    app.update(visual, |this, cx| this.toggle_results(query, cx));
    settle(visual);
    assert!(visual.debug_bounds("agg-results").is_none());
    agg_click(visual, "agg-run");
    assert!(visual.debug_bounds("agg-results").is_some(), "a run shows the output");
}

/// The header at the widths of a real window: Run is whole and inside the pane at every one of them, what
/// does not fit moves into the "..." menu and then loses its label, and the menu does what the buttons did.
#[gpui::test]
fn the_header_keeps_run_reachable_and_folds_the_left_actions_into_a_menu_in_a_short_pane(cx: &mut TestAppContext) {
    use crate::app::aggregate::view::AggHeaderFit;
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    let mut seen = Vec::new();
    for width in [1700.0, 1300.0, 1000.0, 800.0, 700.0, 600.0] {
        visual.simulate_resize(gpui::size(gpui::px(width), gpui::px(800.0)));
        settle(visual);
        settle(visual);
        let header = visual.debug_bounds("agg-header").expect("header");
        let fit = AggHeaderFit::for_width(f32::from(header.size.width));
        seen.push(fit);
        let right = visual.debug_bounds("agg-header-right").expect("right group");
        let left = visual.debug_bounds("agg-header-left").expect("left group");
        assert!(right.right() <= header.right() + gpui::px(0.5) && right.left() >= header.left(), "the right group is inside the header at {width}: {right:?} in {header:?}");
        assert!(left.right() <= right.left() + gpui::px(0.5), "the groups do not overlap at {width}: {left:?} {right:?}");
        for selector in ["agg-preview-toggle", "agg-mode", "agg-explain", "agg-options", "agg-run", "agg-save"] {
            let bounds = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} at {width}"));
            let group = if selector == "agg-save" { left } else { right };
            assert!(
                bounds.left() >= group.left() - gpui::px(0.5) && bounds.right() <= group.right() + gpui::px(0.5),
                "{selector} is whole inside its group at {width}: {bounds:?} in {group:?}"
            );
        }
        let run = visual.debug_bounds("agg-run").unwrap();
        assert!(run.right() <= visual.update(|window, _| window.viewport_size().width), "Run is on screen at {width}");
        assert_eq!(visual.debug_bounds("agg-create-new").is_some(), fit == AggHeaderFit::Full, "Create New is a button only in the full header ({width})");
        assert_eq!(visual.debug_bounds("agg-export-data").is_some(), fit == AggHeaderFit::Full);
        assert_eq!(visual.debug_bounds("agg-more").is_some(), fit != AggHeaderFit::Full, "the menu takes them otherwise ({width})");
        let options = visual.debug_bounds("agg-options").unwrap();
        assert_eq!(options.size.width < gpui::px(48.0), fit == AggHeaderFit::Tight, "Options is an icon only in the tight header ({width}): {options:?}");
    }
    assert!(seen.contains(&AggHeaderFit::Full) && seen.contains(&AggHeaderFit::Compact) && seen.contains(&AggHeaderFit::Tight), "the widths cover the three tiers: {seen:?}");

    // At the narrowest width Run still runs...
    agg_click(visual, "agg-run");
    assert_eq!(full_calls(&agg_calls(&app, visual)).len(), 1, "Run at 600pt runs the pipeline");
    // ...and the menu does what the buttons did: Export Code copies, Create New opens a pipeline.
    agg_type_pipeline(visual, "[{ $match: { active: true } }]");
    visual.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("sentinel".into())));
    agg_click(visual, "agg-more");
    let (entry, window) = (visual.debug_bounds("agg-export-code").expect("Export Code is in the menu"), visual.update(|window, _| window.viewport_size()));
    assert!(entry.left() >= gpui::px(0.0) && entry.right() <= window.width && entry.bottom() <= window.height, "the menu is on screen: {entry:?}");
    agg_click(visual, "agg-export-code");
    let copied = visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_ne!(copied.as_deref(), Some("sentinel"), "Export Code from the menu copies the pipeline");
    assert!(visual.debug_bounds("agg-export-code").is_none(), "the menu closed");
    agg_click(visual, "agg-more");
    agg_click(visual, "agg-create-new");
    let tabs = app.read_with(visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.query_mode.is_mongo_aggregate()).count());
    assert_eq!(tabs, 2, "Create New from the menu opens a fresh pipeline");
}

#[gpui::test]
fn commented_templates_and_comments_in_the_text_preview_and_run(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    agg_type_pipeline(visual, "[{ $match: { active: true } /* only the active ones */ }, { $limit: 4 }]");
    agg_flush(visual);
    let calls = agg_calls(&app, visual);
    assert_eq!(calls.last().unwrap().pipeline, vec![bson::doc! { "$match": { "active": true } }, bson::doc! { "$limit": 4 }, bson::doc! { "$limit": 20_i64 }], "{calls:?}");
    assert!(visual.debug_bounds("agg-text-error").is_none(), "a comment is not an error");

    // Stages mode: every stage keeps its comment-carrying template and still previews.
    agg_click(visual, "agg-mode-stages");
    let first = agg_stage_ids(&app, visual)[0];
    agg_stage_menu(visual, first, "after");
    let added = agg_stage_ids(&app, visual)[1];
    let template = crate::aggregate::stage_template("$match");
    assert!(template.contains("//"));
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.stages[1].body, template);
    assert!(draft.text.contains("// field: value"), "the generated pipeline carries the comments: {}", draft.text);
    agg_flush(visual);
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        let slot = this.aggregate_ui.tab(tab).unwrap().slot(super::aggregate::SlotKey::Stage(added)).unwrap();
        assert_eq!(slot.status, super::aggregate::PreviewStatus::Ready, "the commented template previews");
    });
    agg_click(visual, "agg-run");
    let calls = agg_calls(&app, visual);
    let run = full_calls(&calls).into_iter().last().expect("a full run");
    assert!(run.payload["pipeline"].as_str().unwrap().contains("// field: value"), "the request carries the comments");
    assert_eq!(agg_grid_rows(&app, visual), 4, "Run accepts the comments");
}

// ---- the stage builder: side-by-side cards, the Switch, the menu, "+", focus mode -------------------

fn agg_resize(visual: &mut gpui::VisualTestContext, width: f32) {
    visual.simulate_resize(gpui::size(gpui::px(width), gpui::px(1000.0)));
    settle(visual);
    settle(visual);
}

#[gpui::test]
fn a_stage_card_puts_its_editor_beside_its_output_when_wide_and_stacks_them_when_narrow(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    let first = agg_stage_ids(&app, visual)[0];
    agg_resize(visual, 2000.0);
    let editor = agg_bounds(visual, format!("agg-stage-editor-pane-{first}")).expect("editor pane");
    let output = agg_bounds(visual, format!("agg-stage-pane-{first}")).expect("output pane");
    assert!(output.left() >= editor.right() - gpui::px(1.0), "side by side: {editor:?} {output:?}");
    assert!((editor.center().y - output.center().y).abs() < gpui::px(4.0), "on one row: {editor:?} {output:?}");
    let share = f32::from(editor.size.width) / f32::from(editor.size.width + output.size.width);
    assert!((0.38..0.5).contains(&share), "the editor takes about 45%: {share}");
    assert!(agg_bounds(visual, format!("agg-stage-title-{first}")).is_some(), "the output has its heading");
    let docs = agg_bounds(visual, format!("agg-stage-docs-{first}")).expect("the sample's documents");
    assert!(docs.size.height <= gpui::px(260.0), "a fixed card height, the documents scroll inside it: {docs:?}");
    assert!(visual.debug_bounds("agg-tree-row").is_some(), "documents render as cards");
    let card = agg_bounds(visual, format!("agg-stage-{first}")).unwrap();
    assert!(output.right() <= card.right() + gpui::px(0.5), "inside the card");

    agg_resize(visual, 1150.0);
    let editor = agg_bounds(visual, format!("agg-stage-editor-pane-{first}")).expect("editor pane");
    let output = agg_bounds(visual, format!("agg-stage-pane-{first}")).expect("output pane");
    assert!(output.top() >= editor.bottom() - gpui::px(1.0), "below the narrow limit the output is under the editor: {editor:?} {output:?}");
    assert!((editor.left() - output.left()).abs() < gpui::px(2.0));
    // And wide again.
    agg_resize(visual, 2000.0);
    let editor = agg_bounds(visual, format!("agg-stage-editor-pane-{first}")).unwrap();
    let output = agg_bounds(visual, format!("agg-stage-pane-{first}")).unwrap();
    assert!(output.left() >= editor.right() - gpui::px(1.0));
}

// ---- the view and the place of the stage outputs (`aggregate::stage_output`) -----------------------------

/// A window of `width` that is tall enough for every card to be on screen.
fn agg_resize_tall(visual: &mut gpui::VisualTestContext, width: f32) {
    visual.simulate_resize(gpui::size(gpui::px(width), gpui::px(2400.0)));
    settle(visual);
    settle(visual);
}

fn agg_stage_slot_texts(
    app: &gpui::Entity<AppRoot>,
    visual: &gpui::VisualTestContext,
    id: u64,
) -> (Vec<String>, Vec<Vec<Option<String>>>) {
    app.read_with(visual, |this, cx| {
        let tab = this.workspace.active_tab().unwrap().id;
        let slot = this.aggregate_ui.tab(tab).and_then(|ui| ui.slot(super::aggregate::SlotKey::Stage(id))).expect("the stage's sample");
        slot.table.as_ref().expect("the table of the sample").texts(cx)
    })
}

/// Whether the output of card `id` sits beside its editor (else it is under it).
fn agg_output_beside(visual: &mut gpui::VisualTestContext, id: u64) -> bool {
    let editor = agg_bounds(visual, format!("agg-stage-editor-pane-{id}")).expect("editor pane");
    let output = agg_bounds(visual, format!("agg-stage-pane-{id}")).expect("output pane");
    if output.left() >= editor.right() - gpui::px(1.0) {
        return true;
    }
    assert!(output.top() >= editor.bottom() - gpui::px(1.0), "under the editor: {editor:?} {output:?}");
    false
}

#[gpui::test]
fn the_stage_outputs_switch_between_list_json_and_table_in_every_card(cx: &mut TestAppContext) {
    use crate::app::aggregate::view::AggregateResultView as Shown;
    let (app, visual) = agg_stages_app(cx);
    agg_resize_tall(visual, 2000.0);
    let tab = active_tab(&app, visual);
    let ids = agg_stage_ids(&app, visual);
    let shown = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| app.read_with(visual, |this, _| this.stage_view(tab));

    // List is the first view: the documents as cards of a tree, no table, no JSON.
    assert_eq!(shown(&app, visual), Shown::List);
    for id in &ids {
        assert!(agg_bounds(visual, format!("agg-stage-view-{id}")).is_some(), "card {id} has the view switch");
        assert!(agg_bounds(visual, format!("agg-stage-table-{id}")).is_none() && agg_bounds(visual, format!("agg-stage-json-{id}")).is_none());
    }
    assert!(visual.debug_bounds("agg-tree-row").is_some());

    // Table, picked in the second card, is the view of all of them.
    agg_click(visual, &format!("agg-stage-view-table-{}", ids[1]));
    assert_eq!(shown(&app, visual), Shown::Table);
    for id in &ids {
        assert!(agg_bounds(visual, format!("agg-stage-table-{id}")).is_some(), "card {id} shows a table");
        assert!(agg_bounds(visual, format!("agg-stage-docs-{id}")).is_some());
    }
    assert!(visual.debug_bounds("agg-tree-row").is_none(), "the tree is gone");
    assert!(visual.debug_bounds("agg-stage-cell").is_some(), "the cells are drawn");
    // The cells are the sample's top-level fields: scalars as the tree shows them, a document on one line, and a
    // field a document lacks is an empty cell.
    let (columns, rows) = agg_stage_slot_texts(&app, visual, ids[0]);
    assert_eq!(rows.len(), 20);
    let column = |name: &str| columns.iter().position(|column| column == name).unwrap_or_else(|| panic!("{name} in {columns:?}"));
    assert_eq!(rows[0][column("name")].as_deref(), Some("mongo-customer-000"));
    assert_eq!(rows[0][column("_id")].as_deref(), Some("000000000000000000000001"));
    assert_eq!(rows[0][column("active")].as_deref(), Some("true"));
    assert!(rows[0][column("nested")].as_deref().is_some_and(|text| text.starts_with('{') && text.contains("owner")), "{:?}", rows[0][column("nested")]);
    assert_eq!(rows[0][column("nullable")].as_deref(), Some("null"), "a null is the word null");
    assert_eq!(rows[1][column("nullable")].as_deref(), Some("present"));

    // JSON: the sample as one read-only document in each card.
    agg_click(visual, &format!("agg-stage-view-json-{}", ids[0]));
    assert_eq!(shown(&app, visual), Shown::Json);
    for id in &ids {
        assert!(agg_bounds(visual, format!("agg-stage-json-{id}")).is_some(), "card {id} shows JSON");
        assert!(agg_bounds(visual, format!("agg-stage-table-{id}")).is_none());
    }
    app.read_with(visual, |this, cx| {
        let slot = this.aggregate_ui.tab(tab).and_then(|ui| ui.slot(super::aggregate::SlotKey::Stage(ids[0]))).unwrap();
        let text = slot.json.as_ref().expect("the JSON viewer").state.read(cx).value().to_string();
        assert!(text.contains("mongo-customer-000") && text.trim_start().starts_with('['), "{text}");
    });

    // And back to List.
    agg_click(visual, &format!("agg-stage-view-list-{}", ids[2]));
    assert_eq!(shown(&app, visual), Shown::List);
    assert!(visual.debug_bounds("agg-tree-row").is_some() && agg_bounds(visual, format!("agg-stage-json-{}", ids[0])).is_none());
}

#[test]
fn a_sample_table_has_a_column_per_field_an_empty_cell_for_a_missing_one_and_cuts_long_text() {
    use crate::app::aggregate::stage_output::SampleTable;
    let docs = crate::aggregate::PreviewDocs::from_documents(&[
        bson::doc! { "a": 1_i32, "b": "x", "long": "y".repeat(500) },
        bson::doc! { "a": 2_i64, "c": { "d": [1_i32, 2_i32] } },
    ]);
    let fields: Vec<String> = ["a", "b", "c", "long", "gone"].iter().map(|field| field.to_string()).collect();
    let (columns, rows) = SampleTable::build(&docs, &fields).texts();
    assert_eq!(columns, fields);
    assert_eq!(rows[0][0].as_deref(), Some("1"));
    assert_eq!(rows[1][0].as_deref(), Some("2"));
    assert_eq!((rows[0][1].as_deref(), rows[1][1].as_deref()), (Some("x"), None), "a missing field is an empty cell");
    assert_eq!(rows[0][2], None);
    assert!(rows[1][2].as_deref().is_some_and(|text| text.starts_with('{') && text.contains('d') && !text.contains('\n')), "{:?}", rows[1][2]);
    let long = rows[0][3].as_deref().unwrap();
    assert!(long.ends_with('…') && long.chars().count() == 161, "{}", long.chars().count());
    assert!(rows.iter().all(|row| row[4].is_none()), "no document has the field");
}

#[gpui::test]
fn focus_mode_shows_the_input_and_the_output_in_the_chosen_view_without_a_place_menu(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    agg_resize_tall(visual, 2000.0);
    let tab = active_tab(&app, visual);
    let ids = agg_stage_ids(&app, visual);
    agg_click(visual, &format!("agg-stage-view-table-{}", ids[0]));
    app.update(visual, |this, cx| this.aggregate_focus_stage(tab, Some(ids[1]), cx));
    agg_flush(visual);
    assert!(visual.debug_bounds("agg-focus").is_some());
    // The output of the focused stage and its input (the output of the stage before it) are tables.
    assert!(agg_bounds(visual, format!("agg-stage-table-{}", ids[1])).is_some(), "the output");
    assert!(agg_bounds(visual, format!("agg-focus-input-table-{}", ids[1])).is_some(), "the input");
    assert!(agg_bounds(visual, format!("agg-stage-view-{}", ids[1])).is_some(), "the output has the view switch");
    assert!(agg_bounds(visual, format!("agg-stage-view-{}", ids[0])).is_none(), "the input has none");
    assert!(agg_bounds(visual, format!("agg-stage-place-btn-{}", ids[1])).is_none(), "the focus view lays its panes out itself");
    // Its switch is the tab's: JSON here is JSON in the cards.
    agg_click(visual, &format!("agg-stage-view-json-{}", ids[1]));
    assert!(agg_bounds(visual, format!("agg-stage-json-{}", ids[1])).is_some() && agg_bounds(visual, format!("agg-focus-input-json-{}", ids[1])).is_some());
}

#[gpui::test]
fn a_table_is_filled_again_with_the_sample_that_an_edit_brings(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    agg_resize_tall(visual, 2000.0);
    let tab = active_tab(&app, visual);
    let ids = agg_stage_ids(&app, visual);
    agg_click(visual, &format!("agg-stage-view-table-{}", ids[0]));
    let (_, before) = agg_stage_slot_texts(&app, visual, ids[2]);
    assert_eq!(before.len(), 5, "$limit: 5");
    // An edit sends new previews; the table shows the sample that arrives.
    app.update(visual, |this, cx| {
        this.aggregate_draft_mut(tab).unwrap().set_stage_body(ids[2], "2");
        this.aggregate_edited(tab, cx);
    });
    agg_flush(visual);
    let (_, after) = agg_stage_slot_texts(&app, visual, ids[2]);
    assert_eq!(after.len(), 2, "$limit: 2");
    assert!(agg_bounds(visual, format!("agg-stage-table-{}", ids[2])).is_some());
}

#[gpui::test]
fn the_stage_place_menu_opens_picks_dismisses_and_reopens_on_the_choice(cx: &mut TestAppContext) {
    use crate::app::aggregate::stage_output::StagePlace as Place;
    let (app, visual) = agg_stages_app(cx);
    agg_resize_tall(visual, 2000.0);
    let tab = active_tab(&app, visual);
    let ids = agg_stage_ids(&app, visual);
    let place = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| app.read_with(visual, |this, _| this.stage_place(tab));
    let open = |visual: &mut gpui::VisualTestContext| agg_click(visual, &format!("agg-stage-place-btn-{}", ids[1]));
    let item_shown = |visual: &mut gpui::VisualTestContext, slug: &str| agg_bounds(visual, format!("agg-stage-place-{slug}")).is_some();
    let checked = |visual: &mut gpui::VisualTestContext, slug: &str| agg_bounds(visual, format!("agg-stage-place-{slug}-checked")).is_some();

    // Auto at this width: every card has its output beside its editor.
    assert_eq!(place(&app, visual), Place::Auto);
    assert!(ids.iter().all(|id| agg_output_beside(visual, *id)));

    // The menu lists the four places and marks the current one.
    open(visual);
    for slug in ["auto", "below", "right", "window"] {
        assert!(item_shown(visual, slug), "{slug} is offered");
    }
    assert!(checked(visual, "auto") && !checked(visual, "below") && !checked(visual, "right") && !checked(visual, "window"));
    // Escape dismisses it and changes nothing.
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(!item_shown(visual, "below"), "Escape closes the menu");
    assert_eq!(place(&app, visual), Place::Auto);
    // So does a click outside it.
    open(visual);
    assert!(item_shown(visual, "below"));
    let list = visual.debug_bounds("agg-stages").expect("the stage list");
    visual.simulate_click(gpui::point(list.left() + gpui::px(3.0), list.top() + gpui::px(3.0)), Default::default());
    settle(visual);
    assert!(!item_shown(visual, "below"), "a click outside closes the menu");
    assert_eq!(place(&app, visual), Place::Auto);

    // Below overrides the width rule for every card, and the menu reopens on it.
    open(visual);
    agg_click(visual, "agg-stage-place-below");
    assert_eq!(place(&app, visual), Place::Below);
    assert!(!item_shown(visual, "below"), "a pick closes the menu");
    assert!(ids.iter().all(|id| !agg_output_beside(visual, *id)), "below at 2000 wide");
    open(visual);
    assert!(checked(visual, "below") && !checked(visual, "auto"));
    visual.simulate_keystrokes("escape");
    settle(visual);

    // Right overrides it the other way: beside the editor in a narrow list.
    agg_resize_tall(visual, 1150.0);
    open(visual);
    agg_click(visual, "agg-stage-place-right");
    assert_eq!(place(&app, visual), Place::Right);
    assert!(ids.iter().all(|id| agg_output_beside(visual, *id)), "right at 1150 wide");
    let editor = agg_bounds(visual, format!("agg-stage-editor-pane-{}", ids[0])).unwrap();
    let output = agg_bounds(visual, format!("agg-stage-pane-{}", ids[0])).unwrap();
    let card = agg_bounds(visual, format!("agg-stage-{}", ids[0])).unwrap();
    assert!(editor.size.width > gpui::px(150.0) && output.size.width > gpui::px(150.0) && output.right() <= card.right() + gpui::px(0.5), "{editor:?} {output:?}");
    open(visual);
    assert!(checked(visual, "right"));
    visual.simulate_keystrokes("escape");
    settle(visual);

    // Auto is the width rule again: stacked here, beside when wide.
    open(visual);
    agg_click(visual, "agg-stage-place-auto");
    assert_eq!(place(&app, visual), Place::Auto);
    assert!(ids.iter().all(|id| !agg_output_beside(visual, *id)));
    agg_resize_tall(visual, 2000.0);
    assert!(ids.iter().all(|id| agg_output_beside(visual, *id)));
}

#[gpui::test]
fn the_stage_outputs_open_in_a_window_that_follows_the_selected_stage_and_closes_back_inline(cx: &mut TestAppContext) {
    use crate::app::aggregate::stage_output::StagePlace as Place;
    let (app, visual) = agg_stages_app(cx);
    agg_resize_tall(visual, 2000.0);
    let tab = active_tab(&app, visual);
    let ids = agg_stage_ids(&app, visual);
    let windows = |visual: &mut gpui::VisualTestContext| visual.cx.update(|cx| cx.windows().len());
    let place = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| app.read_with(visual, |this, _| this.stage_place(tab));

    // The stage the user clicks is the selected one.
    agg_click(visual, &format!("agg-stage-body-{}", ids[1]));
    app.read_with(visual, |this, _| assert_eq!(this.stage_output_target(tab), Some(ids[1])));

    agg_click(visual, &format!("agg-stage-place-btn-{}", ids[1]));
    agg_click(visual, "agg-stage-place-window");
    assert_eq!(place(&app, visual), Place::Window);
    assert_eq!(windows(visual), 2, "a window opened");
    // The cards keep their editors, say where the outputs went and mark the stage the window shows.
    for id in &ids {
        assert!(agg_bounds(visual, format!("agg-stage-pane-{id}")).is_none(), "the output left card {id}");
        assert!(agg_bounds(visual, format!("agg-stage-window-note-{id}")).is_some());
        assert!(agg_bounds(visual, format!("agg-stage-editor-pane-{id}")).is_some());
    }
    let handle = app.read_with(visual, |this, _| this.stage_output_window(tab)).expect("the window");
    let mut other = gpui::VisualTestContext::from_window(handle, &visual.cx);
    settle(&mut other);
    assert!(other.debug_bounds("agg-stage-window").is_some());
    assert!(agg_bounds(&mut other, format!("agg-stage-pane-{}", ids[1])).is_some(), "the selected stage's output");
    assert!(agg_bounds(&mut other, format!("agg-stage-pane-{}", ids[0])).is_none());
    assert!(agg_bounds(&mut other, format!("agg-stage-title-{}", ids[1])).is_some());
    assert!(other.debug_bounds("agg-tree-row").is_some(), "the documents, as a list");

    // The view switch of the window is the tab's view.
    agg_click(&mut other, &format!("agg-stage-view-table-{}", ids[1]));
    assert!(agg_bounds(&mut other, format!("agg-stage-table-{}", ids[1])).is_some(), "a table in the window");
    assert!(other.debug_bounds("agg-stage-cell").is_some());

    // Clicking another card's editor makes it the selected stage: the window follows.
    agg_click(visual, &format!("agg-stage-body-{}", ids[0]));
    settle(&mut other);
    assert!(agg_bounds(&mut other, format!("agg-stage-pane-{}", ids[0])).is_some(), "now the first stage");
    assert!(agg_bounds(&mut other, format!("agg-stage-pane-{}", ids[1])).is_none());
    assert!(agg_bounds(&mut other, format!("agg-stage-table-{}", ids[0])).is_some());
    // The button of a card does the same.
    agg_click(visual, &format!("agg-stage-window-show-{}", ids[2]));
    settle(&mut other);
    assert!(agg_bounds(&mut other, format!("agg-stage-pane-{}", ids[2])).is_some());
    // An edit selects the stage it is in.
    let body = app.read_with(visual, |this, _| this.aggregate_ui.tab(tab).unwrap().stages[&ids[1]].body.clone());
    visual.update(|window, cx| {
        use gpui::Focusable as _;
        let handle = body.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    });
    visual.simulate_input(" ");
    settle(visual);
    settle(&mut other);
    assert!(agg_bounds(&mut other, format!("agg-stage-pane-{}", ids[1])).is_some(), "the edited stage");

    // Picking Below in the window's own menu brings the outputs back into the cards and closes the window.
    agg_click(&mut other, &format!("agg-stage-place-btn-{}", ids[1]));
    // (Not `agg_click`: it settles the window afterwards, which is gone by then.)
    let item = agg_bounds(&mut other, "agg-stage-place-below").expect("the Below entry");
    other.simulate_click(item.center(), Default::default());
    settle(visual);
    assert_eq!(place(&app, visual), Place::Below);
    assert_eq!(windows(visual), 1, "the window closed");
    assert!(ids.iter().all(|id| agg_bounds(visual, format!("agg-stage-pane-{id}")).is_some()));

    // Closing the window with its close box puts the outputs back to the place they were in before it.
    agg_click(visual, &format!("agg-stage-place-btn-{}", ids[0]));
    agg_click(visual, "agg-stage-place-window");
    assert_eq!(windows(visual), 2);
    let handle = app.read_with(visual, |this, _| this.stage_output_window(tab)).expect("the window");
    let mut other = gpui::VisualTestContext::from_window(handle, &visual.cx);
    settle(&mut other);
    assert!(other.simulate_close());
    other.update(|window, _| window.remove_window());
    settle(visual);
    assert_eq!(windows(visual), 1);
    assert_eq!(place(&app, visual), Place::Below, "back where it was before the window");
    assert!(ids.iter().all(|id| agg_bounds(visual, format!("agg-stage-pane-{id}")).is_some()));
    app.read_with(visual, |this, _| assert!(this.stage_output_window(tab).is_none()));

    // Closing the tab closes the window.
    agg_click(visual, &format!("agg-stage-place-btn-{}", ids[0]));
    agg_click(visual, "agg-stage-place-window");
    assert_eq!(windows(visual), 2);
    app.update(visual, |this, cx| this.close_tab(tab, cx));
    settle(visual);
    assert_eq!(windows(visual), 1, "the window went with its tab");
}

#[gpui::test]
fn the_switch_disables_a_stage_which_dims_and_is_skipped_by_the_preview_and_by_run(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    agg_resize(visual, 2000.0);
    let ids = agg_stage_ids(&app, visual);
    agg_click(visual, &format!("agg-stage-toggle-{}", ids[1]));
    assert!(!agg_draft(&app, visual).stages[1].enabled, "the Switch turned the stage off");
    assert!(agg_bounds(visual, format!("agg-stage-title-{}", ids[1])).is_some(), "its output says the stage is disabled");
    assert!(agg_bounds(visual, format!("agg-stage-docs-{}", ids[1])).is_none(), "and shows no documents");
    let before = agg_calls(&app, visual).len();
    agg_flush(visual);
    let calls = agg_calls(&app, visual);
    assert!(calls[before..].iter().all(|call| call.pipeline.iter().all(|stage| stage.keys().next().unwrap() != "$sort")), "previews skip it");
    agg_click(visual, "agg-run");
    let calls = agg_calls(&app, visual);
    let run = full_calls(&calls).into_iter().last().expect("a run");
    assert!(run.pipeline.iter().all(|stage| stage.keys().next().unwrap() != "$sort"), "Run skips it: {:?}", run.pipeline);
    // Back on.
    agg_click(visual, &format!("agg-stage-toggle-{}", ids[1]));
    assert!(agg_draft(&app, visual).stages[1].enabled);
    agg_flush(visual);
    assert!(agg_bounds(visual, format!("agg-stage-docs-{}", ids[1])).is_some());
}

#[gpui::test]
fn the_stage_menu_adds_before_and_after_duplicates_disables_and_deletes(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    let ids = agg_stage_ids(&app, visual);
    let operators = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| -> Vec<(String, bool)> {
        agg_draft(app, visual).stages.iter().map(|stage| (stage.operator.clone(), stage.enabled)).collect()
    };
    agg_stage_menu(visual, ids[1], "before");
    assert_eq!(agg_draft(&app, visual).stages.len(), 4);
    assert_eq!(agg_draft(&app, visual).stages[1].operator, "$match", "a new stage sits in front of the one whose menu it came from");
    assert_eq!(agg_draft(&app, visual).stages[2].id, ids[1]);
    agg_stage_menu(visual, ids[1], "after");
    assert_eq!(agg_draft(&app, visual).stages[3].body, crate::aggregate::stage_template("$match"));
    assert_eq!(agg_draft(&app, visual).stages.len(), 5);
    agg_stage_menu(visual, ids[1], "duplicate");
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.stages.len(), 6);
    assert_eq!((draft.stages[3].operator.as_str(), draft.stages[3].body.as_str()), ("$sort", "{ count: -1 }"), "a copy right after, same text");
    assert_ne!(draft.stages[3].id, ids[1]);
    agg_stage_menu(visual, ids[1], "toggle");
    assert!(!agg_draft(&app, visual).stages[2].enabled, "Disable");
    agg_stage_menu(visual, ids[1], "toggle");
    assert!(agg_draft(&app, visual).stages[2].enabled, "Enable");
    let before = operators(&app, visual);
    agg_stage_menu(visual, ids[1], "delete");
    let after = operators(&app, visual);
    assert_eq!(after.len(), before.len() - 1);
    assert!(!agg_stage_ids(&app, visual).contains(&ids[1]));
    // The pipeline text follows.
    assert!(agg_draft(&app, visual).text.matches("$sort").count() == 1, "only the copy is left");
}

#[gpui::test]
fn a_plus_between_cards_and_the_add_stage_button_insert_stages(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    let ids = agg_stage_ids(&app, visual);
    assert!(agg_bounds(visual, format!("agg-stage-insert-{}", ids[0])).is_none(), "nothing above the first card");
    let first = agg_bounds(visual, format!("agg-stage-{}", ids[0])).unwrap();
    let second = agg_bounds(visual, format!("agg-stage-{}", ids[1])).unwrap();
    let gap = agg_bounds(visual, format!("agg-stage-insert-{}", ids[1])).expect("a gap between the first two cards");
    assert!(gap.top() >= first.bottom() - gpui::px(1.0) && gap.bottom() <= second.top() + gpui::px(1.0), "{first:?} {gap:?} {second:?}");
    agg_click(visual, &format!("agg-stage-insert-{}", ids[1]));
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.stages.len(), 4);
    assert_eq!(draft.stages[1].operator, "$match", "inserted between the first and second");
    assert_eq!(draft.stages[2].id, ids[1]);
    agg_click(visual, "agg-add-stage");
    let draft = agg_draft(&app, visual);
    assert_eq!(draft.stages.len(), 5);
    assert_eq!(draft.stages[4].operator, "$match", "the button adds at the end");
    assert!(draft.check().is_valid());
}

#[gpui::test]
fn focus_mode_shows_input_editor_and_output_and_walks_the_pipeline(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    agg_resize(visual, 2000.0);
    let ids = agg_stage_ids(&app, visual);
    let focus = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| {
            let tab = this.workspace.active_tab().unwrap().id;
            this.aggregate_ui.tab(tab).unwrap().focus
        })
    };
    agg_click(visual, &format!("agg-stage-focus-{}", ids[1]));
    assert_eq!(focus(&app, visual), Some(ids[1]));
    assert!(visual.debug_bounds("agg-focus").is_some());
    assert!(agg_bounds(visual, format!("agg-stage-{}", ids[0])).is_none(), "the list of cards is replaced");
    let input = agg_bounds(visual, format!("agg-focus-input-pane-{}", ids[1])).expect("input documents");
    let editor = agg_bounds(visual, format!("agg-stage-editor-pane-{}", ids[1])).expect("editor");
    let output = agg_bounds(visual, format!("agg-stage-pane-{}", ids[1])).expect("output documents");
    assert!(input.right() <= editor.left() + gpui::px(1.0) && editor.right() <= output.left() + gpui::px(1.0), "input | editor | output: {input:?} {editor:?} {output:?}");
    // The same header controls.
    for selector in [format!("agg-stage-operator-{}", ids[1]), format!("agg-stage-toggle-{}", ids[1]), format!("agg-stage-more-{}", ids[1]), format!("agg-stage-focus-{}", ids[1])] {
        assert!(agg_bounds(visual, selector.clone()).is_some(), "{selector}");
    }
    // Only the focused stage and its input are previewed.
    let before = agg_calls(&app, visual).len();
    agg_flush(visual);
    let calls = agg_calls(&app, visual);
    let stage_calls: Vec<_> = calls[before..].iter().filter_map(|call| call.payload.get("stage_index").and_then(|index| index.as_u64())).collect();
    let mut sorted = stage_calls.clone();
    sorted.sort();
    assert_eq!(sorted, vec![0, 1], "stage 2 and its input (the output of stage 1): {calls:?}");

    agg_click(visual, "agg-focus-next");
    assert_eq!(focus(&app, visual), Some(ids[2]));
    agg_click(visual, "agg-focus-prev");
    agg_click(visual, "agg-focus-prev");
    assert_eq!(focus(&app, visual), Some(ids[0]));
    // The first stage's input is the collection's own sample.
    agg_flush(visual);
    assert!(agg_bounds(visual, format!("agg-focus-input-pane-{}", ids[0])).is_some());
    let calls = agg_calls(&app, visual);
    assert!(calls.iter().rev().take(3).any(|call| call.payload["pipeline"] == "[]"), "the collection sample is asked for: {calls:?}");
    agg_click(visual, "agg-focus-prev");
    assert_eq!(focus(&app, visual), Some(ids[0]), "no stage before the first");

    // Leaving: the button, and Escape.
    agg_click(visual, "agg-focus-leave");
    assert_eq!(focus(&app, visual), None);
    assert!(agg_bounds(visual, format!("agg-stage-{}", ids[0])).is_some(), "back to the cards");
    agg_click(visual, &format!("agg-stage-focus-{}", ids[2]));
    assert_eq!(focus(&app, visual), Some(ids[2]));
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert_eq!(focus(&app, visual), None, "Escape leaves focus mode");
}

fn agg_slot_status(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, id: u64) -> (super::aggregate::PreviewStatus, usize) {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        let slot = this.aggregate_ui.tab(tab).unwrap().slot(super::aggregate::SlotKey::Stage(id)).unwrap();
        (slot.status.clone(), slot.docs.len())
    })
}

#[gpui::test]
fn a_broken_stage_hides_only_itself_and_what_comes_after_it(cx: &mut TestAppContext) {
    let (app, visual) = agg_stages_app(cx);
    agg_resize(visual, 2000.0);
    let ids = agg_stage_ids(&app, visual);
    // A fourth stage after the one that will break.
    agg_stage_menu(visual, ids[2], "after");
    let fourth = agg_stage_ids(&app, visual)[3];
    agg_flush(visual);
    let before = agg_calls(&app, visual).len();
    // The third stage is mid-typing.
    let body = agg_bounds(visual, format!("agg-stage-body-{}", ids[2])).unwrap();
    visual.simulate_click(body.center(), Default::default());
    settle(visual);
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("x y");
    settle(visual);
    agg_flush(visual);
    assert_eq!(agg_slot_status(&app, visual, ids[0]).0, super::aggregate::PreviewStatus::Ready, "stage 1 still has its output");
    assert_eq!(agg_slot_status(&app, visual, ids[1]).0, super::aggregate::PreviewStatus::Ready, "so does stage 2");
    assert_eq!(agg_slot_status(&app, visual, ids[2]).0, super::aggregate::PreviewStatus::Invalid);
    assert_eq!(agg_slot_status(&app, visual, fourth).0, super::aggregate::PreviewStatus::Invalid, "what comes after is not asked for");
    assert!(agg_slot_status(&app, visual, ids[0]).1 > 0 && agg_slot_status(&app, visual, ids[1]).1 > 0);
    // Each earlier stage was asked for with the stages up to it only: the broken one is not sent.
    let calls = agg_calls(&app, visual);
    let sent: Vec<_> = calls[before..].iter().filter_map(|call| call.payload["stage_index"].as_u64().map(|at| (at, call.payload["pipeline"].as_str().unwrap().to_string()))).collect();
    let mut at: Vec<u64> = sent.iter().map(|(at, _)| *at).collect();
    at.sort();
    assert_eq!(at, vec![0, 1], "{sent:?}");
    assert!(sent.iter().all(|(_, text)| !text.contains("$limit")), "{sent:?}");
    // The broken stage says why; the one after it says which to fix.
    let check = agg_draft(&app, visual).check();
    assert!(check.stage_error(ids[2]).is_some() && check.stage_error(fourth).is_none());
    assert!(agg_bounds(visual, format!("agg-stage-title-{}", ids[2])).is_some());
    assert_eq!(super::aggregate::view::invalid_heading(None, Some(2)), "Fix stage 3 to see this output");
    assert_eq!(super::aggregate::view::invalid_heading(Some("Line 1, col 2: x"), Some(2)), "Line 1, col 2: x");
    // Fixing it brings every output back.
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("3");
    settle(visual);
    agg_flush(visual);
    assert_eq!(agg_slot_status(&app, visual, ids[2]).0, super::aggregate::PreviewStatus::Ready);
    assert_eq!(agg_slot_status(&app, visual, fourth).0, super::aggregate::PreviewStatus::Ready);
}

#[test]
fn the_output_headings_name_the_operator_without_code_quotes() {
    let title = t!("aggregate.stage_output_title", operator = "$match", count = 20, s = "s");
    assert_eq!(title, "Output after $match stage · sample of 20 documents");
    let input = t!("aggregate.stage_input_title", operator = "$match", count = 1, s = "");
    assert_eq!(input, "Input · output of $match · sample of 1 document");
    assert!(!t!("aggregate.stage_output_loading", operator = "$match").contains('`'));
}

// ---- completion: operators and the fields of what the previous stage gives ----------------------------

#[gpui::test]
fn a_stage_editor_completes_operators_and_the_fields_the_previous_stage_gives(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    agg_type_pipeline(visual, "[{ $project: { name: 1 } }, { $match: {} }]");
    agg_click(visual, "agg-mode-stages");
    agg_flush(visual);
    let ids = agg_stage_ids(&app, visual);
    let editor_of = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, id: u64| {
        app.read_with(visual, |this, _| {
            let tab = this.workspace.active_tab().unwrap().id;
            this.aggregate_ui.tab(tab).unwrap().stages[&id].body.clone()
        })
    };
    // After the $project only what it outputs is offered as a field.
    let body = agg_bounds(visual, format!("agg-stage-body-{}", ids[1])).unwrap();
    visual.simulate_click(body.center(), Default::default());
    settle(visual);
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("{ ");
    settle(visual);
    let (open, labels, _) = menu_state(&editor_of(&app, visual, ids[1]), visual);
    assert!(open, "{labels:?}");
    assert!(labels.iter().any(|label| label == "name") && labels.iter().any(|label| label == "_id"), "the project's fields: {labels:?}");
    assert!(!labels.iter().any(|label| label == "count"), "a field the $project dropped is not offered: {labels:?}");
    assert!(labels.iter().any(|label| label == "$and"), "and the filter's operators: {labels:?}");

    // The first stage is offered the collection's own fields.
    let body = agg_bounds(visual, format!("agg-stage-body-{}", ids[0])).unwrap();
    visual.simulate_click(body.center(), Default::default());
    settle(visual);
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("{ ");
    settle(visual);
    let (open, labels, _) = menu_state(&editor_of(&app, visual, ids[0]), visual);
    assert!(open && labels.iter().any(|label| label == "count"), "the collection's fields reach the first stage: {labels:?}");
    // Query operators inside a field of a stage body.
    visual.simulate_input("count: { $");
    settle(visual);
    let (_, labels, _) = menu_state(&editor_of(&app, visual, ids[0]), visual);
    assert!(labels.iter().any(|label| label == "$gt"), "{labels:?}");
}

#[gpui::test]
fn the_text_editor_completes_the_fields_of_the_collection_from_the_first_preview(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_flush(visual);
    agg_type_pipeline(visual, "[{ $match: { ");
    let editor = app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        this.aggregate_ui.tab(tab).and_then(|ui| ui.text_editor.clone()).expect("text editor")
    });
    let (open, labels, _) = menu_state(&editor, visual);
    assert!(open, "{labels:?}");
    assert!(labels.iter().any(|label| label == "count") && labels.iter().any(|label| label == "name"), "fields of the sampled documents: {labels:?}");
    assert!(labels.iter().any(|label| label == "$and"), "and the filter operators: {labels:?}");
}

// ---- Create View ---------------------------------------------------------------------------------------

fn agg_fixture_operations(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> Vec<String> {
    app.read_with(visual, |this, _| this.scenario_ui.service.as_ref().unwrap().fixture().mongo_admin_operations().to_vec())
}

fn agg_open_create_view(visual: &mut gpui::VisualTestContext) {
    agg_open_dropdown(visual, "agg-save-dropdown");
    agg_click(visual, "agg-menu-create-view");
}

#[gpui::test]
fn create_view_asks_for_a_name_confirms_and_creates_the_view_then_refreshes_the_sidebar(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    agg_type_pipeline(visual, "[{ $match: { active: true } }, { $project: { name: 1 } }]");
    agg_open_create_view(visual);
    assert!(visual.debug_bounds("agg-view-name").is_some(), "the name is asked for");
    assert!(visual.debug_bounds("agg-view-warning").is_some(), "the dialog says it changes the database");
    assert!(agg_fixture_operations(&app, visual).is_empty(), "nothing yet");
    // An invalid name is refused and the dialog stays.
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("bad$name");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert!(agg_fixture_operations(&app, visual).is_empty());
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(visual.debug_bounds("agg-view-name").is_some(), "still asking");
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("active_names");
    visual.simulate_keystrokes("enter");
    settle(visual);
    visual.cx.executor().advance_clock(Duration::from_millis(100));
    settle(visual);
    assert_eq!(agg_fixture_operations(&app, visual), vec!["create_view".to_string()]);
    assert!(visual.debug_bounds("agg-view-name").is_none(), "the dialog closed");
    if !sidebar_labels(&app, visual).iter().any(|label| label == "active_names") {
        // The database node reloaded itself; open it if it came back closed.
        expand_sidebar_row(&app, visual, "fixture_db_0");
    }
    assert!(sidebar_labels(&app, visual).iter().any(|label| label == "active_names"), "the sidebar lists the view: {:?}", sidebar_labels(&app, visual));
    assert!(visual.debug_bounds("agg-notice").is_some(), "the header says it was created");

    // The server's refusal (a name in use) is shown as it is.
    agg_open_create_view(visual);
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("active_names");
    visual.simulate_keystrokes("enter");
    settle(visual);
    visual.cx.executor().advance_clock(Duration::from_millis(100));
    settle(visual);
    let notice = app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        this.aggregate_ui.tab(tab).unwrap().notice.clone()
    });
    assert!(notice.as_deref().is_some_and(|text| text.contains("already exists")), "{notice:?}");
    assert_eq!(agg_fixture_operations(&app, visual).len(), 1, "no second view");
}

#[gpui::test]
fn create_view_refuses_a_read_only_connection_a_pipeline_that_writes_and_a_broken_one(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    // A pipeline that writes cannot be a view.
    agg_type_pipeline(visual, "[{ $match: {} }, { $out: 'copy' }]");
    agg_open_create_view(visual);
    assert!(visual.debug_bounds("agg-view-name").is_none(), "no dialog");
    assert!(visual.debug_bounds("agg-notice").is_some(), "the reason is shown");
    // A broken pipeline.
    agg_type_pipeline(visual, "[{ $match: ");
    agg_open_create_view(visual);
    assert!(visual.debug_bounds("agg-view-name").is_none());
    // A read-only connection refuses before anything is asked.
    agg_type_pipeline(visual, "[{ $match: {} }]");
    publish_types(&app, visual, true);
    give_profile(&app, visual, crate::ui_fixture::MONGO_ID, typed(crate::settings::connection::PRODUCTION));
    agg_open_create_view(visual);
    assert!(visual.debug_bounds("agg-view-name").is_none(), "no dialog on a read-only connection");
    let notice = app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        this.aggregate_ui.tab(tab).unwrap().notice.clone()
    });
    assert!(notice.as_deref().is_some_and(|text| text.contains("read-only")), "{notice:?}");
    assert!(agg_fixture_operations(&app, visual).is_empty(), "nothing was created");
}

// ---- the views of a Run's result --------------------------------------------------------------------------

#[gpui::test]
fn a_run_result_switches_between_list_json_and_table(cx: &mut TestAppContext) {
    let (app, visual, tab) = agg_ran_tab(cx);
    assert!(visual.debug_bounds("agg-result-view").is_some());
    assert!(visual.debug_bounds("grid-body-cell-0-0").is_some(), "the table is the first view");
    let view = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| {
            let runtime = this.workspace.runtime(tab).unwrap();
            (runtime.mongo.view, runtime.mongo.document_view)
        })
    };
    use crate::mongo_result::{MongoDocumentView as Doc, MongoResultView as Res};
    assert_eq!(view(&app, visual).0, Res::Table);
    agg_click(visual, "agg-result-view-list");
    assert_eq!(view(&app, visual), (Res::Document, Doc::Tree));
    assert!(visual.debug_bounds("mongo-document-list").is_some(), "the document list");
    assert!(visual.debug_bounds("grid-body-cell-0-0").is_none(), "the table is gone");
    agg_click(visual, "agg-result-view-json");
    assert_eq!(view(&app, visual), (Res::Document, Doc::Json));
    assert!(visual.debug_bounds("mongo-document-list").is_some());
    agg_click(visual, "agg-result-view-table");
    assert_eq!(view(&app, visual).0, Res::Table);
    assert!(visual.debug_bounds("grid-body-cell-0-0").is_some(), "back to the table");
}

// ---- a MongoDB script that is one aggregate call opens in the builder ------------------------------------

#[gpui::test]
fn the_script_toolbar_offers_the_builder_only_for_one_aggregate_call_under_the_caret(cx: &mut TestAppContext) {
    let (app, visual) = script_app(cx);
    agg_wide(visual);
    assert!(visual.debug_bounds("script-open-aggregate").is_none(), "an empty script has nothing to open");
    for (text, shown) in [
        ("db.fixture_collection_00.aggregate([{ $match: { active: true } }])", true),
        ("db.getCollection(\"fixture_collection_00\").aggregate([{ $limit: 3 }]);", true),
        ("db.fixture_collection_00.find({})", false),
        ("db.a.find({});\ndb.fixture_collection_00.aggregate([{ $limit: 1 }])", true),
        ("db.fixture_collection_00.aggregate([{ $limit: 1 }]).limit(2)", false),
    ] {
        script_type(visual, text);
        agg_flush(visual);
        assert_eq!(visual.debug_bounds("script-open-aggregate").is_some(), shown, "{text}");
    }
    // Two statements: the one under the caret decides. The caret is at the end (the aggregate); move it to the find.
    script_type(visual, "db.fixture_collection_00.find({});\ndb.fixture_collection_00.aggregate([{ $limit: 1 }])");
    agg_flush(visual);
    assert!(visual.debug_bounds("script-open-aggregate").is_some());
    visual.simulate_keystrokes("up");
    agg_flush(visual);
    assert!(visual.debug_bounds("script-open-aggregate").is_none(), "the caret is in the find");
    visual.simulate_keystrokes("down");
    agg_flush(visual);
    assert!(visual.debug_bounds("script-open-aggregate").is_some(), "and back in the aggregate");
    // The same button, narrow: the icon stays, the label goes.
    let wide = visual.debug_bounds("script-open-aggregate").unwrap().size.width;
    agg_resize(visual, 760.0);
    agg_flush(visual);
    let narrow = visual.debug_bounds("script-open-aggregate").expect("still there").size.width;
    assert!(narrow < wide, "icon only when narrow: {narrow:?} < {wide:?}");
    let _ = app;
}

#[gpui::test]
fn the_script_button_opens_an_aggregate_tab_with_the_pipeline_and_its_comments(cx: &mut TestAppContext) {
    let (app, visual) = script_app(cx);
    agg_wide(visual);
    let text = "db.fixture_collection_00.aggregate([ /* the active ones */ { $match: { active: true } }, { $limit: 3 } ])";
    script_type(visual, text);
    agg_flush(visual);
    agg_click(visual, "script-open-aggregate");
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        assert_eq!(tab.query_mode, Some(QueryMode::MongoAggregate));
        assert_eq!((tab.database.as_str(), tab.collection.as_str()), ("fixture_db_0", "fixture_collection_00"));
        let draft = tab.aggregate.as_ref().unwrap();
        assert_eq!(draft.mode, crate::aggregate::EditorMode::Text);
        assert_eq!(draft.text, "[ /* the active ones */ { $match: { active: true } }, { $limit: 3 } ]");
        assert_eq!(draft.stages.len(), 2);
    });
    // The script tab is still there, unchanged.
    app.read_with(visual, |this, _| {
        assert!(this.workspace.tabs().iter().any(|tab| tab.query_mode == Some(QueryMode::MongoScript) && tab.sql == text));
    });
}

#[gpui::test]
fn save_as_pipeline_from_the_palette_writes_a_saved_pipeline(cx: &mut TestAppContext) {
    let (app, visual) = script_app(cx);
    agg_wide(visual);
    // Not offered before there is an aggregate call.
    let titles = app.update(visual, |this, _| this.palette_action_titles());
    assert!(!titles.iter().any(|title| title == "Save as Pipeline…"), "{titles:?}");
    script_type(visual, "db.fixture_collection_00.aggregate([{ $match: { active: true } }, { $limit: 3 }])");
    agg_flush(visual);
    let titles = app.update(visual, |this, _| this.palette_action_titles());
    assert!(titles.iter().any(|title| title == "Save as Pipeline…") && titles.iter().any(|title| title == "Open in Aggregation Builder"), "{titles:?}");
    visual.update(|window, cx| {
        app.update(cx, |this, cx| command_palette::StaticAction::SaveScriptAsPipeline.run(this, window, cx))
    });
    settle(visual);
    assert!(visual.debug_bounds("agg-save-name").is_some(), "the Save dialog of a pipeline");
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("From the script");
    visual.simulate_keystrokes("enter");
    settle(visual);
    visual.cx.executor().advance_clock(Duration::from_millis(50));
    settle(visual);
    let rows = saved_rows(&app, visual);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].name, "From the script");
    assert_eq!((rows[0].database.as_str(), rows[0].collection.as_str()), ("fixture_db_0", "fixture_collection_00"));
    assert!(rows[0].pipeline_json.contains("$limit"), "{}", rows[0].pipeline_json);
}

#[test]
fn the_script_editor_menu_adds_the_two_actions_only_for_an_aggregate_call() {
    let editing = assistant::Editing { cut: true, copy: true, paste: true };
    let labels = |aggregate| {
        assistant::script_menu_rows(editing, aggregate).iter().filter(|row| row.action.is_some()).map(|row| row.label.to_string()).collect::<Vec<_>>()
    };
    assert_eq!(labels(false), ["Cut", "Copy", "Paste", "Select All"]);
    assert_eq!(labels(true)[4..], ["Open in Aggregation Builder", "Save as Pipeline…"]);
    let rows = assistant::script_menu_rows(editing, true);
    assert_eq!(rows[rows.len() - 2].action.as_ref().unwrap().name(), "tablex::OpenInAggregationBuilder");
    assert_eq!(rows[rows.len() - 1].action.as_ref().unwrap().name(), "tablex::SaveScriptAsPipeline");
}

// ---- a preview failure is cleared by a later preview ------------------------------------------

fn agg_attention(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> Option<String> {
    app.read_with(visual, |this, _| this.error_log.log.latest_attention().map(|entry| entry.message.to_string()))
}

#[gpui::test]
fn a_failed_preview_stops_alerting_once_a_preview_succeeds_but_a_run_failure_stays(cx: &mut TestAppContext) {
    let (app, visual) = agg_open_tab(cx);
    app.update(visual, |this, _| {
        this.scenario_ui.service.as_mut().unwrap().fixture_mut().fail_next_aggregate("preview", "Driver session is not connected");
    });
    agg_flush(visual);
    assert_eq!(agg_attention(&app, visual).as_deref(), Some("Driver session is not connected"), "the failed preview alerts");

    // The next preview works: the alert it left is gone, its entry stays in the log.
    agg_type_pipeline(visual, "[{ $match: { active: true } }]");
    agg_flush(visual);
    assert_eq!(agg_attention(&app, visual), None, "a successful preview clears its own failure");
    assert_eq!(app.read_with(visual, |this, _| this.error_log.log.len()), 1, "the history keeps it");

    // A Run failure is not a preview's: a later preview leaves it.
    app.update(visual, |this, _| {
        this.scenario_ui.service.as_mut().unwrap().fixture_mut().fail_next_aggregate("full", "run exploded");
    });
    agg_click(visual, "agg-run");
    assert_eq!(agg_attention(&app, visual).as_deref(), Some("run exploded"));
    agg_type_pipeline(visual, "[{ $match: { active: false } }]");
    agg_flush(visual);
    assert_eq!(agg_attention(&app, visual).as_deref(), Some("run exploded"), "a preview never clears a Run failure");
}

// ---- scrolling the stage list --------------------------------------------------------------------------

/// A pipeline of three stages whose editors hold more lines than they show, in a window too short for the
/// cards: the list scrolls and so do the editors.
fn agg_long_stages_app(
    cx: &mut TestAppContext,
) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, Vec<u64>) {
    let (app, visual) = agg_stages_app(cx);
    // The scroll areas hold a gesture and bounce only while motion is not reduced (the test app reduces it).
    visual.update(|_, cx| cx.set_reduce_motion(false));
    visual.simulate_resize(gpui::size(gpui::px(1700.0), gpui::px(700.0)));
    settle(visual);
    settle(visual);
    let ids = agg_stage_ids(&app, visual);
    let fields: String = (0..400).map(|n| format!("f{n:03}: 1, ")).collect();
    let bodies: Vec<_> = app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        let ui = this.aggregate_ui.tab(tab).unwrap();
        ids.iter().map(|id| ui.stages[id].body.clone()).collect()
    });
    for body in bodies {
        visual.update(|window, cx| {
            body.update(cx, |state, cx| state.set_value(format!("{{ {fields} }}"), window, cx))
        });
    }
    agg_flush(visual);
    settle(visual);
    (app, visual, ids)
}

/// How far the editor of a stage card has scrolled down (a positive number).
fn agg_stage_editor_scrolled(
    app: &gpui::Entity<AppRoot>,
    visual: &gpui::VisualTestContext,
    stage: u64,
) -> f32 {
    app.read_with(visual, |this, cx| {
        let tab = this.workspace.active_tab().unwrap().id;
        let body = this.aggregate_ui.tab(tab).unwrap().stages[&stage].body.clone();
        -f32::from(body.read(cx).scroll_offset().y)
    })
}

/// One packet of a trackpad gesture: pixel deltas, touch phases.
fn agg_gesture_packet(
    visual: &mut gpui::VisualTestContext,
    at: gpui::Point<gpui::Pixels>,
    dy: f32,
    phase: gpui::TouchPhase,
) {
    visual.simulate_event(gpui::ScrollEvent {
        position: at,
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(dy))),
        touch_phase: phase,
        ..Default::default()
    });
    visual.update(|window, _| window.refresh());
    visual.run_until_parked();
}

/// Where the first card's top is: it moves up by what the list scrolled.
fn agg_list_top(visual: &mut gpui::VisualTestContext, first: u64) -> f32 {
    f32::from(agg_bounds(visual, format!("agg-stage-{first}")).expect("the first card").top())
}

/// A gesture that began between two cards, in the column `inner` ("body", the editors, or "docs", the outputs),
/// scrolls the list until the second card's `inner` is under the cursor, and goes on scrolling the list.
fn agg_gesture_from_the_gap_into(cx: &mut TestAppContext, inner: &str) {
    let (app, visual, ids) = agg_long_stages_app(cx);
    let first_card = agg_bounds(visual, format!("agg-stage-{}", ids[0])).expect("first card");
    let second_card = agg_bounds(visual, format!("agg-stage-{}", ids[1])).expect("second card");
    let second_inner = agg_bounds(visual, format!("agg-stage-{inner}-{}", ids[1])).expect("the second card's area");
    let start = gpui::point(second_inner.center().x, (first_card.bottom() + second_card.top()) / 2.0);
    assert!(!second_inner.contains(&start), "the gesture starts outside the area");
    let top_before = agg_list_top(visual, ids[0]);

    agg_gesture_packet(visual, start, 0.0, gpui::TouchPhase::Started);
    for _ in 0..12 {
        agg_gesture_packet(visual, start, -15.0, gpui::TouchPhase::Moved);
    }
    let scrolled = top_before - agg_list_top(visual, ids[0]);
    let second_inner = agg_bounds(visual, format!("agg-stage-{inner}-{}", ids[1])).expect("the second card's area");
    assert!(second_inner.contains(&start), "the second card's area moved under the cursor: {second_inner:?} {start:?}");
    let inner_scrolled = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        if inner == "body" {
            agg_stage_editor_scrolled(app, visual, ids[1])
        } else {
            agg_stage_output_scrolled(app, visual, ids[1])
        }
    };
    // Latching is the scroll area's bounce: where the platform has none (not macOS, iOS or Android) the area
    // does not hold the gesture and the area under the cursor takes it as it passes.
    if gpui_base::ScrollBounce::enabled_by_default() {
        assert!(scrolled > 150.0, "the list scrolled with the whole gesture: {scrolled}");
        assert_eq!(inner_scrolled(&app, visual), 0.0, "the area under the cursor did not scroll");
    } else {
        assert!(scrolled >= 60.0, "the list scrolled until an area came under the cursor: {scrolled}");
    }
    agg_gesture_packet(visual, start, 0.0, gpui::TouchPhase::Ended);
}

#[gpui::test]
fn a_scroll_gesture_that_began_on_the_stage_list_keeps_scrolling_it_under_an_editor(cx: &mut TestAppContext) {
    agg_gesture_from_the_gap_into(cx, "body");
}

#[gpui::test]
fn a_scroll_gesture_that_began_on_the_stage_list_keeps_scrolling_it_under_an_output(cx: &mut TestAppContext) {
    agg_gesture_from_the_gap_into(cx, "docs");
}

#[gpui::test]
fn a_scroll_gesture_that_begins_on_a_stage_editor_scrolls_the_editor(cx: &mut TestAppContext) {
    let (app, visual, ids) = agg_long_stages_app(cx);
    let body = agg_bounds(visual, format!("agg-stage-body-{}", ids[0])).expect("first editor");
    let at = body.center();
    let top_before = agg_list_top(visual, ids[0]);
    agg_gesture_packet(visual, at, 0.0, gpui::TouchPhase::Started);
    for _ in 0..4 {
        agg_gesture_packet(visual, at, -15.0, gpui::TouchPhase::Moved);
    }
    agg_gesture_packet(visual, at, 0.0, gpui::TouchPhase::Ended);
    assert!(agg_stage_editor_scrolled(&app, visual, ids[0]) > 30.0, "the editor scrolled");
    assert_eq!(agg_list_top(visual, ids[0]), top_before, "the list stayed");
}

/// How far the List view of a stage card's output has scrolled down.
fn agg_stage_output_scrolled(
    app: &gpui::Entity<AppRoot>,
    visual: &gpui::VisualTestContext,
    stage: u64,
) -> f32 {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap().id;
        let slot = this.aggregate_ui.tab(tab).unwrap().slot(super::aggregate::SlotKey::Stage(stage)).unwrap();
        -f32::from(slot.list_scroll.0.borrow().base_handle.offset().y)
    })
}

#[gpui::test]
fn a_scroll_gesture_over_a_stage_output_scrolls_the_output_and_not_the_list(cx: &mut TestAppContext) {
    let (app, visual, ids) = agg_long_stages_app(cx);
    let docs = agg_bounds(visual, format!("agg-stage-docs-{}", ids[0])).expect("the sample's documents");
    let at = docs.center();
    let top_before = agg_list_top(visual, ids[0]);
    agg_gesture_packet(visual, at, 0.0, gpui::TouchPhase::Started);
    for _ in 0..4 {
        agg_gesture_packet(visual, at, -15.0, gpui::TouchPhase::Moved);
    }
    agg_gesture_packet(visual, at, 0.0, gpui::TouchPhase::Ended);
    assert!(agg_stage_output_scrolled(&app, visual, ids[0]) > 30.0, "the output scrolled");
    assert_eq!(agg_list_top(visual, ids[0]), top_before, "the list stayed");
    // A mouse wheel (lines) too.
    visual.simulate_event(gpui::ScrollEvent {
        position: at,
        delta: gpui::ScrollDelta::Lines(gpui::point(0.0, -3.0)),
        ..Default::default()
    });
    visual.update(|window, _| window.refresh());
    visual.run_until_parked();
    assert!(agg_stage_output_scrolled(&app, visual, ids[0]) > 60.0, "the wheel scrolled the output on");
    assert_eq!(agg_list_top(visual, ids[0]), top_before, "the list stayed");
}
