// Settings tab proofs with real clicks, keys and dialogs. The app is built on
// the production theme and asset-less test platform; every persisted file lives
// in a temp dir, never in the user's config folder.

use crate::settings::registry;
use crate::settings::{AiProvider, RunScope, Settings};

fn settings_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual) = sidebar_test_app(cx);
    visual.update(|_, cx| {
        actions::bind_keys(cx);
        // Dialogs close at once, so focus is back on the page when they are gone.
        cx.set_reduce_motion(true);
    });
    // Tall enough that every row of the longest page is on screen (the Connection Types editor with its
    // "Ask before agent changes" row is the longest).
    visual.simulate_resize(gpui::size(gpui::px(1300.0), gpui::px(3000.0)));
    visual.update(|window, _| window.activate_window());
    settle(visual);
    (app, visual)
}

fn settings_temp_path() -> std::path::PathBuf {
    std::env::temp_dir()
        .join(format!("tablex-settings-ui-{}", uuid::Uuid::new_v4()))
        .join("settings.json")
}

fn click(visual: &mut gpui::VisualTestContext, selector: String) {
    click_debug_button(visual, leak(selector));
    settle(visual);
}

fn rendered(visual: &mut gpui::VisualTestContext, selector: String) -> bool {
    visual.debug_bounds(leak(selector)).is_some()
}

fn active_kind(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
) -> Option<TabKind> {
    app.read_with(visual, |this, _| {
        this.workspace.active_tab().map(|tab| tab.kind)
    })
}

fn open_settings_page(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    click(visual, "open-settings".into());
    assert_eq!(active_kind(app, visual), Some(TabKind::Settings));
}

fn draft_of(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Settings {
    app.read_with(visual, |this, _| {
        this.settings_ui.page.as_ref().expect("page").draft.clone()
    })
}

fn applied(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Settings {
    app.read_with(visual, |this, _| (**this.settings()).clone())
}

fn settings_nav(visual: &mut gpui::VisualTestContext, key: &str) {
    click(visual, format!("settings-nav-{key}"));
}

fn toggle_setting(visual: &mut gpui::VisualTestContext, id: &str) {
    click(visual, format!("setting-control-{id}"));
}

#[gpui::test]
fn the_about_page_has_a_sponsor_link(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "about");
    assert!(rendered(visual, "settings-about".into()));
    click(visual, "settings-about-sponsor".into());
    assert_eq!(visual.cx.opened_url().as_deref(), Some(super::welcome::SPONSOR_URL));
}

#[gpui::test]
fn the_title_bar_heart_is_the_last_button_and_opens_the_sponsor_page(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (_app, visual) = settings_app(cx);
    let heart = visual.debug_bounds("title-sponsor-button").expect("the Sponsor button");
    let updates = visual.debug_bounds("title-updates-button").expect("the Updates button");
    let theme = visual.debug_bounds("title-theme-button").expect("the theme button");
    assert_eq!(heart.size, theme.size, "the same size as the theme button");
    assert_eq!(heart.center().y, theme.center().y, "the same bar");
    assert!(updates.right() <= theme.left() && theme.right() <= heart.left(), "updates, theme, heart, from left to right");
    assert_eq!(visual.cx.opened_url(), None);
    click(visual, "title-sponsor-button".into());
    assert_eq!(visual.cx.opened_url().as_deref(), Some(super::welcome::SPONSOR_URL));
}

#[gpui::test]
fn settings_open_from_the_gear_the_shortcut_and_the_palette(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    assert_ne!(active_kind(&app, visual), Some(TabKind::Settings));

    // Gear in the title bar.
    open_settings_page(&app, visual);
    assert!(rendered(visual, "settings-page".into()));
    assert!(rendered(visual, "settings-footer".into()));
    for page in [
        "appearance",
        "editor",
        "results",
        "query",
        "navigation",
        "drivers",
        "about",
    ] {
        assert!(
            rendered(visual, format!("settings-nav-{page}")),
            "{page} in the nav"
        );
    }
    // Opening again reuses the singleton tab.
    open_settings_page(&app, visual);
    let tabs = app.read_with(visual, |this, _| {
        this.workspace
            .tabs()
            .iter()
            .filter(|tab| tab.kind == TabKind::Settings)
            .count()
    });
    assert_eq!(tabs, 1);

    // Close it (nothing pending), reopen with the shortcut.
    click(visual, "settings-close".into());
    assert_ne!(active_kind(&app, visual), Some(TabKind::Settings));
    assert!(
        app.read_with(visual, |this, _| this.settings_ui.page.is_none()),
        "the draft goes with the tab"
    );
    visual.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-,"
    } else {
        "ctrl-,"
    });
    settle(visual);
    assert_eq!(
        active_kind(&app, visual),
        Some(TabKind::Settings),
        "secondary-, opens Settings"
    );
    click(visual, "settings-close".into());

    // Command palette.
    visual.simulate_keystrokes("secondary-k");
    settle(visual);
    visual.simulate_input("Settings");
    settle(visual);
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(
        active_kind(&app, visual),
        Some(TabKind::Settings),
        "the palette lists Settings"
    );
}

#[gpui::test]
fn an_edit_is_a_draft_until_apply_and_apply_publishes_it(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let path = settings_temp_path();
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");

    // Nothing to apply yet.
    assert!(rendered(visual, "setting-editor.soft_wrap".into()));
    toggle_setting(visual, "editor.soft_wrap");
    assert!(draft_of(&app, visual).editor.soft_wrap, "the draft changed");
    assert!(!applied(&app, visual).editor.soft_wrap, "the app did not");
    assert!(app.read_with(visual, |this, _| this.settings_dirty()));

    // An editor that already exists follows on Apply.
    let tab = app.update(visual, |this, cx| {
        let tab = this.workspace.open_query_tab("Script");
        cx.notify();
        tab
    });
    visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.editor_for_tab(tab, window, cx);
        });
    });
    app.update(visual, |this, _| this.workspace.open_settings_tab());
    settle(visual);
    let before = app.read_with(visual, |this, _| this.settings_ui.editors_reconfigured);
    click(visual, "settings-apply".into());
    assert!(
        applied(&app, visual).editor.soft_wrap,
        "Apply publishes the draft"
    );
    assert!(!app.read_with(visual, |this, _| this.settings_dirty()));
    assert!(
        app.read_with(visual, |this, _| this.settings_ui.editors_reconfigured) > before,
        "the open editor was reconfigured in place"
    );

    // The page stays open after Apply and the modified marker is gone.
    assert_eq!(active_kind(&app, visual), Some(TabKind::Settings));
    // Persisted after the debounce, off the UI thread.
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "the settings file", |_| path.exists());
    let saved = crate::settings::store::load(&path, &crate::settings::store::Legacy::default());
    assert!(saved.settings.editor.soft_wrap);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn apply_and_close_applies_then_closes(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");
    toggle_setting(visual, "editor.line_numbers");
    assert!(!draft_of(&app, visual).editor.line_numbers);
    click(visual, "settings-apply-close".into());
    assert!(!applied(&app, visual).editor.line_numbers);
    assert_ne!(active_kind(&app, visual), Some(TabKind::Settings));
    assert!(app.read_with(visual, |this, _| this.settings_ui.page.is_none()));
}

#[gpui::test]
fn closing_with_pending_changes_asks_and_discard_throws_the_draft_away(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");
    toggle_setting(visual, "editor.soft_wrap");

    // Close button: the dialog appears, Cancel keeps everything.
    click(visual, "settings-close".into());
    assert!(
        rendered(visual, "settings-discard-body".into()),
        "Discard changes? is asked"
    );
    click(visual, "settings-discard-cancel".into());
    assert_eq!(active_kind(&app, visual), Some(TabKind::Settings));
    assert!(
        draft_of(&app, visual).editor.soft_wrap,
        "Cancel keeps the draft"
    );

    // Escape asks as well; Discard closes and nothing was applied.
    let in_page = visual.update(|window, cx| {
        app.read(cx)
            .settings_ui
            .page
            .as_ref()
            .unwrap()
            .focus
            .contains_focused(window, cx)
    });
    assert!(in_page, "the page has focus again once the dialog is gone");
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(
        rendered(visual, "settings-discard-body".into()),
        "Escape with pending changes asks"
    );
    click(visual, "settings-discard-confirm".into());
    assert_ne!(active_kind(&app, visual), Some(TabKind::Settings));
    assert!(!applied(&app, visual).editor.soft_wrap);
    assert!(app.read_with(visual, |this, _| this.settings_ui.page.is_none()));

    // Reopening starts from the applied values.
    open_settings_page(&app, visual);
    assert!(!draft_of(&app, visual).editor.soft_wrap);
    // The tab's own close button asks too.
    settings_nav(visual, "editor");
    toggle_setting(visual, "editor.soft_wrap");
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    visual.update(|window, cx| app.update(cx, |this, cx| this.confirm_close_tab(tab, window, cx)));
    settle(visual);
    assert!(rendered(visual, "settings-discard-body".into()));
    click(visual, "settings-discard-cancel".into());
}

#[gpui::test]
fn reset_to_default_reset_section_and_reset_defaults_edit_the_draft(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");
    assert!(
        !rendered(visual, "setting-reset-editor.soft_wrap".into()),
        "no reset at the default"
    );

    toggle_setting(visual, "editor.soft_wrap");
    toggle_setting(visual, "editor.line_numbers");
    assert!(
        rendered(visual, "setting-reset-editor.soft_wrap".into()),
        "a changed value offers its reset"
    );

    // One setting.
    click(visual, "setting-reset-editor.soft_wrap".into());
    let draft = draft_of(&app, visual);
    assert!(!draft.editor.soft_wrap && !draft.editor.line_numbers);
    assert!(!rendered(visual, "setting-reset-editor.soft_wrap".into()));

    // The section.
    click(visual, "settings-reset-section-editor".into());
    assert_eq!(draft_of(&app, visual).editor, Settings::default().editor);

    // Everything, across sections; the app itself never moved.
    toggle_setting(visual, "editor.soft_wrap");
    settings_nav(visual, "results");
    toggle_setting(visual, "results.right_align_numbers");
    click(visual, "settings-reset-defaults".into());
    assert_eq!(draft_of(&app, visual), Settings::default());
    assert_eq!(applied(&app, visual), Settings::default());
    assert!(!app.read_with(visual, |this, _| this.settings_dirty()));
}

#[gpui::test]
fn search_finds_a_setting_by_its_english_name_in_vietnamese_and_chinese(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    for (locale, own) in [
        (crate::i18n::Locale::Vi, "Chữ hiện cho NULL"),
        (crate::i18n::Locale::Zh, "NULL 显示文本"),
    ] {
        crate::i18n::set(locale);
        app.update(visual, |this, cx| {
            let page = this.settings_ui.page.as_ref().unwrap();
            assert!(page.search_text(cx).is_empty());
        });
        // The English name, in any case, over the typed box: found; a neighbour is not.
        let search = visual.debug_bounds("settings-search").expect("search box");
        visual.simulate_click(search.center(), Default::default());
        visual.simulate_input("NULL display");
        settle(visual);
        assert!(rendered(visual, "setting-results.null_text".into()), "{locale:?}: the English title finds it");
        assert!(!rendered(visual, "setting-editor.soft_wrap".into()), "{locale:?}: other settings stay out");
        // The English description and the English page name find rows too.
        visual.simulate_keystrokes("secondary-a backspace");
        visual.simulate_input("Wrap long lines");
        settle(visual);
        assert!(rendered(visual, "setting-editor.soft_wrap".into()), "{locale:?}: the English description finds it");
        // The interface language still finds it by its own text.
        visual.simulate_keystrokes("secondary-a backspace");
        visual.simulate_input(own);
        settle(visual);
        assert!(rendered(visual, "setting-results.null_text".into()), "{locale:?}: its own text finds it");
        visual.simulate_keystrokes("secondary-a backspace");
        settle(visual);
    }
    crate::i18n::set(crate::i18n::Locale::En);
}

#[gpui::test]
fn search_filters_every_page_then_jumps_to_and_highlights_the_row(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    let search = visual.debug_bounds("settings-search").expect("search box");
    visual.simulate_click(search.center(), Default::default());
    visual.simulate_input("NULL DISPLAY");
    settle(visual);

    // Case-insensitive over title / description / section; other rows are gone.
    assert!(rendered(visual, "setting-results.null_text".into()));
    assert!(!rendered(visual, "setting-editor.soft_wrap".into()));
    assert!(rendered(visual, "settings-result-count".into()));

    // The result names its page; clicking jumps there and highlights the row.
    click(visual, "setting-goto-results.null_text".into());
    app.read_with(visual, |this, cx| {
        let page = this.settings_ui.page.as_ref().unwrap();
        assert!(page.is_on_section(registry::Section::Results));
        assert_eq!(page.highlighted(), Some("results.null_text"));
        assert!(
            page.search_text(cx).is_empty(),
            "the search box is cleared by the jump"
        );
    });
    assert!(rendered(visual, "setting-results.null_text".into()));
    assert!(
        rendered(visual, "setting-results.page_size".into()),
        "the whole page is back"
    );

    // Section names match too; Enter jumps to the first result.
    let search = visual.debug_bounds("settings-search").unwrap();
    visual.simulate_click(search.center(), Default::default());
    visual.simulate_input("navigation");
    settle(visual);
    assert!(rendered(visual, "setting-navigation.restore_tabs".into()));
    visual.simulate_keystrokes("enter");
    settle(visual);
    app.read_with(visual, |this, _| {
        let page = this.settings_ui.page.as_ref().unwrap();
        assert!(page.is_on_section(registry::Section::Navigation));
        assert!(page
            .highlighted()
            .is_some_and(|id| id.starts_with("navigation.")));
    });
}

#[gpui::test]
fn numbers_validate_inline_and_keep_the_last_valid_value(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");
    let input = visual
        .debug_bounds("setting-control-editor.tab_size")
        .expect("tab size input");
    visual.simulate_click(input.center(), Default::default());
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("99");
    settle(visual);

    assert!(
        rendered(visual, "setting-error-editor.tab_size".into()),
        "out of range shows an inline error"
    );
    // "9" (typed first) was valid; "99" is not, and the draft keeps the 9.
    assert_eq!(
        draft_of(&app, visual).editor.tab_size,
        9,
        "the last valid value stays"
    );
    let apply = app.read_with(visual, |this, _| {
        this.settings_ui.page.as_ref().unwrap().has_errors()
    });
    assert!(apply, "Apply is blocked while a value is invalid");
    click(visual, "settings-apply".into());
    assert_eq!(
        applied(&app, visual).editor.tab_size,
        2,
        "an invalid draft is never applied"
    );
    assert!(
        app.read_with(visual, |this, _| this.settings_dirty()),
        "the valid part of the draft is still pending"
    );

    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("4");
    settle(visual);
    assert!(!rendered(visual, "setting-error-editor.tab_size".into()));
    assert_eq!(draft_of(&app, visual).editor.tab_size, 4);
    click(visual, "settings-apply".into());
    assert_eq!(applied(&app, visual).editor.tab_size, 4);
}

#[gpui::test]
fn a_dropdown_opens_selects_updates_the_draft_and_reopens_on_the_new_value(
    cx: &mut TestAppContext,
) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");
    assert_eq!(draft_of(&app, visual).editor.run_scope, RunScope::Current);

    // Open, move to the last option ("Whole script"), confirm.
    click(visual, "setting-control-editor.run_scope".into());
    visual.simulate_keystrokes("down down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).editor.run_scope, RunScope::All);
    assert_eq!(
        applied(&app, visual).editor.run_scope,
        RunScope::Current,
        "still a draft"
    );
    assert!(rendered(visual, "setting-reset-editor.run_scope".into()));

    // Reopening shows the chosen option as selected.
    app.read_with(visual, |this, cx| {
        let select = this
            .settings_ui
            .page
            .as_ref()
            .unwrap()
            .select_for_test("editor.run_scope");
        assert_eq!(
            select
                .read(cx)
                .selected_value()
                .map(|label| label.to_string()),
            Some("Whole script".to_string())
        );
    });
    click(visual, "setting-control-editor.run_scope".into());
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert_eq!(
        draft_of(&app, visual).editor.run_scope,
        RunScope::All,
        "dismissal changes nothing"
    );

    // Resetting the row moves the select back too.
    click(visual, "setting-reset-editor.run_scope".into());
    app.read_with(visual, |this, cx| {
        let select = this
            .settings_ui
            .page
            .as_ref()
            .unwrap()
            .select_for_test("editor.run_scope");
        assert_eq!(
            select
                .read(cx)
                .selected_value()
                .map(|label| label.to_string()),
            Some("Current statement".to_string())
        );
    });
}

#[gpui::test]
fn settings_survive_a_relaunch_and_a_changed_value_reaches_the_grid_display(
    cx: &mut TestAppContext,
) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let path = settings_temp_path();
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    open_settings_page(&app, visual);
    settings_nav(visual, "results");
    // Type a NULL text into the text input and apply.
    let input = visual
        .debug_bounds("setting-control-results.null_text")
        .expect("null text input");
    visual.simulate_click(input.center(), Default::default());
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("\u{2205}");
    settle(visual);
    assert_eq!(draft_of(&app, visual).results.null_text, "\u{2205}");
    assert_eq!(
        app.read_with(visual, |this, _| this.grid_display.null_text.to_string()),
        "NULL"
    );
    click(visual, "settings-apply".into());
    assert_eq!(
        app.read_with(visual, |this, _| this.grid_display.null_text.to_string()),
        "\u{2205}"
    );

    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "the settings file", |_| path.exists());

    // "Relaunch": the settings are read back from the same file.
    app.update(visual, |this, cx| {
        *this.settings = std::sync::Arc::new(Settings::default());
        this.settings_ui.path = Some(path.clone());
        this.init_settings(cx);
    });
    assert_eq!(
        app.read_with(visual, |this, _| this.settings.results.null_text.clone()),
        "\u{2205}",
        "the value came back from disk"
    );
    assert_eq!(
        app.read_with(visual, |this, _| this.grid_display.null_text.to_string()),
        "\u{2205}"
    );
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn the_fps_counter_follows_its_setting(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    for show in [true, false, true] {
        let mut next = applied(&app, visual);
        next.appearance.show_fps = show;
        visual.update(|window, cx| {
            app.update(cx, |this, cx| this.apply_settings(next, Some(window), cx))
        });
        settle(visual);
        assert_eq!(rendered(visual, "status-fps".into()), show);
    }
}

#[gpui::test]
fn the_unsaved_script_check_follows_its_setting(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let tab = app.update(visual, |this, cx| {
        let tab = this.workspace.open_query_tab("Draft");
        this.workspace.tab_mut(tab).unwrap().sql = "select 1".into();
        cx.notify();
        tab
    });
    assert!(app.read_with(visual, |this, _| this.is_unsaved_script(tab)));

    // Off (the default): closing just closes.
    visual.update(|window, cx| app.update(cx, |this, cx| this.confirm_close_tab(tab, window, cx)));
    settle(visual);
    assert!(app.read_with(visual, |this, _| this.workspace.tab(tab).is_none()));

    // On: closing asks first; confirming closes.
    let tab = app.update(visual, |this, cx| {
        let mut next = (**this.settings).clone();
        next.editor.confirm_unsaved_close = true;
        this.apply_settings(next, None, cx);
        let tab = this.workspace.open_query_tab("Draft");
        this.workspace.tab_mut(tab).unwrap().sql = "select 2".into();
        tab
    });
    visual.update(|window, cx| app.update(cx, |this, cx| this.confirm_close_tab(tab, window, cx)));
    settle(visual);
    assert!(rendered(visual, "unsaved-script-body".into()));
    assert!(app.read_with(visual, |this, _| this.workspace.tab(tab).is_some()));
    // A saved script is not asked about.
    app.update(visual, |this, _| {
        this.settings_ui
            .saved_scripts
            .insert(tab, "select 2".into());
        assert!(!this.is_unsaved_script(tab));
    });
}

#[gpui::test]
fn run_executes_the_setting_scope(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let script = "select 1;\nselect 2;\nselect 3";
    let tab = app.update(visual, |this, cx| {
        let tab = this.workspace.open_query_tab("Scope");
        this.workspace.tab_mut(tab).unwrap().sql = script.into();
        cx.notify();
        tab
    });
    visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            let editor = this.editor_for_tab(tab, window, cx);
            editor.update(cx, |state, cx| {
                state.set_value(script, window, cx);
                // Cursor inside "select 2".
                state.set_cursor_position(gpui_component::input::Position::new(1, 3), window, cx);
            });
        });
    });
    let run = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, cx| {
            this.sql_in_run_scope(tab, script.to_string(), None, cx)
        })
    };
    // The default runs the statement at the cursor (Run Script runs the whole script).
    assert_eq!(run(&app, visual), "select 2");

    let scope =
        |value: RunScope, app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
            let mut next = applied(app, visual);
            next.editor.run_scope = value;
            app.update(visual, |this, cx| this.apply_settings(next, None, cx));
        };
    scope(RunScope::Current, &app, visual);
    assert_eq!(run(&app, visual), "select 2");
    scope(RunScope::Selection, &app, visual);
    assert_eq!(run(&app, visual), script, "no selection: everything");

    // A selection is preferred by Selection and Current, ignored by All.
    visual.update(|_window, cx| {
        app.update(cx, |this, cx| {
            let editor = this.query_editors.by_tab[&tab].clone();
            editor.update(cx, |state, cx| {
                state.set_selected_range(0..8, cx);
            });
        });
    });
    assert_eq!(run(&app, visual), "select 1");
    scope(RunScope::Current, &app, visual);
    assert_eq!(run(&app, visual), "select 1");
    scope(RunScope::All, &app, visual);
    assert_eq!(run(&app, visual), script);
}

#[gpui::test]
fn turning_the_dangerous_statement_confirmation_off_runs_the_statement_without_asking(
    cx: &mut TestAppContext,
) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.app.update(rig.visual, |this, cx| {
        let mut next = (**this.settings).clone();
        next.editor.confirm_dangerous = false;
        this.apply_settings(next, None, cx);
    });
    rig.run("DELETE FROM items");
    rig.wait_status("the unconfirmed DELETE", |status| {
        matches!(status, crate::query::QueryStatus::Ready { .. })
    });
    assert!(
        rig.visual.debug_bounds("sql-confirm-run").is_none(),
        "no dialog was shown"
    );
    assert_eq!(
        db.sql("SELECT count(*) FROM items"),
        "0",
        "the driver's refusal was answered"
    );
}

#[gpui::test]
fn the_query_timeout_cancels_a_run_that_outlives_it(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.app.update(rig.visual, |this, cx| {
        let mut next = (**this.settings).clone();
        next.query.query_timeout_secs = 1;
        this.apply_settings(next, None, cx);
    });
    rig.run(LONG_QUERY);
    settle(rig.visual);
    std::thread::sleep(std::time::Duration::from_millis(150));
    // Time passes (the test clock only moves when told to).
    rig.visual
        .executor()
        .advance_clock(std::time::Duration::from_secs(2));
    rig.wait_status("the timed-out run", |status| {
        matches!(status, crate::query::QueryStatus::Failed(message) if message.contains("timed out after 1 s"))
    });
    assert!(
        !rig.operation_registered(),
        "the driver operation was cancelled and released"
    );
    rig.wait_driver_idle();
    // A run that finishes inside the limit is left alone.
    rig.app.update(rig.visual, |this, cx| {
        let mut next = (**this.settings).clone();
        next.query.query_timeout_secs = 60;
        this.apply_settings(next, None, cx);
    });
    rig.run("SELECT 1");
    rig.wait_status("a fast query", |status| {
        matches!(status, crate::query::QueryStatus::Ready { .. })
    });
}

#[gpui::test]
fn a_new_tab_uses_the_default_page_size_setting(cx: &mut TestAppContext) {
    let (app, visual) = settings_app(cx);
    app.update(visual, |this, cx| {
        let mut next = (**this.settings).clone();
        next.results.page_size = 50;
        this.apply_settings(next, None, cx);
        let tab = this.workspace.open_query_tab("Paged");
        assert_eq!(this.workspace.tab(tab).unwrap().output_limit, 50);
        assert_eq!(
            this.workspace.runtime(tab).unwrap().pagination.page_size(),
            50
        );
    });
}

#[gpui::test]
fn restore_tabs_on_start_honours_none_and_pinned(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    use crate::settings::RestoreTabs;
    let dir = std::env::temp_dir().join(format!("tablex-restore-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let session_path = dir.join("session.json");
    let (app, visual) = settings_app(cx);
    app.update(visual, |this, _| {
        this.workspace.open_query_tab("Loose");
        let pinned = this.workspace.open_query_tab("Pinned");
        this.workspace.tab_mut(pinned).unwrap().is_pinned = true;
        this.workspace.normalize();
        let bytes = crate::gpui_session::encode(&this.workspace.snapshot()).unwrap();
        crate::gpui_session::save(&session_path, &bytes).unwrap();
    });
    let titles = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| {
            this.workspace
                .tabs()
                .iter()
                .map(|tab| tab.title.clone())
                .collect::<Vec<_>>()
        })
    };
    for (mode, expected) in [
        (RestoreTabs::All, vec!["Pinned", "Welcome", "Loose"]),
        (RestoreTabs::Pinned, vec!["Pinned", "Welcome"]),
        (RestoreTabs::None, vec!["Welcome"]),
    ] {
        let (app, visual) = (&app, &mut *visual);
        app.update(visual, |this, cx| {
            // A fresh workspace, as at startup.
            for id in this
                .workspace
                .tabs()
                .iter()
                .map(|tab| tab.id)
                .collect::<Vec<_>>()
            {
                this.close_tab(id, cx);
            }
            this.workspace.open_welcome_tab();
            this.shell.closed_tabs.clear();
            let mut next = (**this.settings).clone();
            next.navigation.restore_tabs = mode;
            *this.settings = std::sync::Arc::new(next);
            this.shell.session.path = Some(session_path.clone());
            this.restore_workspace_session(false, |_, _| {}, cx);
        });
        let mut got = titles(app, visual);
        got.sort();
        let mut want: Vec<String> = expected.iter().map(|title| title.to_string()).collect();
        want.sort();
        assert_eq!(got, want, "{mode:?}");
        // The tabs the pinned-only start left out were not closed by the user.
        assert!(app.read_with(visual, |this, _| this.shell.closed_tabs.is_empty()), "{mode:?}: nothing to reopen");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn the_drivers_page_surfaces_developer_mode_and_the_driver_manager(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "drivers");
    assert!(rendered(visual, "settings-developer-mode".into()));
    click(visual, "settings-open-driver-manager".into());
    assert_eq!(active_kind(&app, visual), Some(TabKind::DriverManager));
}

#[gpui::test]
fn the_title_bar_names_the_app_version_and_the_active_tab(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let title = visual.debug_bounds("window-title").expect("centred title");
    let gear = visual.debug_bounds("open-settings").expect("gear");
    let assistant = visual.debug_bounds("global-assistant").expect("the Assistant button");
    let theme = visual.debug_bounds("title-theme-button").expect("the theme button");
    assert!(title.right() <= theme.left(), "title sits left of the theme button");
    // Settings sits in the toolbar row, right of Assistant, below the title bar.
    assert_eq!(assistant.center().y, gear.center().y, "the toolbar row");
    assert!(assistant.right() <= gear.left(), "right of Assistant");
    assert!(gear.top() >= title.bottom(), "below the title bar");
    // The title bar carries no editor actions.
    for gone in ["add-query", "run-query", "query-history"] {
        assert!(
            visual.debug_bounds(gone).is_none(),
            "{gone} is not in the title bar"
        );
    }
    assert_eq!(title.center().y, theme.center().y, "same bar");
    let version = concat!("tablex ", env!("CARGO_PKG_VERSION"));
    click(visual, "open-settings".into());
    let (shown, os_title) = app.read_with(visual, |this, _| {
        (this.window_title(), this.shell.window_title.clone())
    });
    assert_eq!(shown.as_ref(), format!("{version} - Settings"));
    assert_eq!(
        os_title, shown,
        "the OS window title follows the active tab"
    );
    app.update(visual, |this, cx| {
        let ids: Vec<u64> = this.workspace.tabs().iter().map(|tab| tab.id).collect();
        for id in ids {
            this.workspace.close_tab(id);
        }
        cx.notify();
    });
    settle(visual);
    let (shown, os_title) = app.read_with(visual, |this, _| {
        (this.window_title(), this.shell.window_title.clone())
    });
    assert_eq!((shown.as_ref(), os_title.as_ref()), (version, version));
}

#[gpui::test]
fn the_global_toolbar_opens_the_driver_manager_next_to_data_transfer(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let transfer = visual
        .debug_bounds("global-transfer")
        .expect("Data Transfer button");
    let manager = visual
        .debug_bounds("global-driver-manager")
        .expect("Driver Manager button");
    assert!(
        manager.left() >= transfer.right(),
        "Driver Manager sits right of Data Transfer"
    );
    assert_eq!(manager.center().y, transfer.center().y, "same toolbar row");
    click(visual, "global-driver-manager".into());
    assert_eq!(active_kind(&app, visual), Some(TabKind::DriverManager));
    // A second click focuses the same tab instead of opening another one.
    click(visual, "open-settings".into());
    click(visual, "global-driver-manager".into());
    let managers = app.read_with(visual, |this, _| {
        this.workspace
            .tabs()
            .iter()
            .filter(|tab| tab.kind == TabKind::DriverManager)
            .count()
    });
    assert_eq!(
        (active_kind(&app, visual), managers),
        (Some(TabKind::DriverManager), 1)
    );
}

#[gpui::test]
fn every_visible_setting_renders_a_row_with_a_working_control(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    for section in registry::Section::ALL {
        settings_nav(visual, section.key());
        for descriptor in registry::visible(section) {
            assert!(
                rendered(visual, format!("setting-{}", descriptor.id)),
                "{} has a row",
                descriptor.id
            );
            assert!(
                rendered(visual, format!("setting-control-{}", descriptor.id)),
                "{} has a control",
                descriptor.id
            );
        }
    }
    // Hidden ("coming soon") settings never reach a page.
    settings_nav(visual, "appearance");
    assert!(!rendered(visual, "setting-appearance.ui_scale".into()));
}

#[gpui::test]
fn the_settings_scenario_opens_the_editor_page_with_pending_edits(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = context_test_app(cx, "settings", "sample");
    visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
    visual.update(|window, _| window.activate_window());
    settle(visual);
    assert_eq!(active_kind(&app, visual), Some(TabKind::Settings));
    assert!(rendered(visual, "settings-page".into()));
    assert!(
        rendered(visual, "setting-editor.soft_wrap".into()),
        "the Editor page is shown"
    );
    assert!(
        app.read_with(visual, |this, _| this.settings_dirty()),
        "the seeded edits are pending"
    );
    assert!(rendered(visual, "setting-reset-editor.soft_wrap".into()));
    assert!(
        !applied(&app, visual).editor.soft_wrap,
        "nothing was applied"
    );
}

fn query_tab_app(
    cx: &mut TestAppContext,
) -> (
    gpui::Entity<AppRoot>,
    &mut gpui::VisualTestContext,
    gpui::Entity<EditorState>,
) {
    let (app, visual, _) = sql_table_app(cx);
    app.update(visual, |this, cx| {
        let schema = NavigatorNodeId::Schema {
            connection: crate::ui_fixture::POSTGRES_ID.into(),
            database: "warehouse".into(),
            schema: "public".into(),
        };
        assert!(this.open_new_query_for_node(&schema, cx));
    });
    settle(visual);
    let (_, editor) = query_editor(&app, visual);
    (app, visual, editor)
}

fn apply_editor_setting(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    change: impl FnOnce(&mut crate::settings::EditorSettings),
) {
    let mut next = applied(app, visual);
    change(&mut next.editor);
    visual.update(|window, cx| {
        app.update(cx, |this, cx| this.apply_settings(next, Some(window), cx))
    });
    settle(visual);
}

#[gpui::test]
fn autocomplete_settings_limit_the_list_add_a_space_and_can_switch_it_off(cx: &mut TestAppContext) {
    let (app, visual, editor) = query_tab_app(cx);

    type_in_editor(visual, "s");
    let (open, labels, _) = menu_state(&editor, visual);
    assert!(open && labels.len() > 5, "{labels:?}");

    // Maximum suggestions.
    apply_editor_setting(&app, visual, |editor| editor.autocomplete_max_items = 5);
    type_in_editor(visual, "s");
    let (open, labels, _) = menu_state(&editor, visual);
    assert!(open);
    assert_eq!(labels.len(), 5, "{labels:?}");
    apply_editor_setting(&app, visual, |editor| editor.autocomplete_max_items = 50);

    // A space after an accepted keyword.
    apply_editor_setting(&app, visual, |editor| {
        editor.autocomplete_insert_space = true
    });
    type_in_editor(visual, "select 1 wher");
    let (_, labels, _) = menu_state(&editor, visual);
    assert_eq!(
        labels.first().map(String::as_str),
        Some("WHERE"),
        "{labels:?}"
    );
    visual.simulate_keystrokes("enter");
    settle(visual);
    // The keyword case setting is Upper by default, whatever case was typed.
    assert_eq!(editor_value(&editor, visual), "select 1 WHERE ");
    apply_editor_setting(&app, visual, |editor| {
        editor.autocomplete_insert_space = false
    });

    // Off: typing opens no list.
    apply_editor_setting(&app, visual, |editor| {
        editor.autocomplete_auto_trigger = false
    });
    type_in_editor(visual, "select * from ord");
    assert!(!menu_state(&editor, visual).0, "no list while typing");
    apply_editor_setting(&app, visual, |editor| {
        editor.autocomplete_auto_trigger = true
    });
    type_in_editor(visual, "select * from ord");
    assert!(menu_state(&editor, visual).0, "back on");
}

#[test]
fn the_grid_shows_the_configured_null_text_and_real_values_untouched() {
    use arrow_array::{ArrayRef, RecordBatch, StringArray};
    let batch = RecordBatch::try_from_iter([(
        "name",
        std::sync::Arc::new(StringArray::from(vec![Some("a"), None])) as ArrayRef,
    )])
    .unwrap();
    let grid = GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![
        std::sync::Arc::new(batch),
    ])));
    let mut settings = Settings::default();
    let cell = |settings: &Settings, row: usize| {
        let (text, null) = settings_state::GridDisplay::from_settings(settings)
            .cell_text(&grid, CellPosition { row, column: 0 });
        (text.to_string(), null)
    };
    assert_eq!(cell(&settings, 1), ("NULL".to_string(), true));
    settings.results.null_text = "\u{2205}".into();
    assert_eq!(cell(&settings, 1), ("\u{2205}".to_string(), true));
    assert_eq!(cell(&settings, 0), ("a".to_string(), false));
    // The grid layout follows the column settings, within their limits.
    settings.results.column_width_default = 200;
    settings.results.column_width_min = 100;
    settings.results.column_width_max = 220;
    settings.results.show_row_numbers = false;
    let display = settings_state::GridDisplay::from_settings(&settings);
    let layout = crate::grid::ColumnLayout::with_limits(
        2,
        display.column_width_default,
        display.column_width_min,
        display.column_width_max,
        settings_state::gutter_width(&display),
    );
    assert_eq!(layout.widths, vec![200.0, 200.0]);
    assert_eq!(
        layout.gutter_width,
        crate::grid::ColumnLayout::HIDDEN_GUTTER
    );
    let mut layout = layout;
    layout.set_width(0, 500.0);
    layout.set_width(1, 10.0);
    assert_eq!(
        layout.widths,
        vec![220.0, 100.0],
        "resizes stay inside min and max"
    );
    // Auto-size: text of 10 chars at 12 px is about 90 px, clamped into the limits.
    layout.fit_column(0, 10, 12.0);
    assert_eq!(layout.widths[0], 100.0, "never below the minimum");
    layout.fit_column(0, 25, 12.0);
    assert_eq!(layout.widths[0], 198.0);
    layout.fit_column(0, 400, 12.0);
    assert_eq!(layout.widths[0], 220.0, "never above the maximum");
}

#[gpui::test]
fn sort_and_tab_bar_choices_flow_between_the_sidebar_and_the_settings(cx: &mut TestAppContext) {
    use crate::sidebar_preferences::{ConnectionSort, TabGroupBy};
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let prefs = std::env::temp_dir().join(format!("tablex-sidebar-{}.json", uuid::Uuid::new_v4()));
    app.update(visual, |this, _| this.sidebar.path = Some(prefs.clone()));

    // Settings -> sidebar: Apply pushes the choices into the preferences.
    let mut next = applied(&app, visual);
    next.navigation.connection_sort = ConnectionSort::Descending;
    next.appearance.tab_group_by = TabGroupBy::Database;
    next.appearance.compact_tab_titles = true;
    app.update(visual, |this, cx| this.apply_settings(next, None, cx));
    app.read_with(visual, |this, _| {
        let prefs = this.navigator.preferences();
        assert_eq!(prefs.sort, ConnectionSort::Descending);
        assert_eq!(prefs.tab_group_by, TabGroupBy::Database);
        assert!(prefs.compact_tab_titles);
        assert!(this.shell.tab_bar.compact_titles);
    });
    let saved = crate::sidebar_preferences::SidebarPreferences::load(&prefs).unwrap();
    assert_eq!(
        saved.sort,
        ConnectionSort::Descending,
        "persisted in the sidebar file"
    );

    // Sidebar -> settings: a sort picked in the sidebar menu shows up in Settings.
    app.update(visual, |this, cx| {
        this.sort_sidebar_connections(ConnectionSort::Ascending, cx)
            .unwrap();
        this.set_pane_group_by(this.workspace.focused_pane(), TabGroupBy::Connection, cx);
        this.set_compact_tab_titles(false, cx);
    });
    let now = applied(&app, visual);
    assert_eq!(now.navigation.connection_sort, ConnectionSort::Ascending);
    assert_eq!(now.appearance.tab_group_by, TabGroupBy::Connection);
    assert!(!now.appearance.compact_tab_titles);

    // An open page with no edits follows; one with an edit keeps it.
    open_settings_page(&app, visual);
    settings_nav(visual, "navigation");
    toggle_setting(visual, "navigation.global_search");
    app.update(visual, |this, cx| {
        this.sort_sidebar_connections(ConnectionSort::Manual, cx)
            .unwrap();
    });
    let draft = draft_of(&app, visual);
    assert_eq!(
        draft.navigation.connection_sort,
        ConnectionSort::Manual,
        "untouched draft values follow"
    );
    assert!(draft.navigation.global_search, "an edited value stays");
    std::fs::remove_file(prefs).ok();
}

#[gpui::test]
fn navigation_settings_drive_the_tree_defaults_and_open_actions(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let mut next = applied(&app, visual);
    next.navigation.show_system_objects = false;
    next.navigation.navigator_page_size = 25;
    app.update(visual, |this, cx| this.apply_settings(next, None, cx));
    app.read_with(visual, |this, _| {
        assert!(this.navigator.hide_system_by_default);
        assert_eq!(this.navigator.provider_page_size(), 25);
    });
    let mut back = applied(&app, visual);
    back.navigation.show_system_objects = true;
    back.navigation.navigator_page_size = 200;
    app.update(visual, |this, cx| this.apply_settings(back, None, cx));
    app.read_with(visual, |this, _| {
        assert!(!this.navigator.hide_system_by_default);
        assert_eq!(
            this.navigator.provider_page_size(),
            crate::navigator::PROVIDER_PAGE_SIZE
        );
    });
}

#[gpui::test]
fn first_launch_imports_the_sidebar_choices_and_the_old_copy_default(cx: &mut TestAppContext) {
    use crate::sidebar_preferences::{ConnectionSort, TabGroupBy};
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let dir = std::env::temp_dir().join(format!("tablex-first-launch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let sidebar = dir.join("sidebar-preferences.json");
    std::fs::write(
        &sidebar,
        r#"{"sort": "descending", "global_search": true, "tab_group_by": "connection",
            "compact_tab_titles": true, "tab_rows": true}"#,
    )
    .unwrap();
    let settings_path = dir.join("settings.json");
    let old_copy_file = dir.join("config").join("grid-copy-default.json");
    results::copy::write_old_copy_default(&old_copy_file, results::copy::CopyFormat::Csv).unwrap();
    app.update(visual, |this, cx| {
        this.sidebar.path = Some(sidebar.clone());
        this.settings_ui.path = Some(settings_path.clone());
        *this.settings = std::sync::Arc::new(Settings::default());
        // The copy default used to live in its own file.
        this.grid_prefs.copy_default_path = Some(old_copy_file.clone());
        this.init_settings(cx);
    });
    let settings = applied(&app, visual);
    assert_eq!(
        settings.navigation.connection_sort,
        ConnectionSort::Descending
    );
    assert!(settings.navigation.global_search);
    assert_eq!(settings.appearance.tab_group_by, TabGroupBy::Connection);
    assert!(settings.appearance.compact_tab_titles && settings.appearance.tab_rows);
    assert_eq!(
        settings.results.default_copy_format,
        crate::settings::CopyDefault::Csv
    );
    // The old file was carried over once: renamed, kept.
    assert!(!old_copy_file.exists());
    assert!(old_copy_file.with_file_name("grid-copy-default.json.migrated").exists());
    // The file was written right away (it is a first run), by the background writer.
    wait_until(visual, "the first settings file", |_| {
        settings_path.exists()
    });
    let on_disk =
        crate::settings::store::load(&settings_path, &crate::settings::store::Legacy::default());
    assert_eq!(
        on_disk.settings.navigation.connection_sort,
        ConnectionSort::Descending
    );
    // The sidebar file keeps its own data untouched.
    assert!(std::fs::read_to_string(&sidebar)
        .unwrap()
        .contains("descending"));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A start of the app on `dir`: settings from its `settings.json`, the old copy file in `config/`.
fn start_on(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    dir: &std::path::Path,
) {
    app.update(visual, |this, cx| {
        this.settings_ui.path = Some(dir.join("settings.json"));
        this.grid_prefs.copy_default_path = Some(dir.join("config").join("grid-copy-default.json"));
        *this.settings = std::sync::Arc::new(Settings::default());
        this.init_settings(cx);
    });
}

#[gpui::test]
fn the_old_copy_default_carries_over_once_and_smart_chosen_in_settings_survives_restarts(
    cx: &mut TestAppContext,
) {
    use crate::settings::CopyDefault;
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let dir = std::env::temp_dir().join(format!("tablex-copy-migrate-{}", uuid::Uuid::new_v4()));
    let old = dir.join("config").join("grid-copy-default.json");
    let migrated = dir.join("config").join("grid-copy-default.json.migrated");
    results::copy::write_old_copy_default(&old, results::copy::CopyFormat::TsvWithHeaders).unwrap();

    // First start: no settings file, an old file: carried over, saved, the file renamed.
    start_on(&app, visual, &dir);
    assert_eq!(applied(&app, visual).results.default_copy_format, CopyDefault::TsvWithHeaders);
    app.read_with(visual, |this, _| {
        assert_eq!(this.grid_prefs.copy_default, results::copy::CopyFormat::TsvWithHeaders);
    });
    assert!(!old.exists() && migrated.exists());
    let on_disk = |name: &str| {
        crate::settings::store::load(&dir.join(name), &crate::settings::store::Legacy::default())
            .settings
            .results
            .default_copy_format
    };
    assert_eq!(on_disk("settings.json"), CopyDefault::TsvWithHeaders);

    // The user picks Smart in Settings (the page writes the setting only).
    app.update(visual, |this, cx| {
        let mut next = (**this.settings()).clone();
        next.results.default_copy_format = CopyDefault::Smart;
        this.apply_settings(next, None, cx);
    });
    // The page's change is saved after the debounce.
    visual.cx.executor().advance_clock(std::time::Duration::from_secs(2));
    wait_until(visual, "Smart in the settings file", |_| on_disk("settings.json") == CopyDefault::Smart);

    // Every later start keeps Smart: the old file is not read again.
    for _ in 0..2 {
        start_on(&app, visual, &dir);
        assert_eq!(applied(&app, visual).results.default_copy_format, CopyDefault::Smart);
        app.read_with(visual, |this, _| {
            assert_eq!(this.grid_prefs.copy_default, results::copy::CopyFormat::Smart);
        });
        assert!(!old.exists() && migrated.exists());
    }
    // The renamed copy is kept (user data), and a read of the old name finds nothing.
    assert_eq!(results::copy::read_old_copy_default(&migrated), Some(results::copy::CopyFormat::TsvWithHeaders));
    assert_eq!(results::copy::read_old_copy_default(&old), None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn a_setting_already_chosen_wins_over_the_old_copy_file_which_is_still_retired(
    cx: &mut TestAppContext,
) {
    use crate::settings::CopyDefault;
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let dir = std::env::temp_dir().join(format!("tablex-copy-wins-{}", uuid::Uuid::new_v4()));
    let old = dir.join("config").join("grid-copy-default.json");
    results::copy::write_old_copy_default(&old, results::copy::CopyFormat::Csv).unwrap();
    let mut chosen = Settings::default();
    chosen.results.default_copy_format = CopyDefault::Markdown;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("settings.json"), crate::settings::store::encode(&chosen).unwrap()).unwrap();

    start_on(&app, visual, &dir);
    assert_eq!(applied(&app, visual).results.default_copy_format, CopyDefault::Markdown);
    assert!(!old.exists(), "a stale file must not come back later");
    assert!(dir.join("config").join("grid-copy-default.json.migrated").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

// ---- theme (S4) -----------------------------------------------------------------

/// Opens the theme dropdown, which starts on the draft's current value, and
/// walks to another option with `keys`.
fn pick_theme(visual: &mut gpui::VisualTestContext, keys: &str) {
    click(visual, "setting-control-appearance.theme".into());
    visual.simulate_keystrokes(keys);
    settle(visual);
}

fn component_is_dark(visual: &mut gpui::VisualTestContext) -> bool {
    visual.update(|_, cx| gpui_component::theme::Theme::global(cx).is_dark())
}

#[gpui::test]
fn the_theme_switches_dark_light_system_on_apply_and_system_follows_the_os(
    cx: &mut TestAppContext,
) {
    use crate::settings::ThemeChoice;
    use gpui::WindowAppearance as Os;
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    visual.update(|window, cx| AppRoot::follow_system_appearance(&app, window, cx));
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Dark);
    open_settings_page(&app, visual);
    settings_nav(visual, "appearance");
    assert_eq!(draft_of(&app, visual).appearance.theme, ThemeChoice::Dark);

    // Dark -> Light: a draft changes nothing until Apply, then both the tablex
    // palette and the component theme switch.
    pick_theme(visual, "down enter");
    assert_eq!(draft_of(&app, visual).appearance.theme, ThemeChoice::Light);
    assert!(component_is_dark(visual), "still a draft");
    assert_eq!(theme::background(), theme::palette().background);
    let dark_background = theme::background();
    click(visual, "settings-apply".into());
    assert_eq!(applied(&app, visual).appearance.theme, ThemeChoice::Light);
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Light);
    assert!(!component_is_dark(visual));
    assert_ne!(theme::background(), dark_background);

    // Light -> System while the OS is dark: Apply adopts the OS appearance.
    pick_theme(visual, "down enter");
    assert_eq!(draft_of(&app, visual).appearance.theme, ThemeChoice::System);
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Light);
    app.update(visual, |this, cx| {
        this.system_appearance_changed(Os::Dark, cx)
    });
    assert_eq!(
        theme::mode(),
        gpui_component::theme::ThemeMode::Light,
        "Light ignores the OS"
    );
    // The test window reports a light OS: Apply resolves against it.
    click(visual, "settings-apply".into());
    assert_eq!(applied(&app, visual).appearance.theme, ThemeChoice::System);
    assert_eq!(
        theme::mode(),
        gpui_component::theme::ThemeMode::Light,
        "OS is light"
    );

    // Under System the theme follows live appearance changes both ways.
    app.update(visual, |this, cx| {
        this.system_appearance_changed(Os::Dark, cx)
    });
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Dark);
    assert!(component_is_dark(visual));
    assert_eq!(theme::background(), dark_background);
    app.update(visual, |this, cx| {
        this.system_appearance_changed(Os::VibrantLight, cx)
    });
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Light);
    assert!(!component_is_dark(visual));

    // Back to Dark: the OS no longer matters.
    pick_theme(visual, "up up enter");
    assert_eq!(draft_of(&app, visual).appearance.theme, ThemeChoice::Dark);
    click(visual, "settings-apply".into());
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Dark);
    app.update(visual, |this, cx| {
        this.system_appearance_changed(Os::Light, cx)
    });
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Dark);
}

/// Which entries the title bar's theme menu checks.
fn theme_menu_checked(current: crate::settings::ThemeChoice) -> Vec<bool> {
    use gpui_component::menu::PopupMenuItem;
    super::shell::theme_menu_items(current, &gpui::WeakEntity::new_invalid())
        .iter()
        .map(|item| match item {
            PopupMenuItem::ElementItem { checked, .. } => *checked,
            _ => panic!("theme entries are plain items"),
        })
        .collect()
}

fn open_theme_menu(visual: &mut gpui::VisualTestContext) {
    assert!(!rendered(visual, "title-theme-dark".into()), "closed");
    click(visual, "title-theme-button".into());
    for entry in ["light", "dark", "system"] {
        assert!(
            rendered(visual, format!("title-theme-{entry}")),
            "{entry} is listed"
        );
    }
}

#[gpui::test]
fn the_title_bar_theme_menu_switches_the_theme_like_the_settings_page(cx: &mut TestAppContext) {
    use crate::settings::ThemeChoice;
    use gpui::WindowAppearance as Os;
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let path = settings_temp_path();
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    visual.update(|window, cx| AppRoot::follow_system_appearance(&app, window, cx));
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Dark);

    // The button sits at the right end of the title bar; Settings moved down to the toolbar row.
    let button = visual.debug_bounds("title-theme-button").expect("theme button");
    let gear = visual.debug_bounds("open-settings").expect("gear");
    let title = visual.debug_bounds("window-title").expect("title");
    assert!(title.right() <= button.left(), "the title stays left of it");
    assert_eq!(button.center().y, title.center().y, "same bar");
    assert!(gear.top() >= button.bottom(), "the gear is in the row below");

    // Opens with the three entries; Escape dismisses without a change.
    open_theme_menu(visual);
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(!rendered(visual, "title-theme-dark".into()), "Escape closes");
    assert_eq!(applied(&app, visual).appearance.theme, ThemeChoice::Dark);
    assert!(component_is_dark(visual));
    // A click outside dismisses too.
    open_theme_menu(visual);
    visual.simulate_click(gpui::point(gpui::px(600.0), gpui::px(1500.0)), Default::default());
    settle(visual);
    assert!(!rendered(visual, "title-theme-dark".into()), "click outside closes");
    assert_eq!(applied(&app, visual).appearance.theme, ThemeChoice::Dark);

    // The current choice is the checked entry.
    let checked = theme_menu_checked;
    assert_eq!(checked(ThemeChoice::Light), [true, false, false]);
    assert_eq!(checked(ThemeChoice::Dark), [false, true, false]);
    assert_eq!(checked(ThemeChoice::System), [false, false, true]);

    // Light: applied at once (no Apply click), written after the debounce.
    open_theme_menu(visual);
    click(visual, "title-theme-light".into());
    assert!(!rendered(visual, "title-theme-light".into()), "choosing closes the menu");
    assert_eq!(applied(&app, visual).appearance.theme, ThemeChoice::Light);
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Light);
    assert!(!component_is_dark(visual));
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "Light on disk", |_| {
        crate::settings::store::load(&path, &crate::settings::store::Legacy::default())
            .settings
            .appearance
            .theme
            == ThemeChoice::Light
    });

    // Reopening: the menu is rebuilt around the applied choice (Light), and
    // choosing Dark switches back.
    open_theme_menu(visual);
    click(visual, "title-theme-dark".into());
    assert_eq!(applied(&app, visual).appearance.theme, ThemeChoice::Dark);
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Dark);
    assert!(component_is_dark(visual));
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "Dark on disk", |_| {
        crate::settings::store::load(&path, &crate::settings::store::Legacy::default())
            .settings
            .appearance
            .theme
            == ThemeChoice::Dark
    });

    // System follows the OS: the test window reports a light OS, then both ways live.
    open_theme_menu(visual);
    click(visual, "title-theme-system".into());
    assert_eq!(applied(&app, visual).appearance.theme, ThemeChoice::System);
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Light, "OS is light");
    app.update(visual, |this, cx| this.system_appearance_changed(Os::Dark, cx));
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Dark);
    assert!(component_is_dark(visual));
    app.update(visual, |this, cx| this.system_appearance_changed(Os::Light, cx));
    assert!(!component_is_dark(visual));

    // An open Settings page shows the new value, and its draft is not left dirty.
    open_settings_page(&app, visual);
    settings_nav(visual, "appearance");
    assert_eq!(draft_of(&app, visual).appearance.theme, ThemeChoice::System);
    open_theme_menu(visual);
    click(visual, "title-theme-dark".into());
    assert_eq!(draft_of(&app, visual).appearance.theme, ThemeChoice::Dark);
    assert_eq!(draft_of(&app, visual), applied(&app, visual), "nothing pending");
    assert!(component_is_dark(visual));
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn the_theme_button_shows_the_current_choice() {
    use crate::settings::ThemeChoice;
    assert_eq!(super::shell::theme_icon(ThemeChoice::Light), "icons/sun.svg");
    assert_eq!(super::shell::theme_icon(ThemeChoice::Dark), "icons/moon.svg");
    assert_eq!(super::shell::theme_icon(ThemeChoice::System), "icons/monitor.svg");
}

#[gpui::test]
fn a_saved_theme_applies_at_startup_and_the_user_fonts_survive_a_switch(cx: &mut TestAppContext) {
    use crate::settings::ThemeChoice;
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    app.update(visual, |this, cx| {
        let mut next = (**this.settings()).clone();
        next.appearance.theme = ThemeChoice::Light;
        next.appearance.interface_font = "Menlo".into();
        this.apply_settings(next, None, cx);
    });
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Light);
    let font = |visual: &mut gpui::VisualTestContext| {
        visual.update(|_, cx| {
            gpui_component::theme::Theme::global(cx)
                .font_family
                .to_string()
        })
    };
    assert_eq!(font(visual), "Menlo");
    app.update(visual, |this, cx| {
        let mut next = (**this.settings()).clone();
        next.appearance.theme = ThemeChoice::Dark;
        this.apply_settings(next, None, cx);
    });
    assert_eq!(theme::mode(), gpui_component::theme::ThemeMode::Dark);
    assert_eq!(
        font(visual),
        "Menlo",
        "re-deriving the theme keeps the chosen font"
    );
}

// ---- Settings > AI Assistant -----------------------------------------------------------------

fn type_setting(visual: &mut gpui::VisualTestContext, control: &str, text: &str) {
    click(visual, format!("setting-control-{control}"));
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input(text);
    settle(visual);
}

#[gpui::test]
fn the_ai_page_shows_the_key_row_and_every_setting_with_its_default(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    assert!(rendered(visual, "settings-nav-ai".into()));
    settings_nav(visual, "ai");
    for selector in [
        "ai-key-row",
        "ai-key-input",
        "ai-key-save",
        "ai-key-remove",
        "ai-key-status",
        "ai-models-refresh",
        "setting-control-ai.provider",
        "setting-control-ai.model",
        "setting-control-ai.effort",
        "setting-control-ai.fallback",
        "setting-control-ai.base_url",
    ] {
        assert!(rendered(visual, selector.into()), "{selector}");
    }
    let ai = draft_of(&app, visual).ai;
    assert_eq!(ai, crate::settings::AiSettings::default());
    assert_eq!(
        (ai.selected().model.as_str(), ai.fallback),
        ("claude-opus-5-5", true)
    );
    // Nothing is saved yet, and that is what the row says once the store was asked.
    wait_until(visual, "the key check", |visual| {
        app.read_with(visual, |this, _| {
            this.assistant.key_state_label(AiProvider::Anthropic) == "Not set"
        })
    });
}

#[gpui::test]
fn the_ai_page_has_no_mcp_switch_and_its_default_agent_access_offers_read_and_write(
    cx: &mut TestAppContext,
) {
    use engine_connect::profile::{AgentLevel, McpWrites, ProfileSettings};
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let path = settings_temp_path();
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    // The old switch is gone from the page (and from the registry): one control, the default level.
    assert!(!rendered(visual, "setting-ai.mcp_writes".into()));
    assert!(!rendered(visual, "setting-control-ai.mcp_writes".into()));
    assert!(rendered(visual, "setting-control-ai.agent_access".into()));
    assert!(crate::settings::registry::registry().iter().all(|descriptor| descriptor.id != "ai.mcp_writes"));
    // The hidden key stays `true` in the app's data, for an older `tablex-mcp`.
    assert!(Settings::default().ai.mcp_writes);
    assert!(applied(&app, visual).ai.mcp_writes);

    // The dropdown lists every level, Read and write last, and the row says what it means.
    let descriptor = crate::settings::registry::registry()
        .iter()
        .find(|descriptor| descriptor.id == "ai.agent_access")
        .unwrap();
    let crate::settings::registry::Kind::Choice { options } = &descriptor.kind else {
        panic!("a choice");
    };
    let labels: Vec<_> = options.iter().map(|(id, _)| descriptor.option_text(id).into_owned()).collect();
    assert_eq!(labels, ["Off", "Schema only", "Read", "Read and write"]);
    let help = descriptor.description_text();
    for phrase in [
        "not Production",
        "to you for approval",
        "without a question",
        "Ask before agent changes",
    ] {
        assert!(help.contains(phrase), "{phrase}: {help}");
    }

    // Off -> Read and write through the dropdown (three steps down), applied and saved.
    click(visual, "setting-control-ai.agent_access".into());
    visual.simulate_keystrokes("down down down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).ai.agent_access, AgentLevel::ReadWrite);
    assert_eq!(applied(&app, visual).ai.agent_access, AgentLevel::Off, "still a draft");
    click(visual, "settings-apply".into());
    assert_eq!(applied(&app, visual).ai.agent_access, AgentLevel::ReadWrite);
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "Read and write on disk", |_| {
        ProfileSettings::load(&path)
            .is_ok_and(|settings| settings.globals().agent_access == AgentLevel::ReadWrite)
    });
    // `tablex-mcp` reads the same file: the level counts, and no switch gates the writes.
    assert_eq!(engine_connect::profile::mcp_writes_state(Some(&path)), McpWrites::Allowed);
    let saved = crate::settings::store::load(&path, &crate::settings::store::Legacy::default());
    assert_eq!(saved.settings.schema_version, crate::settings::SCHEMA_VERSION);
    assert!(saved.settings.ai.mcp_writes);
    assert!(!saved.needs_save);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn the_default_agent_access_is_picked_from_its_dropdown_and_a_lowered_one_is_written_at_once(
    cx: &mut TestAppContext,
) {
    use engine_connect::profile::{AgentLevel, ProfileSettings};
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let path = settings_temp_path();
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    let on_disk = || {
        ProfileSettings::load(&path)
            .map(|settings| settings.globals().agent_access)
            .unwrap_or_default()
    };
    let selected = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, cx| {
            let page = this.settings_ui.page.as_ref().unwrap();
            page.select_for_test("ai.agent_access")
                .read(cx)
                .selected_value()
                .map(|label| label.to_string())
        })
    };
    assert_eq!(draft_of(&app, visual).ai.agent_access, AgentLevel::Off);
    assert_eq!(selected(&app, visual).as_deref(), Some("Off"));

    // Off -> Read through the dropdown; raising waits for the debounce like any setting.
    click(visual, "setting-control-ai.agent_access".into());
    visual.simulate_keystrokes("down down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).ai.agent_access, AgentLevel::Read);
    assert_eq!(applied(&app, visual).ai.agent_access, AgentLevel::Off, "still a draft");
    click(visual, "settings-apply".into());
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "Read on disk", |_| on_disk() == AgentLevel::Read);

    // Reopen on the chosen value, then lower it to Schema only: on disk at once, no debounce.
    assert_eq!(selected(&app, visual).as_deref(), Some("Read"));
    click(visual, "setting-control-ai.agent_access".into());
    visual.simulate_keystrokes("up enter");
    settle(visual);
    click(visual, "settings-apply".into());
    assert_eq!(applied(&app, visual).ai.agent_access, AgentLevel::Schema);
    assert_eq!(on_disk(), AgentLevel::Schema, "written without waiting");
    assert!(
        app.read_with(visual, |this, _| this.settings_ui.pending.is_none()),
        "no debounce is left running"
    );
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn the_longest_wait_for_an_approval_shows_ten_minutes_and_a_choice_is_saved_for_the_mcp_server(
    cx: &mut TestAppContext,
) {
    use engine_connect::profile::read_approval_wait;
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let path = settings_temp_path();
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    assert!(rendered(visual, "setting-control-ai.approval_wait_minutes".into()));
    // What `tablex-mcp` reads from the file, in minutes (`None`: no limit).
    let on_disk = || read_approval_wait(Some(&path)).map(|wait| wait.as_secs() / 60);
    let selected = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, cx| {
            let page = this.settings_ui.page.as_ref().unwrap();
            page.select_for_test("ai.approval_wait_minutes")
                .read(cx)
                .selected_value()
                .map(|label| label.to_string())
        })
    };

    // The choices, in the interface language, and the row says what the limit does.
    let descriptor = crate::settings::registry::find("ai.approval_wait_minutes").unwrap();
    let crate::settings::registry::Kind::Choice { options } = &descriptor.kind else {
        panic!("a choice");
    };
    let labels: Vec<_> = options.iter().map(|(id, _)| descriptor.option_text(id).into_owned()).collect();
    assert_eq!(labels, ["5 minutes", "10 minutes", "15 minutes", "30 minutes", "No limit"]);
    let help = descriptor.description_text();
    for phrase in ["withdrawn", "nothing runs", "does not count as a decline"] {
        assert!(help.contains(phrase), "{phrase}: {help}");
    }

    // A file without the key (and the defaults) mean ten minutes.
    assert_eq!(selected(&app, visual).as_deref(), Some("10 minutes"));
    assert_eq!(on_disk(), Some(10));
    assert!(applied(&app, visual).ai.approval_wait_minutes.is_none(), "nothing is written for the default");

    // 10 minutes -> No limit through the dropdown, applied and saved as `0`.
    click(visual, "setting-control-ai.approval_wait_minutes".into());
    visual.simulate_keystrokes("down down down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).ai.approval_wait(), crate::settings::ApprovalWait::NoLimit);
    assert!(applied(&app, visual).ai.approval_wait_minutes.is_none(), "still a draft");
    click(visual, "settings-apply".into());
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "No limit on disk", |_| on_disk().is_none());
    let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written["ai"]["approval_wait_minutes"], 0);

    // Reopen on the chosen value, then pick 15 minutes.
    assert_eq!(selected(&app, visual).as_deref(), Some("No limit"));
    click(visual, "setting-control-ai.approval_wait_minutes".into());
    visual.simulate_keystrokes("up up enter");
    settle(visual);
    click(visual, "settings-apply".into());
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "15 minutes on disk", |_| on_disk() == Some(15));
    assert_eq!(selected(&app, visual).as_deref(), Some("15 minutes"));
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn the_model_and_effort_dropdowns_open_select_and_reopen_on_the_chosen_value(
    cx: &mut TestAppContext,
) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    let selected = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &str| {
        app.read_with(visual, |this, cx| {
            let select = this.settings_ui.page.as_ref().unwrap().select_for_test(id);
            select
                .read(cx)
                .selected_value()
                .map(|label| label.to_string())
        })
    };
    assert_eq!(
        selected(&app, visual, "ai.model").as_deref(),
        Some("claude-opus-5-5")
    );
    assert_eq!(
        selected(&app, visual, "ai.effort").as_deref(),
        Some("Medium")
    );

    click(visual, "setting-control-ai.model".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    assert_eq!(
        draft_of(&app, visual).ai.selected().model,
        "claude-sonnet-5-5"
    );
    assert_eq!(
        applied(&app, visual).ai.selected().model,
        "claude-opus-5-5",
        "still a draft"
    );
    assert_eq!(
        selected(&app, visual, "ai.model").as_deref(),
        Some("claude-sonnet-5-5")
    );
    // Reopen and dismiss: nothing changes.
    click(visual, "setting-control-ai.model".into());
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert_eq!(
        draft_of(&app, visual).ai.selected().model,
        "claude-sonnet-5-5"
    );

    click(visual, "setting-control-ai.effort".into());
    visual.simulate_keystrokes("down down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).ai.effort, engine_ai::Effort::XHigh);
    click(visual, "setting-reset-ai.model".into());
    assert_eq!(
        draft_of(&app, visual).ai.selected().model,
        "claude-opus-5-5"
    );
    assert_eq!(
        selected(&app, visual, "ai.model").as_deref(),
        Some("claude-opus-5-5")
    );

    toggle_setting(visual, "ai.fallback");
    assert!(!draft_of(&app, visual).ai.fallback);
    click(visual, "settings-apply".into());
    let ai = applied(&app, visual).ai;
    assert_eq!((ai.effort, ai.fallback), (engine_ai::Effort::XHigh, false));
}

#[gpui::test]
fn a_base_url_that_would_send_the_key_in_clear_text_blocks_apply(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    type_setting(visual, "ai.base_url", "http://api.example.com");
    assert!(rendered(visual, "setting-error-ai.base_url".into()));
    assert!(app.read_with(visual, |this, _| this
        .settings_ui
        .page
        .as_ref()
        .unwrap()
        .has_errors()));
    click(visual, "settings-apply".into());
    assert_eq!(
        applied(&app, visual).ai.selected().base_url,
        "https://api.anthropic.com",
        "refused"
    );

    type_setting(visual, "ai.base_url", "http://localhost:8080");
    assert!(!rendered(visual, "setting-error-ai.base_url".into()));
    click(visual, "settings-apply".into());
    assert_eq!(
        applied(&app, visual).ai.selected().base_url,
        "http://localhost:8080",
        "this machine is fine"
    );
}

#[gpui::test]
fn the_key_is_saved_to_the_store_at_once_and_never_shown_again(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let path = settings_temp_path();
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    wait_until(visual, "the key check", |visual| {
        app.read_with(visual, |this, _| {
            this.assistant.key_state_label(AiProvider::Anthropic) == "Not set"
        })
    });

    click(visual, "ai-key-input".into());
    visual.simulate_input("sk-ui-test-key-9876");
    settle(visual);
    click(visual, "ai-key-save".into());
    wait_until(visual, "the key to be saved", |visual| {
        app.read_with(visual, |this, _| {
            this.assistant.key_state_label(AiProvider::Anthropic) == "Saved"
        })
    });
    assert_eq!(
        app.read_with(visual, |this, _| this.assistant.keys.is_set()),
        Ok(true)
    );
    // It did not go through Apply, and the input is empty: nothing shows it again.
    assert!(!app.read_with(visual, |this, _| this.settings_dirty()));
    let typed = app.read_with(visual, |this, cx| {
        this.settings_ui
            .page
            .as_ref()
            .unwrap()
            .ai
            .key_input
            .as_ref()
            .unwrap()
            .read(cx)
            .value()
            .to_string()
    });
    assert_eq!(typed, "", "the key left the input");
    // Whatever else gets saved, the file has no key.
    crate::settings::store::save(&path, &applied(&app, visual)).unwrap();
    let file = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(file.contains("\"ai\""), "{file}");
    assert!(
        !file.contains("sk-ui-test"),
        "the key is not in settings.json: {file}"
    );

    click(visual, "ai-key-remove".into());
    wait_until(visual, "the key to be removed", |visual| {
        app.read_with(visual, |this, _| {
            this.assistant.key_state_label(AiProvider::Anthropic) == "Not set"
        })
    });
    assert_eq!(
        app.read_with(visual, |this, _| this.assistant.keys.is_set()),
        Ok(false)
    );
    // An empty box is refused with a sentence, not stored.
    click(visual, "ai-key-save".into());
    wait_until(visual, "the refusal", |visual| {
        rendered(visual, "ai-key-error".into())
    });
    assert_eq!(
        app.read_with(visual, |this, _| this.assistant.keys.is_set()),
        Ok(false)
    );
}

#[gpui::test]
fn refresh_loads_the_provider_models_into_the_picker(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let address = assistant::tests::serve_models();
    app.update(visual, |this, _| {
        this.assistant.keys.save("sk-ui-test-key-9876").unwrap()
    });
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    type_setting(visual, "ai.base_url", &format!("http://{address}"));
    click(visual, "ai-models-refresh".into());
    wait_until(visual, "the models", |visual| {
        app.read_with(visual, |this, _| this.assistant.models_version == 1)
    });
    let models = app.read_with(visual, |this, _| {
        this.assistant.models_for(AiProvider::Anthropic)
    });
    assert_eq!(models.len(), 5, "{models:?}");
    assert_eq!(models.last().map(String::as_str), Some("claude-new-9"));

    // The fifth entry of the opened dropdown is the new model; choose it.
    click(visual, "setting-control-ai.model".into());
    visual.simulate_keystrokes("down down down down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).ai.selected().model, "claude-new-9");
    // Without a key the refresh says why.
    app.update(visual, |this, _| this.assistant.keys.remove().unwrap());
    click(visual, "ai-models-refresh".into());
    wait_until(visual, "the refusal", |visual| {
        app.read_with(visual, |this, _| {
            this.assistant.models_error(AiProvider::Anthropic).is_some()
        })
    });
}

// ---- Settings > AI Assistant: the provider -----------------------------------------------------

fn shown_label(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    id: &str,
) -> Option<String> {
    app.read_with(visual, |this, cx| {
        let select = this.settings_ui.page.as_ref().unwrap().select_for_test(id);
        select
            .read(cx)
            .selected_value()
            .map(|label| label.to_string())
    })
}

fn typed_text(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    id: &str,
) -> String {
    app.read_with(visual, |this, cx| {
        this.settings_ui
            .page
            .as_ref()
            .unwrap()
            .input_text_for_test(id, cx)
    })
}

/// Opens the provider dropdown, which starts on the draft's provider, and moves `keys` from there.
fn pick_provider(visual: &mut gpui::VisualTestContext, keys: &str) {
    click(visual, "setting-control-ai.provider".into());
    visual.simulate_keystrokes(keys);
    settle(visual);
}

#[gpui::test]
fn the_provider_dropdown_opens_selects_and_the_rows_below_follow(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    assert_eq!(
        shown_label(&app, visual, "ai.provider").as_deref(),
        Some("Anthropic")
    );
    assert_eq!(
        shown_label(&app, visual, "ai.model").as_deref(),
        Some("claude-opus-5-5")
    );
    assert_eq!(
        typed_text(&app, visual, "ai.base_url"),
        "https://api.anthropic.com"
    );
    assert!(!app.read_with(visual, |this, _| this.settings_dirty()));

    // Open and dismiss: nothing changes.
    pick_provider(visual, "escape");
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::Anthropic);

    // Open, one down, confirm: OpenAI. The model and the address are OpenAI's, at once.
    pick_provider(visual, "down enter");
    let draft = draft_of(&app, visual);
    assert_eq!(draft.ai.provider, AiProvider::OpenAi);
    assert_eq!(
        applied(&app, visual).ai.provider,
        AiProvider::Anthropic,
        "still a draft"
    );
    assert!(
        app.read_with(visual, |this, _| this.settings_dirty()),
        "Changes not applied"
    );
    assert_eq!(
        shown_label(&app, visual, "ai.provider").as_deref(),
        Some("OpenAI")
    );
    assert_eq!(
        shown_label(&app, visual, "ai.model"),
        None,
        "no model is chosen yet"
    );
    assert_eq!(draft.ai.selected().model, "");
    assert_eq!(
        typed_text(&app, visual, "ai.base_url"),
        "https://api.openai.com/v1"
    );
    assert_eq!(
        draft.ai.providers.anthropic.model, "claude-opus-5-5",
        "Anthropic keeps its own"
    );
    assert!(rendered(visual, "setting-reset-ai.provider".into()));

    // Reopened, the list starts on OpenAI: one down is the compatible server, two down is Ollama
    // (all four options are there). A compatible server has no address until it is given one.
    pick_provider(visual, "down enter");
    assert_eq!(
        draft_of(&app, visual).ai.provider,
        AiProvider::OpenAiCompatible
    );
    assert_eq!(
        shown_label(&app, visual, "ai.provider").as_deref(),
        Some("OpenAI-compatible")
    );
    assert_eq!(typed_text(&app, visual, "ai.base_url"), "");
    assert!(rendered(visual, "setting-error-ai.base_url".into()));
    click(visual, "settings-apply".into());
    assert_eq!(
        applied(&app, visual).ai.provider,
        AiProvider::Anthropic,
        "refused"
    );
    pick_provider(visual, "down enter");
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::Ollama);
    assert_eq!(
        typed_text(&app, visual, "ai.base_url"),
        "http://localhost:11434/v1"
    );
    assert!(
        !rendered(visual, "setting-error-ai.base_url".into()),
        "the error was the other one's"
    );
    assert_eq!(shown_label(&app, visual, "ai.model"), None);

    // Reset puts the provider, and with it the rows, back.
    click(visual, "setting-reset-ai.provider".into());
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::Anthropic);
    assert_eq!(
        shown_label(&app, visual, "ai.provider").as_deref(),
        Some("Anthropic")
    );
    assert_eq!(
        shown_label(&app, visual, "ai.model").as_deref(),
        Some("claude-opus-5-5")
    );
    assert_eq!(
        typed_text(&app, visual, "ai.base_url"),
        "https://api.anthropic.com"
    );
    assert!(
        !app.read_with(visual, |this, _| this.settings_dirty()),
        "back to what is applied"
    );
}

#[gpui::test]
fn what_is_typed_for_one_provider_does_not_reach_another_and_apply_keeps_it(
    cx: &mut TestAppContext,
) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    type_setting(
        visual,
        "ai.base_url",
        "https://anthropic-gateway.example.com",
    );
    pick_provider(visual, "down down down enter");
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::Ollama);
    // Ollama shows its own address, not the gateway typed for Anthropic.
    assert_eq!(
        typed_text(&app, visual, "ai.base_url"),
        "http://localhost:11434/v1"
    );
    type_setting(visual, "ai.base_url", "http://127.0.0.1:9999/v1");
    let draft = draft_of(&app, visual);
    assert_eq!(
        draft.ai.providers.ollama.base_url,
        "http://127.0.0.1:9999/v1"
    );
    assert_eq!(
        draft.ai.providers.anthropic.base_url,
        "https://anthropic-gateway.example.com"
    );
    assert_eq!(
        draft.ai.providers.openai.base_url,
        "https://api.openai.com/v1"
    );

    // Back on Anthropic the gateway is shown again; Apply keeps both entries.
    pick_provider(visual, "up up up enter");
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::Anthropic);
    assert_eq!(
        typed_text(&app, visual, "ai.base_url"),
        "https://anthropic-gateway.example.com"
    );
    click(visual, "settings-apply".into());
    let ai = applied(&app, visual).ai;
    assert_eq!(ai.provider, AiProvider::Anthropic);
    assert_eq!(ai.providers.ollama.base_url, "http://127.0.0.1:9999/v1");
    assert_eq!(
        ai.selected().base_url,
        "https://anthropic-gateway.example.com"
    );
}

#[gpui::test]
fn the_key_row_is_the_selected_providers_and_keys_never_cross(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    let label = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, provider| {
        app.read_with(visual, |this, _| this.assistant.key_state_label(provider))
    };
    let is_set = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, provider| {
        app.read_with(visual, |this, _| {
            this.assistant.keys.for_provider(provider).is_set()
        })
    };
    wait_until(visual, "the Anthropic check", |visual| {
        label(&app, visual, AiProvider::Anthropic) == "Not set"
    });

    // A key saved for Anthropic ...
    click(visual, "ai-key-input".into());
    visual.simulate_input("sk-ant-1");
    settle(visual);
    click(visual, "ai-key-save".into());
    wait_until(visual, "the Anthropic key", |visual| {
        label(&app, visual, AiProvider::Anthropic) == "Saved"
    });

    // ... is not OpenAI's: selecting OpenAI, the row asks about OpenAI's own.
    pick_provider(visual, "down enter");
    wait_until(visual, "the OpenAI check", |visual| {
        label(&app, visual, AiProvider::OpenAi) == "Not set"
    });
    assert_eq!(is_set(&app, visual, AiProvider::OpenAi), Ok(false));
    assert_eq!(is_set(&app, visual, AiProvider::Anthropic), Ok(true));
    // Saving here is OpenAI's; removing here removes OpenAI's only.
    click(visual, "ai-key-input".into());
    visual.simulate_input("sk-openai-1");
    settle(visual);
    click(visual, "ai-key-save".into());
    wait_until(visual, "the OpenAI key", |visual| {
        label(&app, visual, AiProvider::OpenAi) == "Saved"
    });
    assert_eq!(is_set(&app, visual, AiProvider::OpenAi), Ok(true));
    click(visual, "ai-key-remove".into());
    wait_until(visual, "the OpenAI removal", |visual| {
        label(&app, visual, AiProvider::OpenAi) == "Not set"
    });
    assert_eq!(
        is_set(&app, visual, AiProvider::Anthropic),
        Ok(true),
        "Anthropic's stays"
    );
    assert_eq!(label(&app, visual, AiProvider::Anthropic), "Saved");

    // Ollama: the key is optional, and says so.
    pick_provider(visual, "down down enter");
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::Ollama);
    wait_until(visual, "the Ollama check", |visual| {
        label(&app, visual, AiProvider::Ollama) == "Not set (optional)"
    });
    assert_eq!(is_set(&app, visual, AiProvider::Ollama), Ok(false));
    // Back on Anthropic the row is Anthropic's again.
    click(visual, "setting-reset-ai.provider".into());
    assert_eq!(label(&app, visual, AiProvider::Anthropic), "Saved");
}

#[gpui::test]
fn the_fallback_row_is_off_with_a_reason_unless_the_provider_is_anthropic(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    assert!(!rendered(visual, "setting-unavailable-ai.fallback".into()));
    toggle_setting(visual, "ai.fallback");
    assert!(!draft_of(&app, visual).ai.fallback, "a switch that works");
    toggle_setting(visual, "ai.fallback");
    assert!(draft_of(&app, visual).ai.fallback);

    pick_provider(visual, "down down down enter");
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::Ollama);
    assert!(
        rendered(visual, "setting-unavailable-ai.fallback".into()),
        "the reason is on the row"
    );
    toggle_setting(visual, "ai.fallback");
    assert!(draft_of(&app, visual).ai.fallback, "the click did nothing");

    click(visual, "setting-reset-ai.provider".into());
    assert!(!rendered(visual, "setting-unavailable-ai.fallback".into()));
}

#[test]
fn the_note_under_refresh_names_no_address_when_there_is_none() {
    for url in ["", "  "] {
        let note = super::settings_ai::models_note(AiProvider::OpenAiCompatible, url, 0);
        assert!(note.ends_with(&*t!("settings.ai.refresh_needs_url")), "{note}");
        assert!(!note.contains("  "), "no gap where the address would be: {note}");
    }
    let note = super::settings_ai::models_note(AiProvider::OpenAiCompatible, " http://localhost:1234/v1 ", 2);
    assert!(note.contains("http://localhost:1234/v1"), "{note}");
}

#[gpui::test]
fn refresh_asks_the_selected_provider_and_its_models_stay_its_own(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let address = assistant::tests::serve_models();
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    // A compatible server on this machine, no key: the list is its own, with nothing built in.
    pick_provider(visual, "down down enter");
    assert_eq!(
        draft_of(&app, visual).ai.provider,
        AiProvider::OpenAiCompatible
    );
    type_setting(visual, "ai.base_url", &format!("http://{address}/v1"));
    click(visual, "ai-models-refresh".into());
    wait_until(visual, "the models", |visual| {
        app.read_with(visual, |this, _| this.assistant.models_version == 1)
    });
    assert_eq!(
        app.read_with(visual, |this, _| this
            .assistant
            .models_for(AiProvider::OpenAiCompatible)),
        ["claude-new-9", "claude-opus-5-5"]
    );
    // The list is the provider's own: Anthropic still has its built-in list only.
    assert_eq!(
        app.read_with(visual, |this, _| this
            .assistant
            .models_for(AiProvider::Anthropic)
            .len()),
        4
    );
    // Nothing was chosen, so the opened list (the helper under the typed id) starts at the top:
    // its first entry is chosen, for this provider only, and the typed box shows it.
    click(visual, "setting-pick-ai.model".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    let draft = draft_of(&app, visual);
    assert_eq!(draft.ai.providers.openai_compatible.model, "claude-new-9");
    assert_eq!(
        shown_label(&app, visual, "ai.model").as_deref(),
        Some("claude-new-9")
    );
    assert_eq!(draft.ai.providers.openai.model, "");

    // Anthropic's rows show Anthropic's built-in list, not the server's.
    click(visual, "setting-reset-ai.provider".into());
    assert_eq!(
        shown_label(&app, visual, "ai.model").as_deref(),
        Some("claude-opus-5-5")
    );
    click(visual, "setting-control-ai.model".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    assert_eq!(
        draft_of(&app, visual).ai.selected().model,
        "claude-sonnet-5-5"
    );
    assert_eq!(
        draft_of(&app, visual).ai.providers.openai_compatible.model,
        "claude-new-9"
    );
}

#[gpui::test]
fn a_key_typed_for_one_provider_is_not_saved_as_another_providers(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    let typed = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, cx| {
            this.settings_ui
                .page
                .as_ref()
                .unwrap()
                .ai
                .key_input
                .as_ref()
                .map(|input| input.read(cx).value().to_string())
        })
    };
    let nothing_stored = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        AiProvider::ALL.into_iter().all(|provider| {
            app.read_with(visual, |this, _| {
                this.assistant.keys.for_provider(provider).is_set() == Ok(false)
            })
        })
    };

    // Typed for Anthropic, then the Provider select is changed: the box is empty, Save stores
    // nothing in any account and says so under OpenAI.
    click(visual, "ai-key-input".into());
    visual.simulate_input("sk-ant-typed-1");
    settle(visual);
    pick_provider(visual, "down enter");
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::OpenAi);
    assert_eq!(
        typed(&app, visual).as_deref(),
        Some(""),
        "the typed key did not follow"
    );
    click(visual, "ai-key-save".into());
    wait_until(visual, "the refusal", |visual| {
        rendered(visual, "ai-key-error".into())
    });
    assert!(nothing_stored(&app, visual));
    assert!(app.read_with(visual, |this, _| this
        .assistant
        .key_error(AiProvider::OpenAi)
        .is_some()));

    // The refusal is OpenAI's: it is not under Anthropic's row, and Anthropic's is not under OpenAI's.
    click(visual, "setting-reset-ai.provider".into());
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::Anthropic);
    assert!(!rendered(visual, "ai-key-error".into()));
    assert!(app.read_with(visual, |this, _| this
        .assistant
        .key_error(AiProvider::Anthropic)
        .is_none()));

    // Through Reset too: typed for OpenAI, Reset puts Anthropic back, and Save stores nothing.
    pick_provider(visual, "down enter");
    click(visual, "ai-key-input".into());
    visual.simulate_input("sk-openai-typed-2");
    settle(visual);
    click(visual, "setting-reset-ai.provider".into());
    assert_eq!(typed(&app, visual).as_deref(), Some(""));
    click(visual, "ai-key-save".into());
    wait_until(visual, "the second refusal", |visual| {
        rendered(visual, "ai-key-error".into())
    });
    assert!(nothing_stored(&app, visual));
}

#[gpui::test]
fn a_model_id_is_typed_for_the_other_providers_and_anthropics_row_stays_a_list(
    cx: &mut TestAppContext,
) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    assert!(
        !rendered(visual, "setting-pick-ai.model".into()),
        "Anthropic: the list alone"
    );

    // A compatible server whose model list is empty: the id is typed, and Apply keeps it.
    pick_provider(visual, "down down enter");
    assert_eq!(
        draft_of(&app, visual).ai.provider,
        AiProvider::OpenAiCompatible
    );
    assert!(
        rendered(visual, "setting-pick-ai.model".into()),
        "the list is still there to pick from"
    );
    assert_eq!(typed_text(&app, visual, "ai.model"), "");
    type_setting(visual, "ai.base_url", "http://127.0.0.1:1234/v1");
    type_setting(visual, "ai.model", "my-local-model");
    assert_eq!(
        draft_of(&app, visual).ai.providers.openai_compatible.model,
        "my-local-model"
    );
    assert!(!rendered(visual, "setting-error-ai.model".into()));
    click(visual, "settings-apply".into());
    let ai = applied(&app, visual).ai;
    assert_eq!(ai.provider, AiProvider::OpenAiCompatible);
    assert_eq!(ai.selected().model, "my-local-model");
    assert_eq!(
        ai.providers.anthropic.model, "claude-opus-5-5",
        "the others are untouched"
    );

    // Clearing the box means no model chosen; it is not an error for these providers.
    click(visual, "setting-control-ai.model".into());
    visual.simulate_keystrokes("secondary-a backspace");
    settle(visual);
    assert_eq!(draft_of(&app, visual).ai.selected().model, "");
    assert!(!rendered(visual, "setting-error-ai.model".into()));

    // Another provider shows its own id; Anthropic's row is the list again.
    click(visual, "setting-reset-ai.provider".into());
    assert!(!rendered(visual, "setting-pick-ai.model".into()));
    assert_eq!(
        shown_label(&app, visual, "ai.model").as_deref(),
        Some("claude-opus-5-5")
    );
    click(visual, "setting-control-ai.model".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    assert_eq!(
        draft_of(&app, visual).ai.selected().model,
        "claude-sonnet-5-5"
    );
}

#[gpui::test]
fn the_error_of_one_provider_is_not_shown_under_another(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    // Anthropic: no key, so Refresh fails and says so.
    click(visual, "ai-models-refresh".into());
    wait_until(visual, "the refusal", |visual| {
        app.read_with(visual, |this, _| {
            this.assistant.models_error(AiProvider::Anthropic).is_some()
        })
    });
    let note_is_error = |visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| {
            this.assistant
                .models_error(this.settings_ui.page.as_ref().unwrap().draft.ai.provider)
                .is_some()
        })
    };
    assert!(note_is_error(visual));
    pick_provider(visual, "down down down enter");
    assert_eq!(draft_of(&app, visual).ai.provider, AiProvider::Ollama);
    assert!(!note_is_error(visual), "Ollama has no error of its own");
    assert!(app.read_with(visual, |this, _| !this
        .assistant
        .models_refreshing(AiProvider::Ollama)));
    click(visual, "setting-reset-ai.provider".into());
    assert!(note_is_error(visual), "and Anthropic's is still its own");
}

// ---- Settings > Editor > Format SQL ------------------------------------------------------------

/// A tools folder (a temp dir) for the page to look in; `installed` puts a SQL Formatter (sqruff)
/// build and its record there.
fn formatter_tools_dir(installed: bool) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let root = std::env::temp_dir().join(format!("tablex-format-tools-{}", uuid::Uuid::new_v4()));
    if installed {
        let dir = root.join("tablex-sqruff");
        std::fs::create_dir_all(&dir).unwrap();
        let name = if cfg!(windows) { "tablex-sqruff.exe" } else { "tablex-sqruff" };
        let bytes = b"not really sqruff";
        std::fs::write(dir.join(name), bytes).unwrap();
        let sha256: String = Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect();
        std::fs::write(
            dir.join("installed.json"),
            serde_json::json!({"id": "tablex-sqruff", "version": "0.1.0", "sha256": sha256, "sizeBytes": bytes.len(), "installedAt": "2026-10-22T09:30:00Z"}).to_string(),
        )
        .unwrap();
    }
    root
}

fn use_formatter_tools(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, root: &std::path::Path) {
    app.update(visual, |this, _| {
        this.driver_ui.tools.store = Some(std::sync::Arc::new(engine_driver_host::ToolStore::new(root)));
        this.format_ui_reset_for_test();
    });
}

fn wait_for_format_scan(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    wait_until(visual, "the formatter scan", |visual| app.read_with(visual, |this, _| this.format_ui_scan_for_test().is_some()));
}

#[gpui::test]
fn the_formatter_is_chosen_and_the_external_command_typed_then_applied(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    use_formatter_tools(&app, visual, &formatter_tools_dir(false));
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");
    wait_for_format_scan(&app, visual);

    // Built-in is the default; the other rows are there, the command's are marked as unused.
    assert_eq!(draft_of(&app, visual).editor.formatter, crate::settings::FormatterChoice::BuiltIn);
    for selector in [
        "setting-control-editor.formatter",
        "setting-control-editor.format_external_program",
        "setting-control-editor.format_external_args",
        "setting-control-editor.format_timeout",
        "format-tool-status",
        "format-tool-open-driver-manager",
    ] {
        assert!(rendered(visual, selector.into()), "{selector}");
    }
    assert!(rendered(visual, "setting-unavailable-editor.format_external_program".into()));

    // SQL Formatter (sqruff) is not installed: choosing it is refused, with the way to get it.
    click(visual, "setting-control-editor.formatter".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).editor.formatter, crate::settings::FormatterChoice::BuiltIn, "refused");
    assert!(rendered(visual, "setting-error-editor.formatter".into()));
    click(visual, "format-tool-open-driver-manager".into());
    assert_eq!(active_kind(&app, visual), Some(TabKind::DriverManager));
    assert_eq!(
        app.read_with(visual, |this, _| this.driver_ui.model.filter()),
        crate::app::driver_manager::DriverFilter::Tools,
        "the formatter is a tool: the manager opens on its Tools tab"
    );
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");

    // The external command: the third option, then the program and its arguments.
    click(visual, "setting-control-editor.formatter".into());
    visual.simulate_keystrokes("down down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).editor.formatter, crate::settings::FormatterChoice::External);
    assert!(!rendered(visual, "setting-error-editor.formatter".into()), "a new choice clears the refusal");
    assert!(!rendered(visual, "setting-unavailable-editor.format_external_program".into()), "now the command's rows are used");
    type_setting(visual, "editor.format_external_program", "sqlfluff");
    type_setting(visual, "editor.format_external_args", "format --dialect {dialect} -");
    type_setting(visual, "editor.format_timeout", "30");
    let draft = draft_of(&app, visual);
    assert_eq!(draft.editor.format_external_program, "sqlfluff");
    assert_eq!(draft.editor.format_external_args, "format --dialect {dialect} -");
    assert_eq!(draft.editor.format_timeout, 30);
    assert_eq!(applied(&app, visual).editor.formatter, crate::settings::FormatterChoice::BuiltIn, "still a draft");

    click(visual, "settings-apply".into());
    let saved = applied(&app, visual).editor;
    assert_eq!(saved.formatter, crate::settings::FormatterChoice::External);
    assert_eq!((saved.format_external_program.as_str(), saved.format_timeout), ("sqlfluff", 30));
    // The row shows it is changed, and a reset puts the default back.
    assert!(rendered(visual, "setting-reset-editor.formatter".into()));
    click(visual, "setting-reset-editor.formatter".into());
    assert_eq!(draft_of(&app, visual).editor.formatter, crate::settings::FormatterChoice::BuiltIn);
}

#[gpui::test]
fn the_formatter_tool_can_be_chosen_once_it_is_installed(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    use_formatter_tools(&app, visual, &formatter_tools_dir(true));
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");
    wait_for_format_scan(&app, visual);
    assert!(rendered(visual, "format-tool-status".into()));
    assert!(!rendered(visual, "format-tool-open-driver-manager".into()), "nothing to install");
    click(visual, "setting-control-editor.formatter".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).editor.formatter, crate::settings::FormatterChoice::Sqruff);
    assert!(!rendered(visual, "setting-error-editor.formatter".into()));
    // The select shows it when it is opened again.
    app.read_with(visual, |this, cx| {
        let select = this.settings_ui.page.as_ref().unwrap().select_for_test("editor.formatter");
        assert_eq!(select.read(cx).selected_value().map(|label| label.to_string()), Some("SQL Formatter (sqruff)".to_string()));
    });
    // Its row says which version is installed.
    let scan = app.read_with(visual, |this, _| this.format_ui_scan_for_test());
    assert!(matches!(scan.map(|scan| scan.tool), Some(super::settings_format::FormatterToolState::Installed { version }) if version == "0.1.0"));
}

#[gpui::test]
fn the_formatter_tool_can_be_chosen_right_after_the_driver_manager_installed_it(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    use_formatter_tools(&app, visual, &formatter_tools_dir(false));
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");
    wait_for_format_scan(&app, visual);
    assert!(app.read_with(visual, |this, _| this.formatter_tool_missing()), "not installed yet");
    // The Driver Manager finishes the install (its catalog says so before any rescan answers).
    app.update(visual, |this, _| this.seed_sql_formatter_fixture(driver_manager::FormatterSeed::Installed));
    assert!(app.read_with(visual, |this, _| !this.formatter_tool_missing()));
    click(visual, "setting-control-editor.formatter".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).editor.formatter, crate::settings::FormatterChoice::Sqruff);
    assert!(!rendered(visual, "setting-error-editor.formatter".into()));
    // And the page's own look is repeated after an install, so its status row follows.
    use_formatter_tools(&app, visual, &formatter_tools_dir(true));
    app.update(visual, |this, cx| this.scan_format_tools(cx));
    wait_for_format_scan(&app, visual);
    let scan = app.read_with(visual, |this, _| this.format_ui_scan_for_test());
    assert!(matches!(scan.map(|scan| scan.tool), Some(super::settings_format::FormatterToolState::Installed { .. })));
}

#[gpui::test]
fn a_preset_found_on_the_path_fills_the_command(cx: &mut TestAppContext) {
    use crate::sql_format::external::PRESETS;
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    use_formatter_tools(&app, visual, &formatter_tools_dir(false));
    open_settings_page(&app, visual);
    settings_nav(visual, "editor");
    wait_for_format_scan(&app, visual);
    // The machine's own PATH decides what a scan finds; the page is shown what a machine with
    // sqlfluff and pg_format would find.
    let found: Vec<_> = PRESETS.iter().copied().filter(|preset| matches!(preset.program, "sqlfluff" | "pg_format")).collect();
    app.update(visual, |this, cx| {
        this.format_ui_set_scan_for_test(super::settings_format::FormatScan {
            tool: super::settings_format::FormatterToolState::NotInstalled,
            presets: found,
        });
        cx.notify();
    });
    settle(visual);
    for selector in ["format-presets", "format-preset-sqlfluff-format", "format-preset-sqlfluff-fix", "format-preset-pg_format"] {
        assert!(rendered(visual, selector.into()), "{selector}");
    }
    assert!(!rendered(visual, "format-preset-sqruff".into()), "not on this PATH");

    click(visual, "format-preset-sqlfluff-format".into());
    let editor = draft_of(&app, visual).editor;
    assert_eq!(editor.formatter, crate::settings::FormatterChoice::External);
    assert_eq!(editor.format_external_program, "sqlfluff");
    assert_eq!(editor.format_external_args, "format --dialect {dialect} -");
    assert_eq!(editor.format_external_exit_codes, "0,1", "sqlfluff exits 1 when it leaves something unfixed");
    // The text boxes show it.
    let shown = |visual: &mut gpui::VisualTestContext, id: &str| {
        app.read_with(visual, |this, cx| this.settings_ui.page.as_ref().unwrap().input_text_for_test(id, cx))
    };
    assert_eq!(shown(visual, "editor.format_external_program"), "sqlfluff");
    assert_eq!(shown(visual, "editor.format_external_args"), "format --dialect {dialect} -");
    click(visual, "format-preset-pg_format".into());
    assert_eq!(shown(visual, "editor.format_external_program"), "pg_format");
    assert_eq!(draft_of(&app, visual).editor.format_external_args, "-");
    assert_eq!(draft_of(&app, visual).editor.format_external_exit_codes, "0");
}

// ---- The one-time notice after the 6 -> 7 migration --------------------------------------------

/// The connections the sample fixture shows, by id and name.
fn fixture_connections(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Vec<(String, String)> {
    app.read_with(visual, |this, _| {
        this.saved_connections
            .iter()
            .map(|saved| (saved.id.to_string(), saved.name.clone()))
            .collect()
    })
}

/// Publishes `settings` and a profile for each of `profiles`, and lets the frames run.
fn publish_for_notice(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    settings: Settings,
    profiles: Vec<(String, engine_connect::profile::ConnectionProfile)>,
) {
    app.update(visual, |this, cx| {
        *this.settings = std::sync::Arc::new(settings);
        for (id, profile) in profiles {
            this.connection_policy.set_profile(&id, profile);
        }
        cx.notify();
    });
    for _ in 0..3 {
        settle(visual);
    }
}

#[gpui::test]
fn the_notice_after_the_migration_lists_the_read_and_write_connections_once(cx: &mut TestAppContext) {
    use engine_connect::profile::{AgentLevel, ConnectionProfile, OverrideValue, AGENT_ACCESS, PRODUCTION};
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    // The fixture has three; more of them, so that the list is longer than the notice names.
    app.update(visual, |this, _| {
        for n in 1..=6 {
            let mut extra = this.saved_connections[0].clone();
            extra.id = uuid::Uuid::new_v4();
            extra.name = format!("Extra {n}");
            this.saved_connections.push(extra);
        }
    });
    let all = fixture_connections(&app, visual);
    assert_eq!(all.len(), 9, "{all:?}");
    let (production, off) = (all[0].0.clone(), all[1].0.clone());
    let mut off_profile = ConnectionProfile::default();
    off_profile.overrides.set(AGENT_ACCESS, OverrideValue::Text("off".into()));
    let production_profile = ConnectionProfile { type_id: PRODUCTION.into(), ..Default::default() };
    // What the migration leaves: the default is Read and write, the flag is set.
    let mut settings = Settings::default();
    settings.ai.agent_access = AgentLevel::ReadWrite;
    settings.ai.access_notice_pending = true;
    publish_for_notice(
        &app,
        visual,
        settings,
        vec![(production.clone(), production_profile), (off.clone(), off_profile)],
    );

    // One notice, with the connections that can now be asked to change: not the production one, not
    // the one set to off. Named in order, the rest counted.
    let mut expected: Vec<String> = all
        .iter()
        .filter(|(id, _)| *id != production && *id != off)
        .map(|(_, name)| name.clone())
        .collect();
    expected.sort_by_key(|name| name.to_lowercase());
    let said = app.read_with(visual, |this, _| this.settings_ui.access_notices.clone());
    assert_eq!(said.len(), 1, "{said:?}");
    let message = &said[0];
    for name in expected.iter().take(5) {
        assert!(message.contains(name.as_str()), "{name}: {message}");
    }
    if expected.len() > 5 {
        assert!(message.contains(&format!("and {} more", expected.len() - 5)), "{message}");
    }
    for name in all.iter().filter(|(id, _)| *id == production || *id == off).map(|(_, name)| name) {
        assert!(!message.contains(name.as_str()), "{name} is not Read and write: {message}");
    }
    assert!(message.contains("each change still needs your approval"), "{message}");
    assert!(visual.update(|window, cx| window.notifications(cx).len()) == 1);
    assert!(rendered(visual, "access-notice-settings".into()), "a way to Settings > AI");
    // Recorded: the applied settings no longer carry the flag.
    assert!(!applied(&app, visual).ai.access_notice_pending);

    // Later frames, and the flag set again with nothing to say, show nothing more.
    for _ in 0..3 {
        settle(visual);
    }
    assert_eq!(app.read_with(visual, |this, _| this.settings_ui.access_notices.len()), 1);

    // The button opens Settings > AI and takes the notice away.
    // A plain click: the shared one clears the toasts first, and this button is in one.
    let button = visual.debug_bounds("access-notice-settings").expect("the notice's button");
    visual.simulate_click(button.center(), Default::default());
    settle(visual);
    assert_eq!(active_kind(&app, visual), Some(TabKind::Settings));
    assert!(rendered(visual, "setting-control-ai.agent_access".into()), "the AI page is shown");
    visual.cx.executor().advance_clock(std::time::Duration::from_secs(2));
    settle(visual);
    assert_eq!(visual.update(|window, cx| window.notifications(cx).len()), 0);
}

#[gpui::test]
fn the_notice_is_never_shown_when_no_connection_is_read_and_write_or_when_not_flagged(cx: &mut TestAppContext) {
    use engine_connect::profile::AgentLevel;
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    // Flagged, but nothing is Read and write (the default is Read): nothing to say, the flag is cleared.
    let mut settings = Settings::default();
    settings.ai.agent_access = AgentLevel::Read;
    settings.ai.access_notice_pending = true;
    publish_for_notice(&app, visual, settings, Vec::new());
    assert!(app.read_with(visual, |this, _| this.settings_ui.access_notices.is_empty()));
    assert!(!applied(&app, visual).ai.access_notice_pending, "cleared, so it never comes back");
    assert_eq!(visual.update(|window, cx| window.notifications(cx).len()), 0);

    // Read and write everywhere but the flag is not set (the switch was on, or this is no upgrade).
    let mut settings = Settings::default();
    settings.ai.agent_access = AgentLevel::ReadWrite;
    publish_for_notice(&app, visual, settings, Vec::new());
    assert!(app.read_with(visual, |this, _| this.settings_ui.access_notices.is_empty()));
    assert_eq!(visual.update(|window, cx| window.notifications(cx).len()), 0);
}

#[gpui::test]
fn the_notice_leaves_out_production_at_read_and_write_and_waits_while_the_connections_are_unreadable(cx: &mut TestAppContext) {
    use engine_connect::profile::{AgentLevel, ConnectionProfile, OverrideValue, AGENT_ACCESS, PRODUCTION};
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let all = fixture_connections(&app, visual);
    let (production, other) = (all[0].clone(), all[1].clone());
    let mut read_write = ConnectionProfile::default();
    read_write.overrides.set(AGENT_ACCESS, OverrideValue::Text("read_write".into()));
    let production_profile = ConnectionProfile { type_id: PRODUCTION.into(), ..read_write.clone() };
    let mut settings = Settings::default();
    settings.ai.agent_access = AgentLevel::Off;
    settings.ai.access_notice_pending = true;

    // The store could not be read at start: nothing is said, and the flag stays for the next launch.
    app.update(visual, |this, _| this.settings_ui.connections_unreadable = true);
    publish_for_notice(
        &app,
        visual,
        settings.clone(),
        vec![(production.0.clone(), production_profile.clone()), (other.0.clone(), read_write.clone())],
    );
    assert!(app.read_with(visual, |this, _| this.settings_ui.access_notices.is_empty()));
    assert!(applied(&app, visual).ai.access_notice_pending, "kept, not cleared");

    // Readable: one notice that names the connection set to Read and write, not the production one
    // (MCP refuses it at every level).
    app.update(visual, |this, _| this.settings_ui.connections_unreadable = false);
    publish_for_notice(&app, visual, settings, Vec::new());
    let said = app.read_with(visual, |this, _| this.settings_ui.access_notices.clone());
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains(other.1.as_str()), "{}", said[0]);
    assert!(!said[0].contains(production.1.as_str()), "{}", said[0]);
    assert!(!applied(&app, visual).ai.access_notice_pending);
}

/// The bounds of a drawn element.
fn drawn(visual: &mut gpui::VisualTestContext, selector: &str) -> gpui::Bounds<gpui::Pixels> {
    visual.debug_bounds(leak(selector.to_owned())).unwrap_or_else(|| panic!("{selector} is drawn"))
}

#[gpui::test]
fn in_a_narrow_window_the_api_key_text_keeps_its_width_and_the_field_goes_under_it(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (_app, visual) = context_test_app(cx, "settings-ai", "sample");
    visual.update(|window, cx| {
        cx.set_reduce_motion(true);
        window.activate_window();
    });
    for (width, height) in [(1000.0, 700.0), (1360.0, 860.0)] {
        visual.simulate_resize(gpui::size(gpui::px(width), gpui::px(height)));
        settle(visual);
        let (row, text, field) = (drawn(visual, "ai-key-row"), drawn(visual, "ai-key-text"), drawn(visual, "ai-key-input"));
        assert!(text.size.width >= gpui::px(250.0), "{width}: the text is squeezed to {:?}", text.size.width);
        assert!(!text.intersects(&field), "{width}: the field {field:?} covers the text {text:?}");
        assert!(row.contains(&field.origin) && field.right() <= row.right(), "{width}: the field leaves its row");
    }
}

#[gpui::test]
fn in_a_narrow_window_a_shortcut_tag_never_runs_into_its_keys(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (_app, visual) = context_test_app(cx, "settings-shortcuts", "sample");
    visual.update(|window, cx| {
        cx.set_reduce_motion(true);
        window.activate_window();
    });
    for (width, height) in [(1000.0, 700.0), (1360.0, 860.0)] {
        visual.simulate_resize(gpui::size(gpui::px(width), gpui::px(height)));
        settle(visual);
        let mut checked = 0;
        for def in shortcuts::all() {
            let id = def.id;
            let (Some(text), Some(tag)) = (
                visual.debug_bounds(leak(format!("shortcut-text-{id}"))),
                visual.debug_bounds(leak(format!("shortcut-category-{id}"))),
            ) else {
                continue;
            };
            let keys = [format!("shortcut-chip-{id}-0"), format!("shortcut-fixed-{id}"), format!("shortcut-record-{id}")];
            for key in keys {
                if let Some(keys) = visual.debug_bounds(leak(key)) {
                    assert!(!tag.intersects(&keys), "{width}: the tag of {id} {tag:?} runs into the keys {keys:?}");
                    assert!(!text.intersects(&keys), "{width}: the text of {id} {text:?} runs into the keys {keys:?}");
                }
            }
            checked += 1;
        }
        assert!(checked >= 3, "{width}: only {checked} shortcut rows were on screen");
    }
}

#[gpui::test]
fn ask_before_agent_changes_offers_three_levels_never_and_is_saved_for_the_mcp_server(cx: &mut TestAppContext) {
    use engine_connect::profile::{read_agent_changes, read_ask_every_change, ApprovalLevel};
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let path = settings_temp_path();
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    assert!(rendered(visual, "setting-control-ai.agent_changes".into()));
    let selected = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, cx| {
            this.settings_ui
                .page
                .as_ref()
                .unwrap()
                .select_for_test("ai.agent_changes")
                .read(cx)
                .selected_value()
                .map(|label| label.to_string())
        })
    };
    // The choices, in the interface language: no `never` for everything.
    let descriptor = crate::settings::registry::find("ai.agent_changes").unwrap();
    let crate::settings::registry::Kind::Choice { options } = &descriptor.kind else {
        panic!("a choice");
    };
    let labels: Vec<_> = options.iter().map(|(id, _)| descriptor.option_text(id).into_owned()).collect();
    assert_eq!(labels, ["Every change", "Schema changes and dangerous ones", "Dangerous changes only"]);
    assert_eq!(selected(&app, visual).as_deref(), Some("Dangerous changes only"));
    assert_eq!(draft_of(&app, visual).ai.agent_changes_level(), ApprovalLevel::Dangerous);

    // Dangerous -> Every change through the dropdown (two steps up), applied and saved for both readers.
    click(visual, "setting-control-ai.agent_changes".into());
    visual.simulate_keystrokes("up up enter");
    settle(visual);
    assert_eq!(draft_of(&app, visual).ai.agent_changes_level(), ApprovalLevel::Every);
    click(visual, "settings-apply".into());
    visual.executor().advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "every on disk", |_| read_agent_changes(Some(&path)) == ApprovalLevel::Every);
    let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written["ai"]["agent_changes"], "every");
    assert_eq!(written["ai"]["ask_every_change"], true, "an older tablex-mcp reads this key");
    assert!(read_ask_every_change(Some(&path)));

    // Reopen on the chosen value, then pick Schema changes and dangerous ones, then back to the default.
    assert_eq!(selected(&app, visual).as_deref(), Some("Every change"));
    click(visual, "setting-control-ai.agent_changes".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    click(visual, "settings-apply".into());
    visual.executor().advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "schema_and_dangerous on disk", |_| {
        read_agent_changes(Some(&path)) == ApprovalLevel::SchemaAndDangerous
    });
    assert!(!read_ask_every_change(Some(&path)));
    click(visual, "setting-control-ai.agent_changes".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    click(visual, "settings-apply".into());
    visual.executor().advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "dangerous on disk", |_| read_agent_changes(Some(&path)) == ApprovalLevel::Dangerous);
    assert_eq!(selected(&app, visual).as_deref(), Some("Dangerous changes only"));
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn ask_for_agent_approvals_in_offers_three_places_and_only_in_the_app_asks_about_every_change(
    cx: &mut TestAppContext,
) {
    use engine_connect::profile::{read_agent_changes, read_approval_route, ApprovalLevel, ApprovalRoute};
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let path = settings_temp_path();
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    open_settings_page(&app, visual);
    settings_nav(visual, "ai");
    assert!(rendered(visual, "setting-control-ai.approvals_in".into()));
    let selected = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, cx| {
            this.settings_ui
                .page
                .as_ref()
                .unwrap()
                .select_for_test("ai.approvals_in")
                .read(cx)
                .selected_value()
                .map(|label| label.to_string())
        })
    };
    let descriptor = crate::settings::registry::find("ai.approvals_in").unwrap();
    let crate::settings::registry::Kind::Choice { options } = &descriptor.kind else {
        panic!("a choice");
    };
    let labels: Vec<_> = options.iter().map(|(id, _)| descriptor.option_text(id).into_owned()).collect();
    assert_eq!(labels, ["Client, then app", "Only the app", "Only the client"]);
    assert_eq!(selected(&app, visual).as_deref(), Some("Client, then app"));

    // Only in the tablex app: the level the user has not chosen becomes `every`, and the older key follows.
    click(visual, "setting-control-ai.approvals_in".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    let ai = draft_of(&app, visual).ai;
    assert_eq!((ai.approval_route(), ai.agent_changes_level()), (ApprovalRoute::AppOnly, ApprovalLevel::Every));
    click(visual, "settings-apply".into());
    visual.executor().advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "app_only on disk", |_| read_approval_route(Some(&path)) == ApprovalRoute::AppOnly);
    assert_eq!(read_agent_changes(Some(&path)), ApprovalLevel::Every);
    let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written["ai"]["approvals_in"], "app_only");
    assert_eq!(written["ai"]["approve_in_app_only"], true, "an older tablex-mcp reads this key");
    assert!(engine_connect::profile::read_approve_in_app_only(Some(&path)));

    // Only in the MCP client: the app never shows a card; the older key is off.
    assert_eq!(selected(&app, visual).as_deref(), Some("Only the app"));
    click(visual, "setting-control-ai.approvals_in".into());
    visual.simulate_keystrokes("down enter");
    settle(visual);
    click(visual, "settings-apply".into());
    visual.executor().advance_clock(std::time::Duration::from_millis(400));
    wait_until(visual, "client_only on disk", |_| read_approval_route(Some(&path)) == ApprovalRoute::ClientOnly);
    let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written["ai"]["approve_in_app_only"], false);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

// ---- the page's scroll ------------------------------------------------------------------------

/// The Settings tab in a window that shows only part of a long page.
fn short_settings_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual) = settings_app(cx);
    visual.simulate_resize(gpui::size(gpui::px(1300.0), gpui::px(700.0)));
    open_settings_page(&app, visual);
    (app, visual)
}

fn settings_bounds(visual: &mut gpui::VisualTestContext, selector: &str) -> gpui::Bounds<gpui::Pixels> {
    visual
        .debug_bounds(leak(selector.to_owned()))
        .unwrap_or_else(|| panic!("{selector} is rendered"))
}

/// What of the page is on screen: the navigation beside it is as tall as the page's window.
fn settings_viewport(visual: &mut gpui::VisualTestContext) -> gpui::Bounds<gpui::Pixels> {
    let (content, nav) = (settings_bounds(visual, "settings-content"), settings_bounds(visual, "settings-nav"));
    gpui::Bounds::new(gpui::point(content.left(), nav.top()), gpui::size(content.size.width, nav.size.height))
}

fn wheel_down_settings(visual: &mut gpui::VisualTestContext, by: f32) {
    let position = settings_viewport(visual).center();
    visual.simulate_event(gpui::ScrollEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-by))),
        ..Default::default()
    });
    settle(visual);
}

fn search_settings(visual: &mut gpui::VisualTestContext, text: &str) {
    let search = settings_bounds(visual, "settings-search");
    visual.simulate_click(search.center(), Default::default());
    visual.simulate_input(text);
    settle(visual);
}

/// Searches `query`, clicks the result's page name and checks that the row is on screen.
fn jump_shows_the_row(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    query: &str,
    id: &str,
) {
    search_settings(visual, query);
    click(visual, format!("setting-goto-{id}"));
    // The Editor page's formatter scan changes a row above its last groups when it answers.
    let start = std::time::Instant::now();
    while app.read_with(visual, |this, _| this.format_ui.scan_task.is_some()) {
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "the formatter scan");
        std::thread::sleep(std::time::Duration::from_millis(1));
        settle(visual);
    }
    let (view, row) = (settings_viewport(visual), settings_bounds(visual, &format!("setting-{id}")));
    assert!(
        row.top() >= view.top() && row.bottom() <= view.bottom(),
        "{id}: the row at {row:?} is outside the page {view:?}"
    );
}

#[gpui::test]
fn a_search_result_far_down_the_ai_page_scrolls_to_its_row(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = short_settings_app(cx);
    jump_shows_the_row(&app, visual, "Base URL", "ai.base_url");
}

#[gpui::test]
fn a_search_result_far_down_the_editor_page_scrolls_to_its_row(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = short_settings_app(cx);
    jump_shows_the_row(&app, visual, "Smart case", "editor.vim_smart_case");
}

#[gpui::test]
fn another_settings_page_starts_at_its_top(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (_app, visual) = short_settings_app(cx);
    settings_nav(visual, "editor");
    let top = settings_bounds(visual, "settings-reset-section-editor").top();
    wheel_down_settings(visual, 600.0);
    assert!(
        settings_bounds(visual, "settings-reset-section-editor").top() < top - gpui::px(300.0),
        "the wheel scrolls the page"
    );
    settings_nav(visual, "ai");
    assert_eq!(settings_bounds(visual, "settings-reset-section-ai").top(), top);
}

#[gpui::test]
fn a_new_query_shows_its_results_from_the_top(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (_app, visual) = short_settings_app(cx);
    search_settings(visual, "e");
    let top = settings_bounds(visual, "settings-result-count").top();
    wheel_down_settings(visual, 600.0);
    assert!(settings_bounds(visual, "settings-result-count").top() < top - gpui::px(300.0), "the wheel scrolls the results");
    visual.simulate_input("r");
    settle(visual);
    assert_eq!(settings_bounds(visual, "settings-result-count").top(), top);
}

#[gpui::test]
fn tab_brings_a_settings_field_below_the_page_into_view(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (_app, visual) = short_settings_app(cx);
    settings_nav(visual, "editor");
    let top = settings_bounds(visual, "settings-reset-section-editor").top();
    click(visual, "setting-control-editor.tab_size".into());
    for _ in 0..12 {
        visual.simulate_keystrokes("tab");
        settle(visual);
    }
    assert!(settings_bounds(visual, "settings-reset-section-editor").top() < top, "the focused field scrolled the page");
}
