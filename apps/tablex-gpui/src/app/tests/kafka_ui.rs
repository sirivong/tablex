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
    // The keyboard gets the same answer as the buttons that are not there: nothing opens, the status says why.
    let expected = t!("app_text.kafka_messages_are_not_edited").into_owned();
    app.update(visual, |this, cx| {
        this.select_grid_cell(tab, CellPosition { row: 0, column: 0 });
        assert!(this.refuse_read_only_edit(tab, cx));
    });
    assert_eq!(app.read_with(visual, |this, _| this.view(tab).detail_ui.error.clone()), Some(expected.clone()));
    app.update(visual, |this, _| this.view_mut(tab).detail_ui.error = None);
    visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.confirm_delete_selected_row(tab, window, cx);
        });
    });
    assert_eq!(app.read_with(visual, |this, _| this.view(tab).detail_ui.error.clone()), Some(expected.clone()), "Delete");
    app.update(visual, |this, _| this.view_mut(tab).detail_ui.error = None);
    visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.open_insert_row_editor(tab, window, cx);
        });
    });
    assert_eq!(app.read_with(visual, |this, _| this.view(tab).detail_ui.error.clone()), Some(expected), "Insert");
    assert!(!visual.debug_bounds("insert-row-dialog").is_some());
}

#[gpui::test]
fn a_double_click_on_a_message_cell_opens_no_editor_and_says_why(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_header_app(cx);
    make_fixture_kafka(&app, visual);
    visual.update(|window, cx| {
        app.update(cx, |this, cx| this.begin_inline_edit(tab, 0, 0, window, cx));
    });
    settle(visual);
    assert_eq!(
        app.read_with(visual, |this, _| this.view(tab).detail_ui.error.clone()),
        Some(t!("app_text.kafka_messages_are_not_edited").into_owned())
    );
    assert!(app.read_with(visual, |this, _| this.view(tab).grid_ui.inline_edit.is_none()));
}
