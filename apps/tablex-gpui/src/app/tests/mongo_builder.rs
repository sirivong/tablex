// The MongoDB query builder driven the way a person drives it: the funnel, the real field picker, the operator menu, the buttons that
// add groups and rules, the Skip and Limit boxes, Apply, Copy and Open in Script. The model's own tests are in `mongo_builder_tests`.

mod mongo_builder_ui {
    use super::*;

    use crate::mongo_query::{MongoFieldCatalog, MongoSchemaState, MongoWindow};
    use crate::mongo_result::MongoFilterMode;

    /// A find tab (the scenario's) whose sample of the collection is `shop`'s orders: the fields and the types the builder offers.
    fn builder_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, u64) {
        let (app, visual) = context_test_app(cx, "mongo-grid", "populated");
        visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(1000.0)));
        settle(visual);
        let tab_id = app.update(visual, |this, cx| {
            let tab_id = this.workspace.active_tab().unwrap().id;
            let mut sampler = crate::mongo_sample::Sampler::new();
            sampler.add(&bson::doc! {
                "_id": bson::oid::ObjectId::new(), "status": "paid", "total": 120.5, "tags": ["new", "gift"],
                "customer": { "name": "Ada", "country": "VN" },
                "items": [ { "sku": "A-1", "qty": 2 }, { "sku": "B-7", "qty": 1 } ],
            });
            let runtime = this.workspace.runtime_mut(tab_id).unwrap();
            runtime.mongo.schema = MongoSchemaState::Ready(std::sync::Arc::new(MongoFieldCatalog::from_sample(&sampler.finish())));
            cx.notify();
            tab_id
        });
        settle(visual);
        (app, visual, tab_id)
    }

    fn builder_state<R>(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64, read: impl FnOnce(&crate::mongo_result::MongoResultState) -> R) -> R {
        app.read_with(visual, |this, _| read(&this.workspace.runtime(tab_id).unwrap().mongo))
    }

    /// The bounds of `selector` (the ids of rows are made at run time: the selectors live for the rest of the test run).
    fn bounds(visual: &mut gpui::VisualTestContext, selector: &str) -> Option<gpui::Bounds<gpui::Pixels>> {
        visual.debug_bounds(Box::leak(selector.to_owned().into_boxed_str()))
    }

    fn click_selector(visual: &mut gpui::VisualTestContext, selector: &str) {
        click_debug(visual, Box::leak(selector.to_owned().into_boxed_str()));
    }

    fn open_builder(visual: &mut gpui::VisualTestContext) {
        click_debug(visual, "mongo-filter-label");
        assert!(visual.debug_bounds("mongo-filter-panel").is_some(), "the funnel opens the builder");
    }

    /// Picks `name` in the field picker of row `id`: opens the list, types, takes the first match.
    fn pick_field(visual: &mut gpui::VisualTestContext, id: u64, typed: &str) {
        let control = bounds(visual, &format!("mongo-filter-field-control-{id}")).unwrap_or_else(|| panic!("the field control of row {id}"));
        visual.simulate_click(control.center(), Default::default());
        settle(visual);
        visual.simulate_input(typed);
        settle(visual);
        visual.simulate_keystrokes("enter");
        settle(visual);
    }

    /// Types `text` into the box `selector` (a click first, as a person does).
    fn type_into(visual: &mut gpui::VisualTestContext, selector: &str, text: &str) {
        let control = bounds(visual, selector).unwrap_or_else(|| panic!("{selector} is on screen"));
        visual.simulate_click(control.center(), Default::default());
        settle(visual);
        visual.simulate_input(text);
        settle(visual);
    }

    /// Opens the menu of `selector`'s button and clicks its `index`-th item (28 pt rows, the first 45 pt under the button's top).
    fn choose_menu_item(visual: &mut gpui::VisualTestContext, selector: &str, index: usize) {
        let button = bounds(visual, selector).unwrap_or_else(|| panic!("{selector} is on screen"));
        visual.simulate_click(button.center(), Default::default());
        settle(visual);
        visual.simulate_click(gpui::point(button.left() + px(48.0), button.top() + px(45.0 + index as f32 * 28.0)), Default::default());
        settle(visual);
    }

    #[gpui::test]
    fn an_or_group_a_list_rule_and_apply_send_the_filter_the_builder_describes(cx: &mut TestAppContext) {
        let (app, visual, tab_id) = builder_app(cx);
        open_builder(visual);
        let rule = builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[0].id);
        assert_eq!(rule, 1);

        // A number field offers the operators that fit it: with Regex and Contains left out, "Is one of" is the 7th, not the 12th.
        pick_field(visual, 1, "total");
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[0].field.clone()), "total");
        assert_eq!(
            app.read_with(visual, |this, _| this.mongo_modes_for(tab_id, "", "total", MongoFilterMode::Equals)),
            [
                MongoFilterMode::Equals,
                MongoFilterMode::NotEquals,
                MongoFilterMode::GreaterThan,
                MongoFilterMode::GreaterThanOrEqual,
                MongoFilterMode::LessThan,
                MongoFilterMode::LessThanOrEqual,
                MongoFilterMode::In,
                MongoFilterMode::NotIn,
                MongoFilterMode::Exists,
                MongoFilterMode::NotExists,
                MongoFilterMode::IsNull,
                MongoFilterMode::IsNotNull,
            ]
        );
        choose_menu_item(visual, "mongo-filter-mode-control-1", 6);
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[0].mode), MongoFilterMode::In);
        assert!(visual.debug_bounds("mongo-filter-panel").is_some(), "choosing keeps the builder open");
        // The list is a value of the rule: typed as a list.
        type_into(visual, "mongo-filter-value-control-1", "10, 20.5, 30");
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[0].value.clone()), "10, 20.5, 30");

        // An "any of" group with two rules.
        click_debug(visual, "mongo-filter-add-group-0");
        let (group, first) = builder_state(&app, visual, tab_id, |mongo| {
            assert_eq!(mongo.filter_rules.len(), 2);
            let group = &mongo.filter_rules[1];
            assert_eq!(group.mode, MongoFilterMode::AnyOf, "a new group is an OR");
            assert_eq!(group.children.len(), 1, "it starts with a rule");
            (group.id, group.children[0].id)
        });
        assert!(bounds(visual, &format!("mongo-filter-group-{group}")).is_some());
        pick_field(visual, first, "status");
        type_into(visual, &format!("mongo-filter-value-control-{first}"), "paid");
        click_selector(visual, &format!("mongo-filter-add-rule-{group}"));
        let second = builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[1].children[1].id);
        pick_field(visual, second, "tags");
        type_into(visual, &format!("mongo-filter-value-control-{second}"), "gift");

        // The all-of / any-of switch of the group: to "all of" and back (the model, then the filter, follow).
        choose_menu_item(visual, &format!("mongo-filter-group-switch-{group}"), 0);
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[1].mode), MongoFilterMode::AllOf);
        choose_menu_item(visual, &format!("mongo-filter-group-switch-{group}"), 1);
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[1].mode), MongoFilterMode::AnyOf);

        // The preview is the find these rules make.
        let preview = app.read_with(visual, |this, _| this.mongo_builder_preview(tab_id)).expect("a preview");
        assert!(
            preview.contains(r#"{ "total": { "$in": [ 10, 20.5, 30 ] }, "$or": [ { "status": "paid" }, { "tags": "gift" } ] }"#),
            "{preview}"
        );

        // Apply runs it: the request the grid sends carries the filter, typed.
        click_debug(visual, "mongo-filter-apply");
        let (filter, sort, project) = builder_state(&app, visual, tab_id, |mongo| {
            assert!(!mongo.filter_open, "Apply closes the builder");
            mongo.find_texts()
        });
        let expected = serde_json::json!({
            "total": {"$in": [{"$numberInt": "10"}, {"$numberDouble": "20.5"}, {"$numberInt": "30"}]},
            "$or": [{"status": "paid"}, {"tags": "gift"}],
        });
        assert_eq!(serde_json::from_str::<serde_json::Value>(&filter).unwrap(), expected);
        let request = crate::app::results::mongo::query::mongo_request(
            engine_driver_api::OperationId(1),
            "shop",
            "orders",
            0,
            100,
            &filter,
            &sort,
            &project,
            None,
        );
        assert_eq!(request.kind, "mongo_find");
        assert_eq!(serde_json::from_str::<serde_json::Value>(request.payload["filter"].as_str().unwrap()).unwrap(), expected);
        // The FILTER bar shows the same filter in the shell's syntax.
        let bar = builder_state(&app, visual, tab_id, |mongo| mongo.filter.clone());
        assert!(bar.contains("$in") && bar.contains("20.5"), "{bar}");
    }

    #[gpui::test]
    fn the_fields_the_sort_and_the_window_apply_to_the_server_request(cx: &mut TestAppContext) {
        fields_sort_and_window(cx, None);
    }

    #[gpui::test]
    fn the_fields_the_sort_and_the_window_apply_to_the_server_request_with_the_bars_always_shown(cx: &mut TestAppContext) {
        fields_sort_and_window(cx, Some(gpui_component::scroll::ScrollbarMode::Always));
    }

    fn fields_sort_and_window(cx: &mut TestAppContext, bars: Option<gpui_component::scroll::ScrollbarMode>) {
        let (app, visual, tab_id) = builder_app(cx);
        if let Some(mode) = bars {
            set_scrollbar_mode(visual, mode);
        }
        open_builder(visual);
        // The rule the builder opens with has no value yet: it goes (the last rule can).
        click_selector(visual, "mongo-filter-remove-1");
        assert!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules.is_empty()));
        // Fields: show `status` and `customer.name`, without `_id`.
        click_debug(visual, "mongo-projection-add");
        let field = builder_state(&app, visual, tab_id, |mongo| mongo.projection.fields[0].id);
        pick_field(visual, field, "status");
        click_debug(visual, "mongo-projection-add");
        let second = builder_state(&app, visual, tab_id, |mongo| mongo.projection.fields[1].id);
        pick_field(visual, second, "customer.na");
        click_debug(visual, "mongo-projection-id");
        assert!(!builder_state(&app, visual, tab_id, |mongo| mongo.projection.show_id), "the _id box is a toggle");
        // Sort: total, newest first; then customer.name.
        click_debug(visual, "mongo-sort-add");
        let key = builder_state(&app, visual, tab_id, |mongo| mongo.sort_keys[0].id);
        pick_field(visual, key, "total");
        choose_menu_item(visual, &format!("mongo-sort-direction-{key}"), 1);
        assert!(builder_state(&app, visual, tab_id, |mongo| mongo.sort_keys[0].descending));
        click_debug(visual, "mongo-sort-add");
        let key2 = builder_state(&app, visual, tab_id, |mongo| mongo.sort_keys[1].id);
        pick_field(visual, key2, "customer.name");
        // Skip and Limit.
        type_into(visual, "mongo-builder-skip", "5");
        type_into(visual, "mongo-builder-limit", "20");
        let preview = app.read_with(visual, |this, _| this.mongo_builder_preview(tab_id)).expect("a preview");
        assert!(
            preview.ends_with(r#".find({}, { "status": 1, "customer.name": 1, "_id": 0 }).sort({ "total": -1, "customer.name": 1 }).skip(5).limit(20)"#),
            "{preview}"
        );

        click_debug(visual, "mongo-filter-apply");
        let (filter, sort, project, window) = builder_state(&app, visual, tab_id, |mongo| {
            let (filter, sort, project) = mongo.find_texts();
            (filter, sort, project, mongo.window)
        });
        assert_eq!(sort, r#"{ "total": -1, "customer.name": 1 }"#);
        assert_eq!(project, r#"{ "status": 1, "customer.name": 1, "_id": 0 }"#);
        assert_eq!(window, MongoWindow { skip: 5, limit: Some(20) });
        // The pages ask the server for them: the first starts after the skipped, the last stops at the limit.
        use crate::app::results::mongo::query::{find_page, mongo_request};
        assert_eq!(find_page(window, 0, 100), (5, 20));
        assert_eq!(find_page(window, 0, 8), (5, 8));
        assert_eq!(find_page(window, 8, 8), (13, 8));
        assert_eq!(find_page(window, 16, 8), (21, 4), "the third page holds what the limit leaves");
        let (offset, limit) = find_page(window, 0, 100);
        let request = mongo_request(engine_driver_api::OperationId(1), "shop", "orders", offset, limit, &filter, &sort, &project, None);
        assert_eq!((request.offset, request.limit), (5, 20));
        assert_eq!(request.payload["sort"], r#"{ "total": -1, "customer.name": 1 }"#);
        assert_eq!(request.payload["project"], r#"{ "status": 1, "customer.name": 1, "_id": 0 }"#);
        // A skip that is not a number is said and nothing runs.
        open_builder(visual);
        let blank = builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[0].id);
        click_selector(visual, &format!("mongo-filter-remove-{blank}"));
        type_into(visual, "mongo-builder-skip", "many");
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.skip_text.clone()), "5many");
        click_debug(visual, "mongo-filter-apply");
        assert!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_error.clone()).is_some_and(|error| error.contains("Skip")));
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.window), window, "what ran stays");
    }

    #[gpui::test]
    fn an_array_match_has_rules_of_its_own_with_the_fields_of_the_elements(cx: &mut TestAppContext) {
        let (app, visual, tab_id) = builder_app(cx);
        open_builder(visual);
        pick_field(visual, 1, "items");
        // "Array element matches" is on the menu of an array only.
        let modes = app.read_with(visual, |this, _| this.mongo_modes_for(tab_id, "", "items", MongoFilterMode::Equals));
        assert!(modes.contains(&MongoFilterMode::ElemMatch) && modes.contains(&MongoFilterMode::ArraySize));
        assert!(!modes.contains(&MongoFilterMode::Regex) && !modes.contains(&MongoFilterMode::GreaterThan));
        let at = modes.iter().position(|mode| *mode == MongoFilterMode::ElemMatch).unwrap();
        choose_menu_item(visual, "mongo-filter-mode-control-1", at);
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[0].mode), MongoFilterMode::ElemMatch);
        assert!(visual.debug_bounds("mongo-filter-elem-match-1").is_some(), "the match shows its own rules");

        click_debug(visual, "mongo-filter-add-rule-1");
        let child = builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[0].children[0].id);
        // The picker of the element's rule lists the elements' fields, not the collection's.
        let names: Vec<String> = app.read_with(visual, |this, _| this.mongo_field_choices(tab_id, "items").into_iter().map(|(name, _)| name).collect());
        assert_eq!(names, ["sku", "qty"]);
        pick_field(visual, child, "sku");
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[0].children[0].field.clone()), "sku");
        type_into(visual, &format!("mongo-filter-value-control-{child}"), "A-1");
        click_debug(visual, "mongo-filter-apply");
        let filter = builder_state(&app, visual, tab_id, |mongo| mongo.find_texts().0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&filter).unwrap(),
            serde_json::json!({"items": {"$elemMatch": {"sku": "A-1"}}})
        );
    }

    #[gpui::test]
    fn the_builder_nests_groups_three_levels_and_removes_what_it_holds(cx: &mut TestAppContext) {
        nest_and_remove_groups(cx, None);
    }

    #[gpui::test]
    fn the_builder_nests_groups_three_levels_and_removes_what_it_holds_with_the_bars_always_shown(cx: &mut TestAppContext) {
        nest_and_remove_groups(cx, Some(gpui_component::scroll::ScrollbarMode::Always));
    }

    fn nest_and_remove_groups(cx: &mut TestAppContext, bars: Option<gpui_component::scroll::ScrollbarMode>) {
        let (app, visual, tab_id) = builder_app(cx);
        if let Some(mode) = bars {
            set_scrollbar_mode(visual, mode);
        }
        open_builder(visual);
        click_debug(visual, "mongo-filter-add-group-0");
        let outer = builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[1].id);
        click_selector(visual, &format!("mongo-filter-add-group-{outer}"));
        let inner = builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[1].children[1].id);
        assert!(bounds(visual, &format!("mongo-filter-group-{inner}")).is_some(), "a group in a group");
        assert!(bounds(visual, &format!("mongo-filter-add-group-{inner}")).is_none(), "the third level has no more groups");
        // Switch the root to "any of".
        choose_menu_item(visual, "mongo-filter-group-switch-0", 1);
        assert!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_any));
        // Removing the outer group takes the inner one and their editors with it.
        let child = builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules[1].children[0].id);
        assert!(app.read_with(visual, |this, _| this.mongo_ui.filter_field_picks.contains_key(&(tab_id, child))));
        click_selector(visual, &format!("mongo-filter-remove-group-{outer}"));
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules.len()), 1);
        assert!(!app.read_with(visual, |this, _| this.mongo_ui.filter_field_picks.contains_key(&(tab_id, child))));
        assert!(bounds(visual, &format!("mongo-filter-group-{inner}")).is_none());
    }

    #[gpui::test]
    fn a_bar_that_shows_under_the_pointer_leaves_the_remove_button_its_click(cx: &mut TestAppContext) {
        let (app, visual, tab_id) = builder_app(cx);
        // What Windows with auto-hiding bars does, and Linux, and a Mac set to always show them or with a mouse.
        set_scrollbar_mode(visual, gpui_component::scroll::ScrollbarMode::Hover);
        visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(600.0)));
        settle(visual);
        open_builder(visual);
        for _ in 0..3 {
            click_debug(visual, "mongo-filter-add-group-0");
        }
        let preview = bounds(visual, "mongo-builder-preview").expect("the preview");
        let footer = bounds(visual, "mongo-filter-footer").expect("the footer");
        assert!(preview.bottom() > footer.top(), "the sections overflow: {preview:?} {footer:?}");
        let rules = builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules.len());
        click_right_edge(visual, "mongo-filter-remove-1");
        assert_eq!(builder_state(&app, visual, tab_id, |mongo| mongo.filter_rules.len()), rules - 1);
    }

    #[gpui::test]
    fn copy_puts_the_find_on_the_clipboard_and_open_in_script_opens_it_in_a_script_tab(cx: &mut TestAppContext) {
        let (app, visual, tab_id) = builder_app(cx);
        open_builder(visual);
        pick_field(visual, 1, "status");
        type_into(visual, "mongo-filter-value-control-1", "paid");
        let (collection, preview) = app.read_with(visual, |this, _| (this.workspace.tab(tab_id).unwrap().collection.clone(), this.mongo_builder_preview(tab_id).unwrap()));
        // The bars' own SORT (the default one) stays in it.
        assert_eq!(preview, format!(r#"db.{collection}.find({{ "status": "paid" }}).sort({{"_id":1}})"#));

        click_debug(visual, "mongo-builder-copy");
        assert_eq!(visual.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(preview.as_str()));

        click_debug(visual, "mongo-builder-open-script");
        app.read_with(visual, |this, _| {
            let script = this.workspace.active_tab().unwrap();
            assert!(script.query_mode.is_mongo_script(), "a script tab is now the active one");
            assert_ne!(script.id, tab_id);
            assert_eq!(script.sql, preview);
            assert_eq!(script.collection, collection);
            assert!(!this.workspace.runtime(tab_id).unwrap().mongo.filter_open, "the builder is closed behind it");
        });
        // The script is a find the script parser reads back as the same rule.
        let plan = crate::mongo_script::classify(&preview);
        assert!(matches!(plan, crate::mongo_script::ScriptKind::Read(_)), "{plan:?}");
    }

    #[gpui::test]
    fn the_find_tab_keeps_its_query_through_a_session_and_a_reopened_tab(cx: &mut TestAppContext) {
        let (app, visual, tab_id) = builder_app(cx);
        open_builder(visual);
        pick_field(visual, 1, "status");
        type_into(visual, "mongo-filter-value-control-1", "paid");
        click_debug(visual, "mongo-sort-add");
        let key = builder_state(&app, visual, tab_id, |mongo| mongo.sort_keys[0].id);
        pick_field(visual, key, "total");
        type_into(visual, "mongo-builder-limit", "7");
        click_debug(visual, "mongo-filter-apply");
        let before = builder_state(&app, visual, tab_id, |mongo| {
            (mongo.filter.clone(), mongo.sort.clone(), mongo.project.clone(), mongo.window, mongo.filter_rules.clone(), mongo.sort_keys.clone())
        });

        // The session: written, read, restored into a new workspace.
        let session = app.read_with(visual, |this, _| this.workspace.snapshot());
        let bytes = crate::gpui_session::encode(&session).unwrap();
        let session: crate::gpui_session::GpuiSession = serde_json::from_slice(&bytes).unwrap();
        let mut restored = crate::workspace::WorkspaceState::new();
        restored.restore_snapshot(&session, |_| true);
        let at = restored.tabs().iter().find(|tab| tab.query_mode.is_mongo_find()).expect("the find tab is restored").id;
        let mongo = &restored.runtime(at).unwrap().mongo;
        assert_eq!(
            (mongo.filter.clone(), mongo.sort.clone(), mongo.project.clone(), mongo.window, mongo.filter_rules.clone(), mongo.sort_keys.clone()),
            before
        );
        assert_eq!((mongo.limit_text.as_str(), mongo.sort_keys.len()), ("7", 1));
        assert_eq!(mongo.window.limit, Some(7));

        // Reopen Closed Tab: the same.
        let saved = app.read_with(visual, |this, _| this.workspace.closed_snapshot(tab_id)).expect("a snapshot");
        let mut workspace = crate::workspace::WorkspaceState::new();
        let reopened = workspace.reopen_tab(&saved).expect("reopened");
        assert_eq!(workspace.runtime(reopened).unwrap().mongo.filter_rules, before.4);
        assert_eq!(workspace.runtime(reopened).unwrap().mongo.window, before.3);
    }


    /// A find tab with the builder open in a short window, `rules` rules deep with long values: the sections of the
    /// panel scroll, and the query preview in them has more text than its box shows.
    fn long_builder(cx: &mut TestAppContext, rules: usize) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
        let (app, visual, tab_id) = builder_app(cx);
        // The scroll areas hold a gesture and bounce only while motion is not reduced (the test app reduces it).
        visual.update(|_, cx| cx.set_reduce_motion(false));
        visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(600.0)));
        app.update(visual, |this, cx| {
            let mongo = &mut this.workspace.runtime_mut(tab_id).unwrap().mongo;
            for n in 0..rules {
                let id = mongo.add_filter_rule("status");
                mongo.filter_rule_mut(id).expect("the rule").value = format!("a-long-value-{n:03}-{}", "x".repeat(40));
            }
            cx.notify();
        });
        settle(visual);
        open_builder(visual);
        (app, visual)
    }

    fn builder_packet(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>, dy: f32, phase: gpui::TouchPhase) {
        visual.simulate_event(gpui::ScrollEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(dy))),
            touch_phase: phase,
            ..Default::default()
        });
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
    }

    /// The top of the sections' content (it moves up by what they scrolled) and how far the query preview's own text
    /// has scrolled inside its box.
    fn builder_scrolled(visual: &mut gpui::VisualTestContext) -> (f32, f32) {
        let preview = f32::from(bounds(visual, "mongo-builder-preview").expect("the preview").top());
        let text = f32::from(bounds(visual, "mongo-builder-query-command").expect("the preview text").top());
        (preview, text - preview)
    }

    /// Just above the Apply row, where the sections end.
    fn above_the_footer(visual: &mut gpui::VisualTestContext) -> gpui::Point<gpui::Pixels> {
        let apply = bounds(visual, "mongo-filter-apply").expect("Apply");
        gpui::point(apply.left() - gpui::px(200.0), apply.top() - gpui::px(25.0))
    }

    #[gpui::test]
    fn a_gesture_that_began_on_the_sections_keeps_scrolling_them_under_the_query_preview(cx: &mut TestAppContext) {
        let (_app, visual) = long_builder(cx, 12);
        let start = above_the_footer(visual);
        assert!(bounds(visual, "mongo-builder-preview").unwrap().top() > start.y, "the preview starts below the cursor");
        let (preview_before, inside_before) = builder_scrolled(visual);
        builder_packet(visual, start, 0.0, gpui::TouchPhase::Started);
        // Until the preview has come well under the cursor.
        let mut packets = 0;
        while bounds(visual, "mongo-builder-preview").unwrap().top() + gpui::px(80.0) > start.y && packets < 60 {
            builder_packet(visual, start, -15.0, gpui::TouchPhase::Moved);
            packets += 1;
        }
        let under = bounds(visual, "mongo-builder-query-command").expect("the preview text");
        assert!(under.top() < start.y && start.y < under.bottom(), "the preview came under the cursor: {under:?} {start:?}");
        for _ in 0..6 {
            builder_packet(visual, start, -15.0, gpui::TouchPhase::Moved);
        }
        let (preview, inside) = builder_scrolled(visual);
        let scrolled = preview_before - preview;
        // The sections bounce on every platform, so they hold the gesture everywhere.
        assert!(scrolled > 100.0, "the sections scrolled with the whole gesture: {scrolled}");
        assert_eq!(inside, inside_before, "the preview text did not scroll");
        builder_packet(visual, start, 0.0, gpui::TouchPhase::Ended);
    }

    #[gpui::test]
    fn a_gesture_that_begins_on_the_query_preview_scrolls_it_and_not_the_sections(cx: &mut TestAppContext) {
        let (_app, visual) = long_builder(cx, 12);
        // Bring the top of the preview into view, with room left to scroll the sections.
        let (footer, clear) = (above_the_footer(visual), bounds(visual, "mongo-filter-clear").expect("Clear"));
        // From the top of the sections, which the preview never reaches.
        let above = gpui::point(footer.x, clear.bottom() + gpui::px(30.0));
        builder_packet(visual, above, 0.0, gpui::TouchPhase::Started);
        let mut packets = 0;
        while bounds(visual, "mongo-builder-preview").unwrap().top() + gpui::px(70.0) > footer.y && packets < 60 {
            builder_packet(visual, above, -15.0, gpui::TouchPhase::Moved);
            packets += 1;
        }
        builder_packet(visual, above, 0.0, gpui::TouchPhase::Ended);
        assert_eq!(builder_scrolled(visual).1, 33.0, "the preview text is still at its top");
        // A pause between gestures, longer than the area holds one.
        visual.executor().advance_clock(std::time::Duration::from_millis(400));
        let (preview_before, inside_before) = builder_scrolled(visual);
        let text = bounds(visual, "mongo-builder-query-command").unwrap();
        let at = gpui::point(text.center().x, text.top() + gpui::px(20.0));
        assert!(at.y < footer.y, "that part of the preview is in view");
        builder_packet(visual, at, 0.0, gpui::TouchPhase::Started);
        for _ in 0..4 {
            builder_packet(visual, at, -15.0, gpui::TouchPhase::Moved);
        }
        builder_packet(visual, at, 0.0, gpui::TouchPhase::Ended);
        let (preview, inside) = builder_scrolled(visual);
        assert!(inside_before - inside > 30.0, "the preview text scrolled: {inside_before} -> {inside}");
        assert_eq!(preview, preview_before, "the sections stayed");
    }
}
