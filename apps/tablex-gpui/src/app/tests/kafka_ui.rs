// What a Kafka connection changes in the window: how its tabs are named, what its editor says it is, and the row controls its results
// do not have (a message is appended and read, never changed).

/// The fixture's SQL connection made a Kafka one, as the tabs on it see it.
fn make_fixture_kafka(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    app.update(visual, |this, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = ConnectionKind::Kafka;
        cx.notify();
    });
    settle(visual);
}

#[gpui::test]
fn a_kafka_table_tab_is_named_by_its_topic_alone_and_other_kinds_keep_their_namespace(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_header_app(cx);
    app.update(visual, |this, _| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.database = "cluster".into();
        target.schema = Some("topics".into());
        target.collection = "orders".into();
        target.title = "orders".into();
    });
    let label = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| {
            let tab = this.workspace.tab(tab).unwrap();
            (this.tab_label_of(tab, false), this.window_title().to_string())
        })
    };
    // A SQL connection: the table, its database and schema.
    let (name, window) = label(&app, visual);
    assert_eq!(name, "orders@cluster.topics");
    assert!(window.contains("orders@cluster.topics"), "{window}");
    // A Kafka one: the topic, and the connection after it in the window's title.
    make_fixture_kafka(&app, visual);
    let (name, window) = label(&app, visual);
    assert_eq!(name, "orders");
    assert!(window.contains(" - orders") && !window.contains('@'), "{window}");
    // A consumer group of the same name says it is one, and a broker is `broker 1`: no two tabs of a cluster read alike.
    let titled = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, schema: &str, object: &str, compact: bool| {
        app.update(visual, |this, _| {
            let target = this.workspace.tab_mut(tab).unwrap();
            target.schema = Some(schema.into());
            target.collection = object.into();
            target.title = object.into();
        });
        app.read_with(visual, |this, _| this.tab_label_of(this.workspace.tab(tab).unwrap(), compact))
    };
    for compact in [false, true] {
        assert_eq!(titled(&app, visual, "topics", "orders", compact), "orders");
        assert_eq!(titled(&app, visual, "groups", "orders", compact), "orders \u{b7} group");
        assert_eq!(titled(&app, visual, "brokers", "1", compact), "broker 1");
    }
    assert!(app.read_with(visual, |this, _| this.window_title().contains("broker 1")));
}

#[gpui::test]
fn the_editor_of_a_kafka_tab_is_a_kafka_console_and_says_its_language_is_kafka(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_header_app(cx);
    let words = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| (this.editor_title_of(tab, false).to_string(), this.editor_language_of(tab).label()))
    };
    assert_eq!(words(&app, visual), ("SQL Editor".to_owned(), "SQL".to_owned()));
    make_fixture_kafka(&app, visual);
    assert_eq!(words(&app, visual), ("Kafka Console".to_owned(), "Kafka".to_owned()));
    // The status line draws it, with the editor's position beside it.
    assert!(visual.debug_bounds("editor-status-language").is_some());
    assert_eq!(status_of_kafka(&app, visual, tab).language, "Kafka");
    crate::i18n::set(crate::i18n::Locale::Vi);
    assert_eq!(words(&app, visual).0, "Bảng điều khiển Kafka");
    crate::i18n::set(crate::i18n::Locale::En);
}

fn status_of_kafka(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, tab: u64) -> editor_status::StatusText {
    app.read_with(visual, |this, cx| {
        let editor = this.query_editors.by_tab.get(&tab).cloned().expect("an editor");
        this.editor_status_text(tab, &editor, this.editor_language_of(tab), cx)
    })
}

#[gpui::test]
fn the_results_of_a_kafka_tab_have_no_row_or_apply_controls_and_a_sql_tab_keeps_them(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_header_app(cx);
    let controls = ["apply-edit", "discard-edit", "sql-add-row", "edit-cell", "delete-row"];
    for selector in controls {
        assert!(visual.debug_bounds(selector).is_some(), "{selector} is in the footer of a SQL result");
    }
    // Refresh, the edit groups, the row groups and paging: three separators between four groups.
    for index in 1..=3 {
        assert!(visual.debug_bounds(&*format!("result-separator-{index}").leak()).is_some(), "separator {index} of a SQL result");
    }
    make_fixture_kafka(&app, visual);
    // The groups that held the hidden controls are gone with their separators: only Refresh and paging are left, with one between.
    for selector in ["result-group-commit", "result-group-row", "result-separator-2", "result-separator-3"] {
        assert!(visual.debug_bounds(selector).is_none(), "{selector} is drawn for nothing");
    }
    assert!(visual.debug_bounds("result-separator-1").is_some());
    let (refresh, paging) = (visual.debug_bounds("result-group-refresh").unwrap(), visual.debug_bounds("result-group-pagination").unwrap());
    let separator = visual.debug_bounds("result-separator-1").unwrap();
    assert!(refresh.right() <= separator.left() && separator.right() <= paging.left(), "the one separator stands between Refresh and paging");
    for selector in controls {
        assert!(visual.debug_bounds(selector).is_none(), "{selector} has no place in the results of a topic");
    }
    // What stays: paging, export, the record view.
    for selector in ["page-previous", "page-next", "result-export", "record-view-toggle"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector} stays");
    }
    // The keyboard gets the same answer as the buttons that are not there: Enter on a cell opens nothing, the status says why.
    let cell = visual.debug_bounds("grid-body-cell-0-0").expect("the first cell");
    visual.simulate_click(cell.center(), Default::default());
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(app.read_with(visual, |this, _| this.view(tab).detail_ui.error.clone()), Some(t!("app_text.kafka_messages_are_not_edited").into_owned()));
    assert!(app.read_with(visual, |this, _| this.view(tab).grid_ui.inline_edit.is_none()));
    assert!(visual.debug_bounds("insert-row-dialog").is_none());
}

#[gpui::test]
fn delete_row_of_a_topics_cell_menu_removes_nothing_and_says_why(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_table_app(cx);
    make_fixture_kafka(&app, visual);
    let cell = visual.debug_bounds("grid-body-cell-0-0").expect("the first cell");
    visual.simulate_mouse_down(cell.center(), MouseButton::Right, Default::default());
    visual.simulate_mouse_up(cell.center(), MouseButton::Right, Default::default());
    settle(visual);
    click_debug_button(visual, "grid-menu-delete-row");
    settle(visual);
    assert_eq!(app.read_with(visual, |this, _| this.view(tab).detail_ui.error.clone()), Some(t!("app_text.kafka_messages_are_not_edited").into_owned()));
    assert!(!visual.update(|window, cx| window.has_active_dialog(cx)), "nothing is asked to be confirmed");
}

#[gpui::test]
fn a_double_click_on_a_message_cell_opens_no_editor_and_says_why(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_header_app(cx);
    make_fixture_kafka(&app, visual);
    let cell = visual.debug_bounds("grid-body-cell-0-0").expect("the first cell").center();
    visual.simulate_event(gpui::MouseDownEvent { position: cell, modifiers: Default::default(), button: MouseButton::Left, click_count: 2, first_mouse: false });
    visual.simulate_event(gpui::MouseUpEvent { position: cell, modifiers: Default::default(), button: MouseButton::Left, click_count: 2 });
    settle(visual);
    assert_eq!(
        app.read_with(visual, |this, _| this.view(tab).detail_ui.error.clone()),
        Some(t!("app_text.kafka_messages_are_not_edited").into_owned())
    );
    assert!(app.read_with(visual, |this, _| this.view(tab).grid_ui.inline_edit.is_none()));
}

/// The PostgreSQL fixture made a Kafka one before anything of its tree is listed: a schema has one group, which has no row.
fn make_kafka_tree(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    app.update(visual, |this, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = ConnectionKind::Kafka;
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    collapse_tree(app, visual);
}

/// Forgets what the tree had listed of the connection, so the next walk down to a table lists it again.
fn collapse_tree(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    app.update(visual, |this, cx| {
        let connection = NavigatorNodeId::Connection { connection: crate::ui_fixture::POSTGRES_ID.into() };
        this.navigator.reset_node(&connection);
        this.navigator.select_visible(&connection, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        this.notify_chrome(cx);
    });
    settle(visual);
}

/// The tree has walked down to the `orders` topic and selected it, under its schema with no group row between.
fn assert_orders_revealed(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, how: &str) {
    settle(visual);
    let orders = NavigatorNodeId::Object { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() };
    app.read_with(visual, |this, _| {
        assert_eq!(this.sidebar.locate_error, None, "{how}");
        assert_eq!(this.navigator.selected(), Some(&orders), "{how}");
        assert!(!this.navigator.visible_rows().iter().any(|row| matches!(row.id, NavigatorNodeId::ObjectGroup { .. })), "{how}: a group row");
    });
}

#[gpui::test]
fn go_to_table_an_agents_open_and_locate_in_sidebar_find_a_kafka_topic(cx: &mut TestAppContext) {
    let (app, visual) = nav_click_app(cx);
    visual.update(|window, cx| {
        cx.set_reduce_motion(true);
        window.activate_window();
    });
    app.update(visual, |this, _| this.seed_connection_tree_scenario());
    connect_postgres_fixture(&app, visual);
    settle(visual);
    make_kafka_tree(&app, visual);
    // An agent's "open object".
    let reply = channel_request(
        &app,
        visual,
        Request::OpenObject { connection_id: crate::ui_fixture::POSTGRES_ID.into(), database: Some("warehouse".into()), schema: Some("public".into()), object: "orders".into(), nonce: String::new(), mac: String::new() },
    );
    assert!(reply.ok, "{reply:?}");
    assert_orders_revealed(&app, visual, "an agent's open");
    let tab = active_tab(&app, visual);
    // "Locate in Sidebar" of the tab's menu.
    collapse_tree(&app, visual);
    tb_pick_tab_menu(&app, visual, tab, "Locate in Sidebar");
    assert_orders_revealed(&app, visual, "Locate in Sidebar of the tab");
    // Go to Table: the dialog by its shortcut, the name typed, Enter.
    collapse_tree(&app, visual);
    app.update(visual, |this, cx| this.close_tab(tab, cx));
    settle(visual);
    goto_open(visual);
    visual.simulate_input("orders");
    // The dialog searches what is not loaded after its debounce.
    settle_search(visual);
    settle(visual);
    visual.simulate_keystrokes("enter");
    assert_orders_revealed(&app, visual, "Go to Table");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.active_tab().map(|tab| tab.collection.clone())).as_deref(), Some("orders"));
}

#[gpui::test]
fn locate_in_sidebar_from_the_editor_finds_a_kafka_topic(cx: &mut TestAppContext) {
    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    make_kafka_tree(&app, visual);
    type_in_editor(visual, "CONSUME orders");
    visual.update(|window, cx| {
        editor.update(cx, |state, cx| {
            state.set_selected_range(10..10, cx);
            state.focus(window, cx);
        })
    });
    visual.update(|window, cx| window.dispatch_action(Box::new(LocateInSidebar), cx));
    assert_orders_revealed(&app, visual, "Locate in Sidebar of the editor");
}

#[gpui::test]
fn the_kafka_console_completes_its_command_words_and_topic_names_and_nothing_of_sql(cx: &mut TestAppContext) {
    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    make_fixture_kafka(&app, visual);
    type_in_editor(visual, "CONSUME ord");
    let (open, labels, details) = menu_state(&editor, visual);
    assert!(open, "the menu opens on a topic name");
    assert_eq!((labels.first().map(String::as_str), details[0].as_deref()), (Some("orders"), Some("topic")), "{labels:?}");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(editor_value(&editor, visual), "CONSUME orders");
    type_in_editor(visual, "s");
    assert_eq!(menu_state(&editor, visual).1, ["SHOW"]);
    visual.simulate_keystrokes("escape");
    // No SQL keyword, function or snippet.
    for typed in ["sel", "whe", "cou"] {
        type_in_editor(visual, typed);
        let (open, labels, _) = menu_state(&editor, visual);
        assert!(!open, "{typed}: {labels:?}");
    }
}

/// The tree's reload after a run: what a Kafka command changed is noted as the run lands.
#[gpui::test]
fn a_run_that_deletes_a_topic_notes_the_topics_to_be_listed_again(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_header_app(cx);
    make_fixture_kafka(&app, visual);
    app.update(visual, |this, _| this.note_ddl_run(tab, "DELETE TOPIC orders"));
    let noted = app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().pending_ddl.clone());
    assert_eq!(noted, [crate::ddl_refresh::DdlTarget { scope: crate::ddl_refresh::DdlScope::Group(ObjectGroup::Tables), qualifier: Some("topics".into()) }]);
}

/// The driver refuses a dangerous command that was not confirmed, so a script asks about each of them first: also the one that is no
/// SQL (`RESET GROUP`), which would else fail in the middle of the script.
#[gpui::test]
fn a_kafka_script_asks_about_the_commands_the_driver_calls_dangerous(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE t (a int);");
    let mut rig = SqlRig::sqlite(cx, &db);
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, _| this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().kind = ConnectionKind::Kafka);
    for command in ["RESET GROUP billing TOPIC orders TO EARLIEST", "DELETE TOPIC orders", "DELETE GROUP billing", "ALTER TOPIC orders ADD PARTITIONS TO 3"] {
        rig.run(&format!("{command};\nDESCRIBE TOPIC orders;"));
        settle(rig.visual);
        assert!(rig.visual.debug_bounds("script-confirm-run").is_some(), "{command}");
        click_debug_button(rig.visual, "script-confirm-cancel");
        settle(rig.visual);
    }
    // One that only adds or reads is not asked about.
    rig.run("PRODUCE orders VALUE 'DROP TABLE t';\nDESCRIBE TOPIC orders;");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("script-confirm-run").is_none());
}

/// A change stopped by the user after it went to the driver: the run is dropped with its answer, so the tab says at once that the
/// change may have been made. A read that is stopped says nothing of the kind.
#[gpui::test]
fn cancelling_a_kafka_change_that_was_sent_says_it_may_have_been_applied(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE t (a int);");
    let rig = SqlRig::sqlite(cx, &db);
    let (tab, key) = (rig.tab, rig.key.clone());
    rig.app.update(rig.visual, |this, _| this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().kind = ConnectionKind::Kafka);
    let warned = |rig: &SqlRig<'_>| rig.app.read_with(rig.visual, |this, _| format!("{:?}", this.error_log.log).contains("may have been applied"));
    for (command, expected) in [("CONSUME orders", false), ("DELETE TOPIC orders", true)] {
        // Run and Cancel's own handler in one update: the answer cannot arrive between them, so the run is cancelled on its way.
        rig.app.update(rig.visual, |this, cx| {
            this.workspace.tab_mut(tab).unwrap().sql = command.into();
            this.run_tab_query(tab, cx);
            assert!(this.driver_runtime.query_operations.contains_key(&tab), "the statement was sent");
            this.cancel_tab_query(tab, cx);
        });
        settle(rig.visual);
        assert_eq!(rig.status(), crate::query::QueryStatus::Cancelled, "{command}");
        assert_eq!(warned(&rig), expected, "{command}");
    }
}

/// The same is said when the run is dropped because its tab is closed, or because the connection is.
#[gpui::test]
fn closing_the_tab_or_disconnecting_says_the_same_of_a_sent_kafka_change(cx: &mut TestAppContext) {
    for close in [true, false] {
        let db = SqliteDb::new("CREATE TABLE t (a int);");
        let rig = SqlRig::sqlite(cx, &db);
        let (tab, key) = (rig.tab, rig.key.clone());
        rig.app.update(rig.visual, |this, cx| {
            this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().kind = ConnectionKind::Kafka;
            this.workspace.tab_mut(tab).unwrap().sql = "DELETE TOPIC orders".into();
            this.run_tab_query(tab, cx);
            assert!(this.driver_runtime.query_operations.contains_key(&tab), "the statement was sent");
            if close {
                this.close_tab(tab, cx);
            } else {
                this.disconnect_connection(&key, cx);
            }
        });
        settle(rig.visual);
        rig.app.read_with(rig.visual, |this, _| {
            assert_eq!(this.workspace.tab(tab).is_none(), close);
            assert!(format!("{:?}", this.error_log.log).contains("may have been applied"), "close: {close}");
        });
    }
}
