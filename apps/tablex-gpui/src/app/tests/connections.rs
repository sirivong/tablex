#[test]
fn connection_dialog_width_is_capped_by_viewport() {
    assert_eq!(connection_dialog_width(px(1200.0), true), px(880.0));
    assert_eq!(connection_dialog_width(px(700.0), true), px(668.0));
    assert_eq!(connection_dialog_width(px(700.0), false), px(560.0));
}

#[test]
fn connection_dialog_height_reserves_viewport_for_title_and_footer() {
    assert_eq!(connection_dialog_height(px(1200.0)), px(600.0));
    assert_eq!(connection_dialog_height(px(860.0)), px(600.0));
    // The top is 80 (under the toolbar); 16 stay free at the bottom.
    assert_eq!(connection_dialog_height(px(800.0)), px(572.0));
    assert_eq!(connection_dialog_height(px(700.0)), px(472.0));
    assert_eq!(connection_dialog_height(px(600.0)), px(372.0));
    assert_eq!(connection_dialog_height(px(300.0)), px(160.0));
}

#[test]
fn runtime_uri_for_form_prefers_a_password_embedded_in_the_uri() {
    let form = ConnectionFormState {
        name: "Updated credentials".to_string(),
        kind: ConnectionKind::Postgres,
        uri: "postgresql://alice:new%40password@localhost/app".to_string(),
        save_password: true,
        use_uri: true,
        ..Default::default()
    };
    let original = engine_storage::connection::SavedConnectionRecord {
        id: "11111111-1111-1111-1111-111111111111".to_string(),
        name: "Updated credentials".to_string(),
        uri: "postgresql://alice@localhost/app".to_string(),
        db_type: crate::connections::DB_TYPE_POSTGRESQL.to_string(),
        color_hex: "#34C759".to_string(),
        save_password: true,
        save_proxy_password: false,
        network_settings_json: "{}".to_string(),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: String::new(),
        overrides_json: String::new(),
    };

    assert_eq!(
        runtime_uri_for_form(&form, Some(&original), &Default::default()).unwrap().expose_for_test(),
        "postgresql://alice:new%40password@localhost/app"
    );
}

#[test]
fn runtime_uri_for_form_uses_the_password_typed_earlier_in_this_run_for_an_unchanged_connection() {
    let id = "22222222-2222-4222-8222-222222222222";
    let original = engine_storage::connection::SavedConnectionRecord {
        id: id.to_uppercase(),
        name: "Typed earlier".to_string(),
        uri: "postgresql://alice@localhost/app".to_string(),
        db_type: crate::connections::DB_TYPE_POSTGRESQL.to_string(),
        color_hex: "#34C759".to_string(),
        save_password: false,
        save_proxy_password: false,
        network_settings_json: "{}".to_string(),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: String::new(),
        overrides_json: String::new(),
    };
    let form = ConnectionFormState {
        name: "Typed earlier".to_string(),
        kind: ConnectionKind::Postgres,
        uri: "postgresql://alice@localhost/app".to_string(),
        save_password: false,
        use_uri: true,
        ..Default::default()
    };
    let session = engine_connect::session_passwords::SessionPasswords::default();
    // Nothing typed yet: the form's own address, no password.
    assert_eq!(
        runtime_uri_for_form(&form, Some(&original), &session).unwrap().expose_for_test(),
        "postgresql://alice@localhost/app"
    );
    session.set(id, "s3 cret");
    assert_eq!(
        runtime_uri_for_form(&form, Some(&original), &session).unwrap().expose_for_test(),
        "postgresql://alice:s3%20cret@localhost/app"
    );
    // Another host is another connection: the password does not follow.
    let moved = ConnectionFormState { uri: "postgresql://alice@elsewhere.example.com/app".to_string(), ..form };
    assert_eq!(
        runtime_uri_for_form(&moved, Some(&original), &session).unwrap().expose_for_test(),
        "postgresql://alice@elsewhere.example.com/app"
    );
}

#[gpui::test]
fn opened_dialog_is_mounted_in_the_window(cx: &mut TestAppContext) {
    cx.update(|app| {
            gpui_component::init(app);
            // Dialog slide-in is a wall-clock animation; end it immediately.
            app.set_reduce_motion(true);
        });
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(AppRoot::new_for_test);
        gpui_component::Root::new(view, window, cx)
    });
    let app = cx.cx.read(|app| {
        root.read(app)
            .view()
            .clone()
            .downcast::<AppRoot>()
            .expect("root should contain AppRoot")
    });

    cx.update(|window, app| {
        window.open_dialog(app, |dialog, _, _| {
            dialog
                .title("Test Dialog")
                .child(div().debug_selector(|| "test-dialog-content".to_string()).child("Dialog content"))
        });
    });
    app.update(cx, |_, cx| cx.notify());
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("test-dialog-content").is_some(),
        "open_dialog registered state but no dialog content was rendered"
    );
}

#[gpui::test]
fn connection_dialog_uses_picker_and_config_widths(cx: &mut TestAppContext) {
    cx.update(|app| {
            gpui_component::init(app);
            // Dialog slide-in is a wall-clock animation; end it immediately.
            app.set_reduce_motion(true);
        });
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(AppRoot::new_for_test);
        gpui_component::Root::new(view, window, cx)
    });
    let app = cx.cx.read(|app| {
        root.read(app)
            .view()
            .clone()
            .downcast::<AppRoot>()
            .expect("root should contain AppRoot")
    });

    cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.open_connection_dialog(None, window, cx);
        });
    });
    // Dialog centers from the previous frame's size: settle two frames.
    for _ in 0..2 {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }

    let picker = cx
        .debug_bounds("connection-picker")
        .expect("connection picker should render");
    assert!(picker.size.width >= px(800.0));
    assert!(picker.size.height >= px(580.0));
    assert!(cx.debug_bounds("connection-picker-selected").is_some());
    let footer = cx
        .debug_bounds("connection-picker-footer")
        .expect("full-width footer");
    assert!(footer.size.width > picker.size.width);
    assert_eq!(footer.size.height, px(60.0));
    let next = cx
        .debug_bounds("connection-picker-next")
        .expect("picker next button should render");
    assert!(
        footer.contains(&next.center()),
        "Next must remain inside its footer: next={next:?}, footer={footer:?}, selected={:?}, dialog={:?}",
        cx.debug_bounds("connection-picker-selected"),
        cx.debug_bounds("dialog-0")
    );
    cx.simulate_click(next.center(), Default::default());
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();

    let config = cx
        .debug_bounds("connection-config")
        .expect("connection config should render");
    assert!(config.size.width <= px(520.0));
    assert!(config.size.height >= px(580.0));
    assert!(cx.debug_bounds("test-connection").is_some());
    assert!(cx.debug_bounds("connection-save").is_some());
    assert!(cx.debug_bounds("select-visible-databases").is_some());
    assert!(cx.debug_bounds("save-and-connect").is_none(), "the new-connection footer shows just Test + Save");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("connection-config").is_none(), "Escape closes the connection dialog");
}

#[gpui::test]
fn picker_next_stays_disabled_when_search_hides_selection(cx: &mut TestAppContext) {
    cx.update(|app| {
            gpui_component::init(app);
            // Dialog slide-in is a wall-clock animation; end it immediately.
            app.set_reduce_motion(true);
        });
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(AppRoot::new_for_test);
        gpui_component::Root::new(view, window, cx)
    });
    let app = cx.cx.read(|app| {
        root.read(app)
            .view()
            .clone()
            .downcast::<AppRoot>()
            .expect("root should contain AppRoot")
    });

    cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.open_connection_dialog(None, window, cx);
        });
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();

    let search = cx
        .debug_bounds("connection-picker-search")
        .expect("picker search should render");
    cx.simulate_click(search.center(), Default::default());
    cx.simulate_keystrokes("SQLite");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();

    let next = cx
        .debug_bounds("connection-picker-next")
        .expect("picker next button should render");
    cx.simulate_click(next.center(), Default::default());
    cx.simulate_keystrokes("enter");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();

    assert!(cx.debug_bounds("connection-picker").is_some());
}

#[gpui::test]
fn reopening_connection_dialog_rejects_stale_test_results_and_duplicate_tests(
    cx: &mut TestAppContext,
) {
    cx.update(|app| {
            gpui_component::init(app);
            // Dialog slide-in is a wall-clock animation; end it immediately.
            app.set_reduce_motion(true);
        });
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(AppRoot::new_for_test);
        gpui_component::Root::new(view, window, cx)
    });
    let app = cx.cx.read(|app| {
        root.read(app)
            .view()
            .clone()
            .downcast::<AppRoot>()
            .expect("root should contain AppRoot")
    });

    cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.connection_ui.test_generation = 7;
            this.connection_ui.test_in_flight.set(true);
            this.start_connection_test(
                ConnectionFormState::new(ConnectionKind::Postgres),
                None,
                window.window_handle(),
                Default::default(),
                cx,
            );
            assert_eq!(this.connection_ui.test_generation, 7);
            assert!(this.connection_ui.test_in_flight.get());

            this.invalidate_connection_test();
            assert_eq!(this.connection_ui.test_generation, 8);
            assert!(!this.connection_ui.test_in_flight.get());
            assert!(!this.finish_connection_test(7));

            this.connection_ui.test_generation = 7;
            this.connection_ui.test_in_flight.set(true);
            this.open_connection_dialog(None, window, cx);
            assert_eq!(this.connection_ui.test_generation, 8);
            assert!(!this.connection_ui.test_in_flight.get());
            this.connection_ui.test_in_flight.set(true);
            assert!(!this.finish_connection_test(7));
            assert!(this.connection_ui.test_in_flight.get());
        });
    });
}

#[gpui::test]
fn scenario_save_and_connect_cancels_delayed_test_result(cx: &mut TestAppContext) {
    cx.update(|app| {
        gpui_component::init(app);
        theme::init(app);
        // The dialog slides in on a wall-clock transition; clicks in these
        // tests must hit its settled position (as upstream dialog tests do).
        app.set_reduce_motion(true);
    });
    let scenario = UiScenario::from_args([
        "tablex-gpui",
        "--ui-scenario",
        "new-connection",
        "--ui-fixture",
        "sample",
    ])
    .unwrap()
    .unwrap();
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view =
            cx.new(|cx| AppRoot::new_for_scenario(scenario, cx));
        gpui_component::Root::new(view, window, cx)
    });
    let app = cx.cx.read(|app| {
        root.read(app)
            .view()
            .clone()
            .downcast::<AppRoot>()
            .expect("root should contain AppRoot")
    });

    cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.open_connection_dialog(None, window, cx);
        });
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let next = cx.debug_bounds("connection-picker-next").unwrap();
    cx.simulate_click(next.center(), Default::default());
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();

    let name = cx.debug_bounds("connection-config-name").unwrap();
    cx.simulate_click(name.center(), Default::default());
    cx.simulate_keystrokes("Scenario connection");
    let host = cx.debug_bounds("connection-config-host").unwrap();
    cx.simulate_click(host.center(), Default::default());
    cx.simulate_keystrokes("localhost");

    let test = cx.debug_bounds("test-connection").unwrap();
    cx.simulate_click(test.center(), Default::default());
    cx.run_until_parked();
    app.update(cx, |this, _| {
        assert!(this.connection_ui.test_in_flight.get());
        assert_eq!(this.scenario_ui.service.as_ref().unwrap().test_count(), 1);
    });

    let save = cx.debug_bounds("connection-save").unwrap();
    cx.simulate_click(save.center(), Default::default());
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    app.update(cx, |this, _| assert!(!this.connection_ui.test_in_flight.get()));

    cx.executor().advance_clock(Duration::from_millis(701));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    app.update(cx, |this, _| {
        assert_eq!(this.scenario_ui.test_terminal_count, 0)
    });
}

#[gpui::test]
fn save_and_connect_reconnects_an_existing_session_for_uri_override(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(|app| {
            gpui_component::init(app);
            // Dialog slide-in is a wall-clock animation; end it immediately.
            app.set_reduce_motion(true);
        });
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(AppRoot::new_isolated);
        gpui_component::Root::new(view, window, cx)
    });
    let app = cx.cx.read(|app| {
        root.read(app)
            .view()
            .clone()
            .downcast::<AppRoot>()
            .expect("root should contain AppRoot")
    });

    app.update(cx, |this, cx| {
        let saved = SavedConnection {
            id: uuid::Uuid::nil(),
            name: "Local database".to_string(),
            uri: "postgresql://localhost/app".to_string(),
            kind: ConnectionKind::Postgres,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        };
        let connection = saved.id.to_string();
        *this.saved_connections = vec![saved];
        let attempt = this
            .sessions
            .begin_connect(&connection)
            .expect("connect should start");
        assert!(this.sessions.finish_connect(&connection, attempt, Ok(())));

        this.ensure_connected_with_uri(
            connection.clone(),
            Some("postgresql://localhost/updated".into()),
            None,
            cx,
        );

        assert_eq!(
            this.sessions.status(&connection),
            ConnectionStatus::Connecting
        );
    });
}

#[gpui::test]
fn save_and_connect_replaces_a_connecting_session_for_uri_override(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(|app| {
            gpui_component::init(app);
            // Dialog slide-in is a wall-clock animation; end it immediately.
            app.set_reduce_motion(true);
        });
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(AppRoot::new_isolated);
        gpui_component::Root::new(view, window, cx)
    });
    let app = cx.cx.read(|app| {
        root.read(app)
            .view()
            .clone()
            .downcast::<AppRoot>()
            .expect("root should contain AppRoot")
    });

    app.update(cx, |this, cx| {
        let saved = SavedConnection {
            id: uuid::Uuid::nil(),
            name: "Local database".to_string(),
            uri: "postgresql://localhost/app".to_string(),
            kind: ConnectionKind::Postgres,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        };
        let connection = saved.id.to_string();
        *this.saved_connections = vec![saved];
        assert!(this.sessions.begin_connect(&connection).is_some());
        this.navigator_ui
            .pending_loads
            .insert(connection.clone(), Vec::new());

        this.ensure_connected_with_uri(
            connection.clone(),
            Some("not-a-connection-uri".into()),
            None,
            cx,
        );
        assert!(!this.navigator_ui.pending_loads.contains_key(&connection));
        assert_eq!(
            this.sessions.status(&connection),
            ConnectionStatus::Connecting
        );
    });
}

fn scenario_dialog_app(
    cx: &mut TestAppContext,
) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    cx.update(|app| {
        gpui_component::init(app);
        theme::init(app);
        // The dialog slides in on a wall-clock transition; settle instantly.
        app.set_reduce_motion(true);
    });
    let scenario = UiScenario::from_args([
        "tablex-gpui",
        "--ui-scenario",
        "new-connection",
        "--ui-fixture",
        "sample",
    ])
    .unwrap()
    .unwrap();
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view =
            cx.new(|cx| AppRoot::new_for_scenario(scenario, cx));
        gpui_component::Root::new(view, window, cx)
    });
    let app = cx.cx.read(|app| {
        root.read(app)
            .view()
            .clone()
            .downcast::<AppRoot>()
            .expect("root should contain AppRoot")
    });
    (app, cx)
}

/// gpui-component's `Dialog` centers itself from the size measured on the
/// previous frame, so a freshly opened or re-stepped dialog needs a second
/// frame before its controls sit where they will stay. Clicking on the first
/// frame's bounds would miss.
fn dialog_settle(cx: &mut gpui::VisualTestContext) {
    for _ in 0..2 {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
}

fn dialog_click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    dialog_settle(cx);
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), Default::default());
    dialog_settle(cx);
}

#[gpui::test]
fn dialog_test_button_reports_success_and_failure_inline(cx: &mut TestAppContext) {
    use crate::connection_dialog::TestStatus;
    let (app, cx) = scenario_dialog_app(cx);
    for (name, expected) in [
        ("orders", true),
        ("fixture-error", false),
        ("fixture-timeout", false),
    ] {
        let status = std::rc::Rc::new(std::cell::RefCell::new(TestStatus::Idle));
        let status_for_call = status.clone();
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.name = name.into();
        form.host = "localhost".into();
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.start_connection_test(
                    form.clone(),
                    None,
                    window.window_handle(),
                    status_for_call.clone(),
                    cx,
                );
            });
        });
        assert_eq!(*status.borrow(), TestStatus::Running);
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        let current = status.borrow().clone();
        match (&current, expected) {
            (TestStatus::Success { .. }, true) => {}
            (TestStatus::Failure(message), false) => {
                assert!(message.contains("fixture"), "{message}");
            }
            (other, _) => panic!("unexpected status for {name}: {other:?}"),
        }
    }
    // Invalid form (bad URL) fails inline without running anything.
    let status = std::rc::Rc::new(std::cell::RefCell::new(TestStatus::Idle));
    let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
    form.use_uri = true;
    form.uri = "mysql://x".into();
    cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.start_connection_test(form.clone(), None, window.window_handle(), status.clone(), cx);
        });
    });
    assert!(matches!(&*status.borrow(), TestStatus::Failure(_)));
}

#[gpui::test]
fn a_running_test_can_be_cancelled_and_its_late_answer_is_dropped(cx: &mut TestAppContext) {
    use crate::connection_dialog::TestStatus;
    let (app, cx) = scenario_dialog_app(cx);
    let inputs = open_config_step(&app, cx, None);
    dialog_click(cx, "connection-config-name");
    cx.simulate_input("fixture-timeout");
    dialog_click(cx, "connection-config-host");
    cx.simulate_input("db.local");
    assert!(cx.debug_bounds("test-connection-cancel").is_none(), "nothing to cancel yet");
    dialog_click(cx, "test-connection");
    assert_eq!(*inputs.test_status.borrow(), TestStatus::Running);
    assert!(cx.debug_bounds("test-connection-cancel").is_some(), "a running test has a Cancel");
    dialog_click(cx, "test-connection-cancel");
    assert_eq!(*inputs.test_status.borrow(), TestStatus::Idle, "the test is given up on");
    assert!(cx.debug_bounds("test-connection-cancel").is_none());
    // The answer that comes at last changes nothing, and the dialog tests again.
    cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(*inputs.test_status.borrow(), TestStatus::Idle, "the late answer is dropped");
    dialog_click(cx, "test-connection");
    assert_eq!(*inputs.test_status.borrow(), TestStatus::Running, "it can be tested again at once");
}

#[gpui::test]
fn dialog_footer_shows_inline_status_and_save_persists_color(cx: &mut TestAppContext) {
    let (app, cx) = scenario_dialog_app(cx);
    cx.update(|window, cx| {
        app.update(cx, |this, cx| this.open_connection_dialog(None, window, cx));
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    dialog_click(cx, "connection-picker-next");

    // Footer: filter (disabled for a new connection), Test, Save; no Cancel.
    for selector in ["select-visible-databases", "test-connection", "connection-save"] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
    let save = cx.debug_bounds("connection-save").unwrap();
    let test = cx.debug_bounds("test-connection").unwrap();
    let filter = cx.debug_bounds("select-visible-databases").unwrap();
    assert!(filter.right() <= test.left() && test.right() <= save.left(), "right-aligned order");
    assert!(save.size.width < px(120.0), "Save is compact, not stretched");

    dialog_click(cx, "connection-config-name");
    cx.simulate_input("fixture-error");
    dialog_click(cx, "connection-config-host");
    cx.simulate_input("db.local");
    // Test: inline result, no modal.
    dialog_click(cx, "test-connection");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(cx.debug_bounds("connection-test-status").is_some(), "status label next to the buttons");
    assert!(cx.debug_bounds("dialog-layer").is_some(), "dialog stays open");

    // Choose the red swatch, rename to a saveable name, Save.
    dialog_click(cx, "connection-color-4");
    dialog_click(cx, "connection-config-name");
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input("Red one");
    dialog_click(cx, "connection-save");
    app.update(cx, |this, _| {
        let service = this.scenario_ui.service.as_ref().unwrap();
        let record = service.last_saved_record().expect("saved record");
        assert_eq!(record.name, "Red one");
        assert_eq!(record.color_hex, "#ef4444");
        assert!(record.uri.contains("db.local"), "{}", record.uri);
    });
    assert!(cx.debug_bounds("connection-config").is_none(), "Save closes the dialog");
}

/// Opens the scenario dialog on the config step for `kind_selector`'s entry.
fn open_config_step(
    app: &gpui::Entity<AppRoot>,
    cx: &mut gpui::VisualTestContext,
    picker_entry: Option<&'static str>,
) -> crate::connection_dialog::ConnectionDialogInputs {
    cx.update(|window, cx| {
        app.update(cx, |this, cx| this.open_connection_dialog(None, window, cx));
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    if let Some(entry) = picker_entry {
        dialog_click(cx, entry);
    }
    dialog_click(cx, "connection-picker-next");
    app.read_with(cx, |this, _| this.connection_ui.last_inputs.clone().expect("dialog inputs"))
}

#[gpui::test]
fn config_tabs_switch_and_sqlite_hides_network_tabs(cx: &mut TestAppContext) {
    use crate::connection_dialog::ConfigTab;
    let (app, cx) = scenario_dialog_app(cx);
    let inputs = open_config_step(&app, cx, None);
    assert_eq!(inputs.tab.get(), ConfigTab::Connection);
    for selector in [
        "connection-config-tab-connection",
        "connection-config-tab-tls",
        "connection-config-tab-tunnel",
        "connection-config-tab-advanced",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(cx.debug_bounds("connection-config-url").is_some());
    dialog_click(cx, "connection-config-tab-tls");
    assert_eq!(inputs.tab.get(), ConfigTab::Tls);
    assert!(cx.debug_bounds("connection-config-tls-notice").is_none(), "TLS is supported: no stub notice");
    assert!(cx.debug_bounds("connection-config-ssl-mode").is_some());
    assert!(cx.debug_bounds("connection-config-url").is_none(), "Connection fields hidden");
    dialog_click(cx, "connection-config-tab-tunnel");
    assert!(cx.debug_bounds("connection-config-tunnel-notice").is_some());
    dialog_click(cx, "connection-config-tab-advanced");
    assert!(cx.debug_bounds("connection-config-timeout").is_some());
    assert!(cx.debug_bounds("connection-config-options").is_some(), "pin lives in Advanced");
    let row = cx.debug_bounds("connection-config-options").unwrap();
    assert!(!inputs.is_pinned.get());
    cx.simulate_click(
        gpui::point(row.left() + px(crate::connection_dialog::LABEL_WIDTH + 12.0 + 8.0), row.center().y),
        Default::default(),
    );
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(inputs.is_pinned.get(), "pin checkbox toggles");
    dialog_click(cx, "connection-config-tab-connection");
    assert!(cx.debug_bounds("connection-config-host").is_some());
    assert!(cx.debug_bounds("connection-config-options").is_none());
}

#[gpui::test]
fn sqlite_config_has_only_connection_and_advanced_tabs(cx: &mut TestAppContext) {
    let (app, cx) = scenario_dialog_app(cx);
    cx.update(|window, cx| {
        app.update(cx, |this, cx| this.open_connection_dialog(None, window, cx));
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    dialog_click(cx, "connection-picker-category-lightweight");
    dialog_click(cx, "connection-picker-sqlite");
    dialog_click(cx, "connection-picker-next");
    assert!(cx.debug_bounds("connection-config-tab-advanced").is_some());
    assert!(cx.debug_bounds("connection-config-tab-tls").is_none());
    assert!(cx.debug_bounds("connection-config-tab-tunnel").is_none());
    assert!(cx.debug_bounds("connection-config-file").is_some());
    assert!(cx.debug_bounds("connection-browse-file").is_some());
    assert!(cx.debug_bounds("connection-config-url").is_none());
}

#[gpui::test]
fn typed_url_fills_fields_password_eye_and_save_checkbox_work(cx: &mut TestAppContext) {
    let (app, cx) = scenario_dialog_app(cx);
    let inputs = open_config_step(&app, cx, None);
    // The apply button is gone: the URL fills the fields as it is typed.
    assert!(cx.debug_bounds("apply-connection-url").is_none());
    tls_type(
        cx,
        "connection-config-url",
        "postgresql://alice:s3cret@db.example.com:6543/shop?sslmode=require&connect_timeout=9",
    );
    cx.read(|app| {
        assert_eq!(inputs.host.read(app).value().as_ref(), "db.example.com");
        assert_eq!(inputs.port.read(app).value().as_ref(), "6543");
        assert_eq!(inputs.username.read(app).value().as_ref(), "alice");
        assert_eq!(inputs.password.read(app).value().as_ref(), "s3cret");
        assert_eq!(inputs.database.read(app).value().as_ref(), "shop");
        // `sslmode` moved to the TLS tab; the URL params keep only what is left.
        assert_eq!(inputs.uri_options.read(app).value().as_ref(), "");
        assert_eq!(inputs.tls.read(app).mode, crate::connection_tls::TlsMode::Require);
        assert_eq!(inputs.connect_timeout.read(app).value().as_ref(), "9");
        // The password never stays in the URL box.
        assert_eq!(
            inputs.uri.read(app).value().as_ref(),
            "postgresql://alice:\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}@db.example.com:6543/shop?sslmode=require&connect_timeout=9"
        );
    });
    assert!(cx.debug_bounds("connection-config-url-error").is_none());
    // Not a URL: no error while typing, the error line when the box loses focus (a window that
    // is not the active one never reports that).
    cx.update(|window, _| window.activate_window());
    tls_type(cx, "connection-config-url", "not a url");
    assert!(cx.debug_bounds("connection-config-url-error").is_none(), "no error while typing");
    tls_type(cx, "connection-config-name", "x");
    assert!(cx.debug_bounds("connection-config-url-error").is_some(), "invalid URL shows inline on blur");
    assert_eq!(cx.read(|app| inputs.host.read(app).value().to_string()), "db.example.com", "fields untouched");

    // Password eye toggles masking.
    assert!(inputs.password.read_with(cx, |state, _| state.presentation().is_masked()));
    let field = cx.debug_bounds("connection-config-password").unwrap();
    let eye = gpui::point(field.right() - px(16.0), field.center().y);
    cx.simulate_click(eye, Default::default());
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(!inputs.password.read_with(cx, |state, _| state.presentation().is_masked()), "eye reveals");
    cx.simulate_click(eye, Default::default());
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(inputs.password.read_with(cx, |state, _| state.presentation().is_masked()));

    // Save-password checkbox.
    assert!(inputs.save_password.get());
    let row = cx.debug_bounds("connection-config-save-password").unwrap();
    cx.simulate_click(
        gpui::point(row.left() + px(crate::connection_dialog::LABEL_WIDTH + 12.0 + 8.0), row.center().y),
        Default::default(),
    );
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(!inputs.save_password.get(), "checkbox unchecks");
    assert!(cx.debug_bounds("connection-save-password-help").is_some(), "help icon");
}

#[gpui::test]
fn color_swatch_click_selects_and_none_clears(cx: &mut TestAppContext) {
    let (app, cx) = scenario_dialog_app(cx);
    let inputs = open_config_step(&app, cx, None);
    assert_eq!(inputs.color.borrow().as_deref(), Some(""), "new connection starts with none");
    dialog_click(cx, "connection-color-4");
    assert_eq!(inputs.color.borrow().as_deref(), Some("#ef4444"), "red");
    dialog_click(cx, "connection-color-5");
    assert_eq!(inputs.color.borrow().as_deref(), Some("#3b82f6"), "blue");
    dialog_click(cx, "connection-color-0");
    assert_eq!(inputs.color.borrow().as_deref(), Some(""), "none swatch clears");
    dialog_click(cx, "connection-custom-color");
    assert!(cx.debug_bounds("connection-custom-color").is_some());
}

#[gpui::test]
fn the_driver_store_is_in_the_app_folder_like_the_one_tablex_mcp_opens(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(gpui_component::init);
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(AppRoot::new_isolated);
        gpui_component::Root::new(view, window, cx)
    });
    let app = cx.cx.read(|app| {
        root.read(app)
            .view()
            .clone()
            .downcast::<AppRoot>()
            .expect("root should contain AppRoot")
    });
    let base = app.update(cx, |this, _| this.driver_ui.store.base_directory().to_path_buf());
    // `tablex-mcp` resolves it with the same `engine_connect::drivers::resolve_driver_data_dir`.
    assert_eq!(Some(base.clone()), crate::platform::app_data_dir());
    assert!(base.ends_with("tablex"), "{}", base.display());
}

/// An Oracle connection's form with a wallet and a wallet password typed in its URL, in memory.
fn wallet_form(uri: &str, use_uri: bool) -> ConnectionFormState {
    let mut form = ConnectionFormState {
        id: Some(uuid::Uuid::new_v4()),
        name: "Wallet".into(),
        kind: ConnectionKind::Oracle,
        uri: uri.into(),
        use_uri,
        save_password: true,
        ..Default::default()
    };
    if !use_uri {
        form.parse_uri_fields();
    }
    form
}

const WALLET_URI: &str = "oracle://scott:tiger@db.example.com:2484/svc?tls=true&wallet=%2Fw&walletpassword=p%40ss%26w";

/// Saves `form` the way the dialog does (the record, then the secrets) in an in-memory store.
fn save_wallet_form(
    form: &mut ConnectionFormState,
    original: Option<&engine_storage::connection::SavedConnectionRecord>,
    keys: &std::sync::Arc<connection_ui::MemoryCredentials>,
    saving: bool,
) -> engine_storage::connection::SavedConnectionRecord {
    let store: std::sync::Arc<dyn crate::credentials::CredentialStore + Send + Sync> = keys.clone();
    let record = form.to_record_saving(1.0, original, saving).unwrap();
    connection_ui::save_connection_record(form, record, original, &store, saving).unwrap();
    engine_storage::connection::get_connection(&form.id.unwrap().to_string().to_uppercase()).unwrap().unwrap()
}

#[test]
fn a_dynamodb_session_token_is_saved_as_a_secret_and_never_in_the_saved_connection() {
    use crate::credentials::{CredentialStore as _, SecretKind};
    let keys = std::sync::Arc::new(connection_ui::MemoryCredentials::default());
    let mut form = ConnectionFormState::new(ConnectionKind::Dynamodb);
    (form.name, form.host, form.username, form.password) = ("shop".into(), "eu-west-1".into(), "ASIAEXAMPLE".into(), "secret-key".into());
    (form.aws_temporary, form.aws_session_token) = (true, "the-token".into());
    let stored = save_wallet_form(&mut form, None, &keys, true);
    for secret in ["secret-key", "the-token"] {
        assert!(!stored.uri.contains(secret), "{secret} in the saved address {}", stored.uri);
    }
    assert_eq!(keys.load(SecretKind::SessionToken, &stored.id).unwrap().as_deref(), Some("the-token"));
    assert_eq!(keys.load(SecretKind::Database, &stored.id).unwrap().as_deref(), Some("secret-key"));

    // Edited again without typing it: the saved one stays, and the Test button signs with it.
    let mut again = ConnectionFormState::from_saved(&SavedConnection::from_record(&stored));
    assert_eq!(again.session_token_from_uri(), None);
    let session = engine_connect::session_passwords::SessionPasswords::default();
    let test_uri = |form: &ConnectionFormState, record: &engine_storage::connection::SavedConnectionRecord| {
        let uri = engine_connect::records::RuntimeUri::new(form.runtime_uri().unwrap());
        connection_ui::with_form_session_token(uri, form, Some(record), &session, || std::sync::Arc::clone(&keys)).expose_for_test().to_owned()
    };
    assert!(test_uri(&again, &stored).contains("session_token=the-token"), "{}", test_uri(&again, &stored));
    // The keys of another region are other keys: the saved token is not sent with them.
    again.host = "us-east-1".into();
    assert!(!test_uri(&again, &stored).contains("the-token"));
    again.host = "eu-west-1".into();
    let stored = save_wallet_form(&mut again, Some(&stored), &keys, true);
    assert_eq!(keys.load(SecretKind::SessionToken, &stored.id).unwrap().as_deref(), Some("the-token"));

    // Nothing that leaves the app carries the token: not the export, a copy in the sidebar, or a copied URL.
    let record = engine_storage::connection::get_connection(&stored.id).unwrap().unwrap();
    let export = String::from_utf8(engine_connect::records::export_connection_configs_with(std::slice::from_ref(&record), &|_| Ok(None)).unwrap()).unwrap();
    let copy = engine_connect::records::duplicate_record(&record, &uuid::Uuid::new_v4().to_string(), 2.0).unwrap();
    let saved = SavedConnection::from_record(&record);
    let copied = |item| crate::app::connection_menu::copy_info(&saved, item, |_| Some("secret-key".into())).unwrap();
    use crate::app::connection_menu::CopyInfo;
    // The sidebar's copy keeps only the empty option that says its keys are temporary.
    assert!(copy.uri.ends_with("?session_token=") && !copy.uri.contains("the-token") && !copy.save_password, "{}", copy.uri);
    for text in [export, copied(CopyInfo::ConnectionUrl)] {
        assert!(!text.contains("the-token") && !text.contains("session_token") && !text.contains("secret-key"), "{text}");
    }
    // The one copy that asks for the secret gives the secret key, not the token.
    assert!(!copied(CopyInfo::ConnectionUrlWithPassword).contains("the-token"));

    // Long-lived keys now: the token goes with the switch.
    let mut lasting = ConnectionFormState::from_saved(&SavedConnection::from_record(&stored));
    (lasting.aws_temporary, lasting.password) = (false, "secret-key".into());
    let stored = save_wallet_form(&mut lasting, Some(&stored), &keys, true);
    assert!(!stored.uri.contains("session_token"), "{}", stored.uri);
    assert_eq!(keys.load(SecretKind::SessionToken, &stored.id).unwrap(), None);

    // A profile instead of a key: the saved secret key goes, whether or not the hidden box still holds it.
    for held in ["secret-key", ""] {
        keys.save(SecretKind::Database, &stored.id, "secret-key").unwrap();
        let mut profile = ConnectionFormState::from_saved(&SavedConnection::from_record(&stored));
        (profile.username, profile.aws_profile, profile.password, profile.use_uri) = (String::new(), "work".into(), held.into(), false);
        let switched = save_wallet_form(&mut profile, Some(&stored), &keys, true);
        assert!(switched.uri.contains("profile=work"), "{}", switched.uri);
        assert_eq!(keys.load(SecretKind::Database, &switched.id).unwrap(), None, "held {held:?}");
    }
}

#[test]
fn an_oracle_wallet_password_is_saved_as_a_secret_and_never_in_the_saved_connection() {
    use crate::credentials::{CredentialStore as _, SecretKind};
    for use_uri in [true, false] {
        let keys = std::sync::Arc::new(connection_ui::MemoryCredentials::default());
        let mut form = wallet_form(WALLET_URI, use_uri);
        let stored = save_wallet_form(&mut form, None, &keys, true);
        assert!(stored.uri.contains("wallet=%2Fw") && stored.uri.contains("tls=true"), "the other options stay: {}", stored.uri);
        for secret in ["walletpassword", "p%40ss", "p@ss", "tiger"] {
            assert!(!stored.uri.contains(secret), "{secret} in the saved address {}", stored.uri);
        }
        assert_eq!(keys.load(SecretKind::WalletPassword, &stored.id).unwrap().as_deref(), Some("p@ss&w"));
        assert_eq!(keys.load(SecretKind::Database, &stored.id).unwrap().as_deref(), Some("tiger"));

        // Edited again without typing it: the saved one stays, and the form's own address does not have it.
        let mut again = ConnectionFormState::from_saved(&SavedConnection::from_record(&stored));
        assert_eq!(again.wallet_password_from_uri(), None);
        let stored = save_wallet_form(&mut again, Some(&stored), &keys, true);
        assert_eq!(keys.load(SecretKind::WalletPassword, &stored.id).unwrap().as_deref(), Some("p@ss&w"));
        // Typed again: it is replaced.
        again.uri_options.push_str("&wallet_password=new");
        let stored = save_wallet_form(&mut again, Some(&stored), &keys, true);
        assert_eq!(keys.load(SecretKind::WalletPassword, &stored.id).unwrap().as_deref(), Some("new"));
        assert!(!stored.uri.contains("new"));
        // The wallet taken out of the connection takes its password along.
        again.uri_options = "tls=true".into();
        let stored = save_wallet_form(&mut again, Some(&stored), &keys, true);
        assert_eq!(keys.load(SecretKind::WalletPassword, &stored.id).unwrap(), None);
    }
}

#[test]
fn an_oracle_wallet_password_is_not_written_while_passwords_are_not_saved_and_never_kept_in_the_address() {
    use crate::credentials::{CredentialStore as _, SecretKind};
    let keys = std::sync::Arc::new(connection_ui::MemoryCredentials::default());
    let mut form = wallet_form(WALLET_URI, true);
    let stored = save_wallet_form(&mut form, None, &keys, false);
    assert!(!stored.uri.contains("walletpassword") && !stored.uri.contains("p%40ss"), "{}", stored.uri);
    assert_eq!(keys.load(SecretKind::WalletPassword, &stored.id).unwrap(), None);
}

#[test]
fn the_dialog_connects_with_the_saved_wallet_password_when_the_form_types_none() {
    let keys = std::sync::Arc::new(connection_ui::MemoryCredentials::default());
    let mut form = wallet_form(WALLET_URI, true);
    let stored = save_wallet_form(&mut form, None, &keys, true);
    let uri_of = |form: &ConnectionFormState| {
        let base = engine_connect::records::RuntimeUri::new(form.runtime_uri().unwrap());
        connection_ui::with_saved_wallet_password(base, form, Some(&stored), || keys.clone()).expose_for_test().to_owned()
    };
    let wallet_of = |uri: &str| url::Url::parse(uri).unwrap().query_pairs().find(|(key, _)| key == "walletpassword").map(|(_, value)| value.into_owned());
    // The saved connection as it was saved: the saved wallet password is in the address it connects with.
    let mut again = ConnectionFormState::from_saved(&SavedConnection::from_record(&stored));
    again.password = "tiger".into();
    assert_eq!(wallet_of(&uri_of(&again)).as_deref(), Some("p@ss&w"));
    // One typed in the form is the one used.
    again.uri_options.push_str("&walletpassword=typed");
    assert_eq!(wallet_of(&uri_of(&again)).as_deref(), Some("typed"));
    // The form of another wallet is not the saved connection: its password is not sent along.
    let mut moved = ConnectionFormState::from_saved(&SavedConnection::from_record(&stored));
    moved.password = "tiger".into();
    moved.uri_options = "wallet=%2Felsewhere".into();
    assert_eq!(wallet_of(&uri_of(&moved)), None);
}

#[test]
fn a_connection_saved_by_0_1_16_with_its_wallet_password_in_the_address_connects_and_a_new_one_is_not_asked_twice() {
    use crate::credentials::{CredentialStore as _, SecretKind};
    let keys = std::sync::Arc::new(connection_ui::MemoryCredentials::default());
    let old = engine_storage::connection::SavedConnectionRecord {
        id: uuid::Uuid::new_v4().to_string().to_uppercase(),
        name: "Old".into(),
        uri: "oracle://scott@db.example.com:2484/svc?wallet=%2Fw&walletpassword=old%21pw".into(),
        db_type: crate::connections::DB_TYPE_ORACLE.into(),
        color_hex: "#34C759".into(),
        save_password: true,
        save_proxy_password: false,
        network_settings_json: "{}".into(),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: String::new(),
        overrides_json: String::new(),
    };
    keys.write(SecretKind::Database, &old.id, "tiger").unwrap();
    let connector = engine_connect::connect::Connector::new(std::sync::Arc::new(engine_driver_host::InstalledDriverStore::new(std::env::temp_dir().join("tablex-wallet-test-drivers"))))
        .with_credentials(keys.clone());
    let connect_uri = |record: &engine_storage::connection::SavedConnectionRecord| {
        connector.saved_uri(&SavedConnection::from_record(record)).unwrap().expose_for_test().to_owned()
    };
    let wallet_of = |uri: &str| url::Url::parse(uri).unwrap().query_pairs().find(|(key, _)| key == "walletpassword").map(|(_, value)| value.into_owned());
    // As 0.1.16 saved it: nothing in the store, the address carries it, and it connects as before.
    assert_eq!(wallet_of(&connect_uri(&old)).as_deref(), Some("old!pw"));
    // Opened and saved again, the password moves into the store, and the connection still connects with it.
    let mut form = ConnectionFormState::from_saved(&SavedConnection::from_record(&old));
    let moved = save_wallet_form(&mut form, Some(&old), &keys, true);
    assert!(!moved.uri.contains("walletpassword") && !moved.uri.contains("old"), "{}", moved.uri);
    assert_eq!(keys.load(SecretKind::WalletPassword, &moved.id).unwrap().as_deref(), Some("old!pw"));
    assert_eq!(wallet_of(&connect_uri(&moved)).as_deref(), Some("old!pw"));
}

#[test]
fn an_oracle_wallet_password_typed_for_this_run_is_used_instead_of_a_saved_one_and_is_never_written() {
    use crate::credentials::{CredentialStore as _, SecretKind};
    let keys = std::sync::Arc::new(connection_ui::MemoryCredentials::default());
    let session = engine_connect::session_passwords::SessionPasswords::default();
    let record = engine_storage::connection::SavedConnectionRecord {
        id: uuid::Uuid::new_v4().to_string().to_uppercase(),
        name: "Wallet".into(),
        uri: "oracle://scott@db.example.com:2484/svc?wallet=%2Fw".into(),
        db_type: crate::connections::DB_TYPE_ORACLE.into(),
        color_hex: "#34C759".into(),
        save_password: false,
        save_proxy_password: false,
        network_settings_json: "{}".into(),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: String::new(),
        overrides_json: String::new(),
    };
    let saved = SavedConnection::from_record(&record);
    let connector = engine_connect::connect::Connector::new(std::sync::Arc::new(engine_driver_host::InstalledDriverStore::new(std::env::temp_dir().join("tablex-wallet-test-drivers"))))
        .with_credentials(keys.clone())
        .with_session_passwords(session.clone());
    let wallet_of = |connector: &engine_connect::connect::Connector| {
        let uri = connector.saved_uri(&saved).unwrap();
        url::Url::parse(uri.expose_for_test()).unwrap().query_pairs().find(|(key, _)| key == "walletpassword").map(|(_, value)| value.into_owned())
    };
    let wallet_key = engine_connect::session_passwords::wallet_key(&saved.id.to_string());
    assert_eq!(wallet_of(&connector), None);
    session.set(&wallet_key, "typed 1");
    assert_eq!(wallet_of(&connector).as_deref(), Some("typed 1"));
    keys.write(SecretKind::WalletPassword, &record.id, "saved").unwrap();
    assert_eq!(wallet_of(&connector).as_deref(), Some("typed 1"), "the one typed for this run wins");
    session.clear(&wallet_key);
    assert_eq!(wallet_of(&connector).as_deref(), Some("saved"));
}

#[test]
fn removing_the_wallet_from_a_connection_deletes_its_saved_password_also_while_passwords_are_not_saved() {
    use crate::credentials::{CredentialStore as _, SecretKind};
    for saving in [true, false] {
        let keys = std::sync::Arc::new(connection_ui::MemoryCredentials::default());
        let mut form = wallet_form(WALLET_URI, true);
        let stored = save_wallet_form(&mut form, None, &keys, true);
        assert!(keys.load(SecretKind::WalletPassword, &stored.id).unwrap().is_some());
        let mut again = ConnectionFormState::from_saved(&SavedConnection::from_record(&stored));
        again.uri_options = "tls=true".into();
        let stored = save_wallet_form(&mut again, Some(&stored), &keys, saving);
        assert_eq!(keys.load(SecretKind::WalletPassword, &stored.id).unwrap(), None, "saving={saving}");
    }
}

#[gpui::test]
fn a_locked_wallet_asks_for_its_password_once_and_other_failures_do_not(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = sidebar_test_app(cx);
    settle(visual);
    let id = uuid::Uuid::new_v4();
    let saved = SavedConnection {
        id,
        name: "wallet-db".into(),
        uri: "oracle://scott@db.example.com:2484/svc?wallet=%2Fw".into(),
        kind: ConnectionKind::Oracle,
        save_password: false,
        is_pinned: false,
        disabled: false,
        ssh_tunnel: false,
        preset: None,
    };
    let key = id.to_string();
    let wallet_key = engine_connect::session_passwords::wallet_key(&key);
    let fail = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, text: &str| {
        let (saved, text, key) = (saved.clone(), text.to_owned(), key.clone());
        app.update(visual, |this, cx| {
            this.saved_connections.push(saved.clone());
            let attempt = this.sessions.begin_connect(&key).expect("a connect starts");
            this.handle_connect_failure(saved, None, attempt, engine_connect::tunnel::ssh::ConnectFailure::Message(text), cx);
        });
        settle(visual);
    };
    let asked = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| this.tunnel_ui.opened_dialogs.iter().filter(|name| **name == "wallet-password").count())
    };
    let locked = "password for wallet file ewallet.pem is missing or invalid: decryption error";
    fail(&app, visual, "ORA-01017: invalid username/password");
    assert_eq!(asked(&app, visual), 0, "another failure is only shown");
    app.update(visual, |this, _| this.sessions.disconnect(&key));
    fail(&app, visual, locked);
    assert_eq!(asked(&app, visual), 1);
    // The one typed for this run was wrong: the failure stands, nobody is asked in a loop.
    app.update(visual, |this, _| {
        this.sessions.disconnect(&key);
        this.keep_typed_wallet_password(&saved, "typed", false);
        assert!(this.connection_ui.session_passwords.contains(&wallet_key));
    });
    fail(&app, visual, locked);
    assert_eq!(asked(&app, visual), 1);
}

#[gpui::test]
fn the_wallet_password_typed_in_the_prompt_is_saved_only_when_asked(cx: &mut TestAppContext) {
    use crate::credentials::{CredentialStore as _, SecretKind};
    let (app, visual) = sidebar_test_app(cx);
    let keys = std::sync::Arc::new(connection_ui::MemoryCredentials::default());
    let id = uuid::Uuid::new_v4();
    let saved = SavedConnection { id, name: "w".into(), uri: "oracle://u@h:1/s?wallet=%2Fw".into(), kind: ConnectionKind::Oracle, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None };
    let for_app: std::sync::Arc<dyn crate::credentials::CredentialStore + Send + Sync> = keys.clone();
    app.update(visual, |this, _| {
        this.connection_ui.credentials = for_app;
        this.keep_typed_wallet_password(&saved, "once", false);
    });
    assert_eq!(keys.load(SecretKind::WalletPassword, &id.to_string().to_uppercase()).unwrap(), None);
    app.update(visual, |this, _| this.keep_typed_wallet_password(&saved, "kept", true));
    assert_eq!(keys.load(SecretKind::WalletPassword, &id.to_string().to_uppercase()).unwrap().as_deref(), Some("kept"));
}

#[gpui::test]
fn the_last_button_of_a_config_row_keeps_clear_of_the_dialogs_scrollbar(cx: &mut TestAppContext) {
    let (app, cx) = scenario_dialog_app(cx);
    cx.update(|window, cx| app.update(cx, |this, cx| this.open_connection_dialog(None, window, cx)));
    dialog_click(cx, "connection-picker-category-lightweight");
    dialog_click(cx, "connection-picker-sqlite");
    dialog_click(cx, "connection-picker-next");
    set_scrollbar_mode(cx, gpui_component::scroll::ScrollbarMode::Always);
    cx.simulate_resize(gpui::size(px(1100.0), px(540.0)));
    dialog_settle(cx);
    let body = cx.debug_bounds("connection-config-body").expect("the form's scroll area");
    let content = cx.debug_bounds("connection-config-content").expect("the form");
    assert!(content.size.height > body.size.height, "the form overflows: {content:?} in {body:?}");
    assert!(!cx.did_prompt_for_new_path());
    click_right_edge(cx, "connection-new-file");
    assert!(cx.did_prompt_for_new_path(), "New asked for the file's name");
}
