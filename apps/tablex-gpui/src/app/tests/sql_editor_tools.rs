// The SQL editor's Text tools, Locate in Sidebar, user snippets, live diagnostics, the place a failed
// Format SQL points at, and keywords recased on Space: driven through the context menu's rows, the
// actions they dispatch, the palette, real keystrokes and the Settings page. Settings and the snippets
// file are the test app's own (a temporary data dir), never the user's.

use crate::sql_text::TextTool;
use super::text_tools::RunTextTool;

fn tools_menu_titles() -> Vec<String> {
    let rows = crate::app::assistant::editor_menu_rows(crate::app::assistant::Editing { cut: true, copy: true, paste: true }, Default::default());
    let text = rows.iter().find(|row| row.label == "Text").expect("a Text submenu");
    text.submenu.iter().filter(|row| row.action.is_some()).map(|row| row.label.to_owned()).collect()
}

fn run_tool(rig: &mut ExplainRig<'_>, tool: TextTool) {
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(RunTextTool(tool)), cx));
    settle(rig.visual);
}

fn selected_text(rig: &ExplainRig<'_>, tab: u64) -> String {
    let editor = sql_editor(rig, tab);
    rig.app.read_with(rig.visual, |_, cx| editor.read(cx).selected_value().to_string())
}

fn cursor_at(rig: &ExplainRig<'_>, tab: u64) -> usize {
    let editor = sql_editor(rig, tab);
    rig.app.read_with(rig.visual, |_, cx| editor.read(cx).cursor())
}

fn set_editor_settings(rig: &mut ExplainRig<'_>, edit: impl FnOnce(&mut crate::settings::EditorSettings)) {
    sql_set_settings(rig, |settings| edit(&mut settings.editor));
}

#[gpui::test]
fn the_context_menu_has_a_text_submenu_and_the_palette_lists_every_tool(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    rig.tab(ConnectionKind::Postgres, "select 1");
    let titles = tools_menu_titles();
    for title in [
        "Expand * to Columns",
        "Paste as IN List",
        "Lines to Comma List",
        "Lines to Quoted List",
        "Comma List to Lines",
        "Cycle Naming Style",
        "UPPERCASE",
        "lowercase",
        "Title Case",
        "Keywords to UPPERCASE",
        "Keywords to lowercase",
        "Compress to One Line",
        "Compress to One Line, Dropping Comments",
        "Delete Empty Lines",
    ] {
        assert!(titles.iter().any(|t| t == title), "{title} in the menu {titles:?}");
    }
    // The menu is greyed where the editor takes no changes; the rows after Format SQL are there.
    let rows = crate::app::assistant::editor_menu_rows(crate::app::assistant::Editing { cut: false, copy: false, paste: false }, Default::default());
    assert!(rows.iter().find(|row| row.label == "Text").is_some_and(|row| row.disabled));
    let labels: Vec<&str> = rows.iter().map(|row| row.label).collect();
    assert!(labels.contains(&"Locate in Sidebar") && labels.contains(&"Add Snippet from Selection"), "{labels:?}");
    assert!(rows.iter().find(|row| row.label == "Add Snippet from Selection").is_some_and(|row| row.disabled), "no selection, no snippet");

    let palette = rig.app.update(rig.visual, |this, _| this.palette_action_titles());
    for title in titles.iter().map(String::as_str).chain(["Locate in Sidebar", "Add Snippet from Selection", "Manage Snippets"]) {
        assert!(palette.iter().any(|t| t == title), "{title} in the palette {palette:?}");
    }
}

#[gpui::test]
fn a_text_tool_changes_the_selection_as_one_undo_step_and_keeps_it_selected(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let original = "select user_id, 'a_b' from order_items where x = 1";
    let tab = rig.tab(ConnectionKind::Postgres, original);
    sql_select(&mut rig, tab, 0..original.len());
    run_tool(&mut rig, TextTool::CycleNaming);
    let camel = "select userId, 'a_b' from orderItems where x = 1";
    assert_eq!(sql_text(&rig, tab), camel);
    assert_eq!(selected_text(&rig, tab), camel, "the changed text stays selected");
    assert_eq!(sql_tab_text(&rig, tab), camel, "and the tab holds it");
    run_tool(&mut rig, TextTool::CycleNaming);
    assert_eq!(sql_text(&rig, tab), "select UserId, 'a_b' from OrderItems where X = 1", "every name goes to the same style");

    sql_select(&mut rig, tab, 0..0);
    rig.visual.simulate_keystrokes(&sql_primary("z"));
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), camel, "one undo step each");
    rig.visual.simulate_keystrokes(&sql_primary("z"));
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), original);
}

#[gpui::test]
fn with_no_selection_a_tool_works_on_its_word_statement_or_text(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let original = "select a from t;\nselect b from u;\n\n\nselect c";
    let tab = rig.tab(ConnectionKind::Postgres, original);
    // The word under the caret.
    let at = original.find("from u").unwrap() + 2;
    sql_select(&mut rig, tab, at..at);
    run_tool(&mut rig, TextTool::Upper);
    assert_eq!(sql_text(&rig, tab), "select a from t;\nselect b FROM u;\n\n\nselect c");
    // The statement the caret is in.
    run_tool(&mut rig, TextTool::KeywordsLower);
    assert_eq!(sql_text(&rig, tab), original, "only the second statement was read");
    let first = original.find("select a").unwrap() + 3;
    sql_select(&mut rig, tab, first..first);
    run_tool(&mut rig, TextTool::KeywordsUpper);
    assert_eq!(sql_text(&rig, tab), "SELECT a FROM t;\nselect b from u;\n\n\nselect c", "keywords of the first statement only");
    // The whole text.
    run_tool(&mut rig, TextTool::DeleteEmptyLines);
    assert_eq!(sql_text(&rig, tab), "SELECT a FROM t;\nselect b from u;\nselect c");
    // A statement on one line.
    sql_select(&mut rig, tab, 0..0);
    run_tool(&mut rig, TextTool::CompressToOneLine);
    assert_eq!(sql_text(&rig, tab), "SELECT a FROM t;\nselect b from u;\nselect c", "already one line: nothing changed");
}

#[gpui::test]
fn compress_puts_the_statement_on_one_line_and_keeps_its_comments_safe(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let original = "select a, -- first\n  b\nfrom t;\nselect 2";
    let tab = rig.tab(ConnectionKind::Postgres, original);
    sql_select(&mut rig, tab, 2..2);
    run_tool(&mut rig, TextTool::CompressToOneLine);
    assert_eq!(sql_text(&rig, tab), "select a, /* first */ b from t;\nselect 2");
    // Or with the comment left out.
    let again = rig.tab(ConnectionKind::Postgres, original);
    sql_select(&mut rig, again, 2..2);
    run_tool(&mut rig, TextTool::CompressDroppingComments);
    assert_eq!(sql_text(&rig, again), "select a, b from t;\nselect 2");
}

#[gpui::test]
fn paste_as_in_list_puts_the_clipboard_in_at_the_caret_quoted_for_the_dialect(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let tab = rig.tab(ConnectionKind::Postgres, "select * from t where id in ");
    let end = sql_text(&rig, tab).len();
    sql_select(&mut rig, tab, end..end);
    vc_set_clipboard(rig.visual, "1\n2\nabc\no'brien\nnull\n");
    run_tool(&mut rig, TextTool::PasteAsInList);
    assert_eq!(sql_text(&rig, tab), "select * from t where id in (1, 2, 'abc', 'o''brien', null)");
    assert_eq!(cursor_at(&rig, tab), sql_text(&rig, tab).len(), "the caret is after it");

    // It replaces a selection, and a MySQL backslash is doubled.
    let mysql = rig.tab(ConnectionKind::Mysql, "select * from t where p in (x)");
    let at = sql_text(&rig, mysql).find('x').unwrap();
    sql_select(&mut rig, mysql, at..at + 1);
    vc_set_clipboard(rig.visual, "a\\b\t7");
    run_tool(&mut rig, TextTool::PasteAsInList);
    assert_eq!(sql_text(&rig, mysql), "select * from t where p in (('a\\\\b', 7))");
}

#[gpui::test]
fn the_list_tools_convert_lines_and_comma_lists(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let tab = rig.tab(ConnectionKind::Postgres, "a\n b\nc");
    sql_select(&mut rig, tab, 0..0);
    run_tool(&mut rig, TextTool::LinesToList);
    assert_eq!(sql_text(&rig, tab), "a, b, c");
    run_tool(&mut rig, TextTool::ListToLines);
    assert_eq!(sql_text(&rig, tab), "a\nb\nc");
    run_tool(&mut rig, TextTool::LinesToQuotedList);
    assert_eq!(sql_text(&rig, tab), "'a', 'b', 'c'");
    run_tool(&mut rig, TextTool::ListToLines);
    assert_eq!(sql_text(&rig, tab), "a\nb\nc");
}

#[gpui::test]
fn a_tool_with_nothing_to_do_says_so_and_changes_nothing(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let tab = rig.tab(ConnectionKind::Postgres, "select 1");
    sql_select(&mut rig, tab, 0..0);
    let before = sql_notes(&mut rig);
    run_tool(&mut rig, TextTool::KeywordsUpper);
    assert_eq!(sql_text(&rig, tab), "SELECT 1");
    run_tool(&mut rig, TextTool::KeywordsUpper);
    assert_eq!(sql_text(&rig, tab), "SELECT 1");
    assert_eq!(sql_notes(&mut rig), before + 1, "the second run said that nothing changes");
    // The clipboard has nothing to list.
    vc_set_clipboard(rig.visual, "  \n");
    run_tool(&mut rig, TextTool::PasteAsInList);
    assert_eq!(sql_text(&rig, tab), "SELECT 1");
    assert_eq!(sql_notes(&mut rig), before + 2);
}

#[gpui::test]
fn the_palette_runs_a_text_tool_on_the_active_editor_only(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let tab = rig.tab(ConnectionKind::Postgres, "select order_id from order_items");
    let all = sql_text(&rig, tab).len();
    sql_select(&mut rig, tab, 0..all);
    palette_open(rig.visual);
    palette_type(rig.visual, "naming style");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), "select orderId from orderItems");
}

// ---- Expand * ------------------------------------------------------------------------------------

#[gpui::test]
fn expand_star_puts_the_columns_in_when_they_are_cached_and_asks_for_them_when_they_are_not(cx: &mut TestAppContext) {
    let (_, visual, editor) = new_query_in_fixture_schema(cx);
    type_in_editor(visual, "select * from orders");
    visual.simulate_keystrokes("escape home");
    settle(visual);
    // The columns of `orders` are not cached: the tool asks (the way Ctrl+Space after the star does) and they go in when they arrive.
    visual.update(|window, cx| window.dispatch_action(Box::new(RunTextTool(TextTool::ExpandStar)), cx));
    settle(visual);
    assert_eq!(
        editor_value(&editor, visual),
        "select id, name, status, active, created, score, big_number, payload from orders"
    );
    // Cached now: a second statement is expanded at once, qualified by the alias, as one undo step.
    type_in_editor(visual, "select o.*, o.id from orders o");
    visual.simulate_keystrokes("escape home");
    visual.update(|window, cx| window.dispatch_action(Box::new(RunTextTool(TextTool::ExpandStar)), cx));
    settle(visual);
    assert_eq!(
        editor_value(&editor, visual),
        "select o.id, o.name, o.status, o.active, o.created, o.score, o.big_number, o.payload, o.id from orders o"
    );
    visual.simulate_keystrokes("secondary-z");
    settle(visual);
    assert_eq!(editor_value(&editor, visual), "select o.*, o.id from orders o");
}

#[gpui::test]
fn expand_star_leaves_a_text_with_no_select_star_alone_and_says_so(cx: &mut TestAppContext) {
    let (_, visual, editor) = new_query_in_fixture_schema(cx);
    type_in_editor(visual, "select count(*) from orders");
    let before = visual.update(|window, cx| window.notifications(cx).len());
    visual.update(|window, cx| window.dispatch_action(Box::new(RunTextTool(TextTool::ExpandStar)), cx));
    settle(visual);
    assert_eq!(editor_value(&editor, visual), "select count(*) from orders");
    assert_eq!(visual.update(|window, cx| window.notifications(cx).len()), before + 1);
}

// ---- Locate in Sidebar ---------------------------------------------------------------------------

#[gpui::test]
fn locate_in_sidebar_selects_the_table_under_the_caret_or_the_table_of_its_alias(cx: &mut TestAppContext) {
    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    type_in_editor(visual, "select o.id from orders o");
    let orders = NavigatorNodeId::Object {
        connection: crate::ui_fixture::POSTGRES_ID.into(),
        database: "warehouse".into(),
        schema: "public".into(),
        object: "orders".into(),
    };
    let select_elsewhere = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.update(visual, |this, _| {
            this.navigator.select_visible(&NavigatorNodeId::Connection { connection: crate::ui_fixture::POSTGRES_ID.into() }, false, false);
        });
    };
    let selected = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| app.read_with(visual, |this, _| this.navigator.selected().cloned());
    let caret_at = |visual: &mut gpui::VisualTestContext, offset: usize| {
        visual.update(|window, cx| {
            editor.update(cx, |state, cx| {
                state.set_selected_range(offset..offset, cx);
                state.focus(window, cx);
            })
        });
    };
    // On the table's name.
    select_elsewhere(&app, visual);
    caret_at(visual, "select o.id from ord".len());
    visual.update(|window, cx| window.dispatch_action(Box::new(LocateInSidebar), cx));
    settle(visual);
    let why = app.read_with(visual, |this, _| (this.sidebar.locate_error.clone(), this.workspace.active_tab().map(|tab| (tab.database.clone(), tab.schema.clone()))));
    assert_eq!(selected(&app, visual), Some(orders.clone()), "{why:?}");
    // On the alias (a column of it): the same table.
    select_elsewhere(&app, visual);
    caret_at(visual, "select o".len());
    visual.update(|window, cx| app.update(cx, |this, cx| command_palette::StaticAction::LocateInSidebar.run(this, window, cx)));
    settle(visual);
    assert_eq!(selected(&app, visual), Some(orders));
    // Not on a name: it says so and selects nothing new.
    select_elsewhere(&app, visual);
    caret_at(visual, "select o.id ".len());
    let before = visual.update(|window, cx| window.notifications(cx).len());
    visual.update(|window, cx| window.dispatch_action(Box::new(LocateInSidebar), cx));
    settle(visual);
    assert_eq!(visual.update(|window, cx| window.notifications(cx).len()), before + 1);
    assert!(matches!(selected(&app, visual), Some(NavigatorNodeId::Connection { .. })));
}

// ---- Format SQL: where it failed -----------------------------------------------------------------

#[gpui::test]
fn a_format_that_fails_moves_the_caret_to_the_place_and_underlines_it(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let original = "select a,\n  b from t\nwhere name = 'abc";
    let tab = rig.tab(ConnectionKind::Postgres, original);
    sql_select(&mut rig, tab, 0..0);
    let before = sql_notes(&mut rig);
    let editor = sql_editor(&rig, tab);
    rig.visual.simulate_keystrokes(&sql_chord("editor.format_sql"));
    // The formatter runs on a thread of its own.
    wait_until(rig.visual, "the format's answer", |visual| !diagnostics_of(&editor, visual).is_empty());
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), original, "the text is as it was");
    let at = original.find("'abc").unwrap();
    assert_eq!(cursor_at(&rig, tab), at, "the caret is on the unclosed string");
    assert_eq!(sql_notes(&mut rig), before + 1);
    let found = diagnostics_of(&editor, rig.visual);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, at..original.len());
    assert!(found[0].1.contains("not closed"), "{found:?}");
    // The next edit takes the underline away (the editor's own rule).
    rig.visual.simulate_input("x");
    settle(rig.visual);
    assert!(diagnostics_of(&editor, rig.visual).is_empty());
}

/// What a tool or an external command that names a line and a column makes of the caret.
#[gpui::test]
fn a_formatter_that_names_a_line_and_a_column_gets_the_caret_there(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let original = "select a\nfrom t\nwhere x = = 1";
    let tab = rig.tab(ConnectionKind::Postgres, original);
    sql_select(&mut rig, tab, 0..0);
    let editor = sql_editor(&rig, tab);
    let error = crate::sql_format::FormatError::Failed("line 3, column 11: unparsable section".into());
    rig.app.update_in(rig.visual, |this, window, cx| {
        let at = this.point_at_format_error_for_test(tab, original, &(0..original.len()), &error, window, cx);
        assert_eq!(at, Some((3, 11)));
    });
    let column = original.rfind('=').unwrap();
    assert_eq!(cursor_at(&rig, tab), column);
    assert_eq!(diagnostics_of(&editor, rig.visual).len(), 1);
}

/// The reason of a refused format is in the language of the interface, not the guard's English.
#[test]
fn the_reason_of_a_refused_format_is_in_the_language_of_the_interface() {
    use crate::sql_format::guard::GuardViolation;
    let error = crate::sql_format::FormatError::Refused(GuardViolation::TokenChanged { index: 2 });
    crate::i18n::set(crate::i18n::Locale::En);
    assert_eq!(crate::app::sql_editor::format_reason(&error), "the formatter changed token 3 of the statement");
    crate::i18n::set(crate::i18n::Locale::Vi);
    assert_eq!(crate::app::sql_editor::format_reason(&error), "trình định dạng đã đổi token thứ 3 của câu lệnh");
    let unclosed = crate::sql_format::FormatError::Refused(GuardViolation::Unterminated);
    assert!(crate::app::sql_editor::format_reason(&unclosed).contains("chưa được đóng"));
    crate::i18n::set(crate::i18n::Locale::En);
    assert_eq!(crate::app::sql_editor::format_reason(&crate::sql_format::FormatError::Failed("x".into())), "x");
}

fn diagnostics_of(editor: &gpui::Entity<EditorState>, visual: &gpui::VisualTestContext) -> Vec<(std::ops::Range<usize>, String)> {
    visual.cx.read(|cx| {
        editor
            .read(cx)
            .diagnostics()
            .map(|set| set.iter().map(|entry| (entry.range.clone(), entry.message.to_string())).collect())
            .unwrap_or_default()
    })
}

// ---- keywords recased on Space ------------------------------------------------------------------

#[gpui::test]
fn a_space_after_a_keyword_recases_it_when_the_setting_is_on(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let tab = rig.tab(ConnectionKind::Postgres, "");
    set_editor_settings(&mut rig, |editor| {
        editor.recase_keywords_on_space = true;
        editor.format_keyword_case = crate::settings::KeywordCase::Upper;
    });
    sql_select(&mut rig, tab, 0..0);
    rig.visual.simulate_input("select a, t.order from t where x = 1 and y in ");
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), "SELECT a, t.order FROM t WHERE x = 1 AND y IN ", "keywords only: not a name, or what follows a dot");
    assert_eq!(cursor_at(&rig, tab), sql_text(&rig, tab).len(), "the caret stays where typing goes on");

    // Lower case follows the setting; a keyword at the very end (no space yet) is left alone.
    let all = sql_text(&rig, tab).len();
    sql_select(&mut rig, tab, 0..all);
    rig.visual.simulate_keystrokes("backspace");
    set_editor_settings(&mut rig, |editor| editor.format_keyword_case = crate::settings::KeywordCase::Lower);
    rig.visual.simulate_input("SELECT A FROM T WHERE");
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), "select A from T WHERE");

    // Not inside a string or a comment.
    for text in ["select 'a from", "-- select a from"] {
        let editor = sql_editor(&rig, tab);
        rig.visual.update(|window, cx| editor.update(cx, |state, cx| state.set_value(text, window, cx)));
        sql_select(&mut rig, tab, text.len()..text.len());
        set_editor_settings(&mut rig, |editor| editor.format_keyword_case = crate::settings::KeywordCase::Upper);
        rig.visual.simulate_input(" ");
        settle(rig.visual);
        assert_eq!(sql_text(&rig, tab), format!("{text} "), "{text}");
    }
}

#[gpui::test]
fn an_edit_above_the_place_the_lexer_starts_at_makes_it_start_again_from_the_top(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let tab = rig.tab(ConnectionKind::Postgres, "");
    set_editor_settings(&mut rig, |editor| {
        editor.recase_keywords_on_space = true;
        editor.format_keyword_case = crate::settings::KeywordCase::Upper;
    });
    let editor = sql_editor(&rig, tab);
    rig.visual.update(|window, cx| editor.update(cx, |state, cx| state.set_value("select 1\nfrom t\n", window, cx)));
    let end = sql_text(&rig, tab).len();
    sql_select(&mut rig, tab, end..end);
    rig.visual.simulate_input("where ");
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), "select 1\nfrom t\nWHERE ");
    let safe = rig.app.update(rig.visual, |this, _| this.query_editors.lex_safe.get(&tab).copied());
    assert_eq!(safe, Some("select 1\nfrom t\n".len()), "the line start the next keyword is read from");

    // A comment opened above it: the keyword below is in the comment now, though the old place said not.
    sql_select(&mut rig, tab, 0..0);
    rig.visual.simulate_input("/* ");
    settle(rig.visual);
    let end = sql_text(&rig, tab).len();
    sql_select(&mut rig, tab, end..end);
    rig.visual.simulate_input("and ");
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), "/* select 1\nfrom t\nWHERE and ");
}

#[gpui::test]
fn recasing_on_space_is_off_by_default_and_does_nothing_for_keep_as_typed(cx: &mut TestAppContext) {
    assert!(!crate::settings::EditorSettings::default().recase_keywords_on_space);
    let mut rig = ExplainRig::new(cx);
    let tab = rig.tab(ConnectionKind::Postgres, "");
    sql_select(&mut rig, tab, 0..0);
    rig.visual.simulate_input("select a from t ");
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), "select a from t ", "the default leaves what is typed");
    set_editor_settings(&mut rig, |editor| {
        editor.recase_keywords_on_space = true;
        editor.format_keyword_case = crate::settings::KeywordCase::Keep;
    });
    let all = sql_text(&rig, tab).len();
    sql_select(&mut rig, tab, 0..all);
    rig.visual.simulate_input("select a from t ");
    settle(rig.visual);
    assert_eq!(sql_text(&rig, tab), "select a from t ");
}

// ---- user snippets --------------------------------------------------------------------------------

fn snippet_rig(cx: &mut TestAppContext) -> (ExplainRig<'_>, u64, std::path::PathBuf) {
    let mut rig = ExplainRig::new(cx);
    let path = test_data::private_file("snippets.json");
    rig.app.update(rig.visual, |this, _| this.snippets = snippets_ui::SnippetsUi::new(Some(path.clone())));
    let tab = rig.tab(ConnectionKind::Postgres, "");
    (rig, tab, path)
}

fn snippets_page(rig: &mut ExplainRig<'_>) {
    rig.app.update_in(rig.visual, |this, window, cx| this.open_snippets_manager(window, cx));
    settle(rig.visual);
    assert!(rig.rendered("settings-snippets"), "the Snippets page is open");
}

fn user_snippets_of(rig: &ExplainRig<'_>) -> Vec<crate::snippets::Snippet> {
    rig.app.read_with(rig.visual, |this, _| this.snippets.user.clone())
}

#[gpui::test]
fn the_snippets_page_adds_edits_and_deletes_a_snippet_and_keeps_them_in_the_file(cx: &mut TestAppContext) {
    let (mut rig, _tab, path) = snippet_rig(cx);
    snippets_page(&mut rig);
    assert!(rig.rendered("snippets-empty"));
    rig.click("snippet-add");
    assert!(rig.rendered("snippet-save"), "the dialog is open");
    for (selector, text) in [("snippet-name", "Count rows"), ("snippet-prefix", "cnt"), ("snippet-body", "select count(*) from $0;")] {
        rig.click(selector);
        rig.visual.simulate_input(text);
        settle(rig.visual);
    }
    rig.click("snippet-save");
    let saved = user_snippets_of(&rig);
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!((saved[0].name.as_str(), saved[0].prefix.as_str(), saved[0].body.as_str()), ("Count rows", "cnt", "select count(*) from $0;"));
    assert!(!rig.rendered("snippet-save"), "the dialog closed");
    assert!(rig.rendered(&format!("snippet-row-{}", saved[0].id)));
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(on_disk.contains("\"version\": 1") && on_disk.contains("Count rows"), "{on_disk}");

    // Edit: the dialog starts with what the snippet has; a new prefix replaces the old one.
    let id = saved[0].id.clone();
    rig.click(Box::leak(format!("snippet-edit-{id}").into_boxed_str()));
    rig.click("snippet-prefix");
    rig.visual.simulate_keystrokes("secondary-a");
    rig.visual.simulate_input("rows");
    rig.click("snippet-save");
    let edited = user_snippets_of(&rig);
    assert_eq!(edited.len(), 1);
    assert_eq!((edited[0].id.as_str(), edited[0].prefix.as_str(), edited[0].name.as_str()), (id.as_str(), "rows", "Count rows"));

    // Delete.
    rig.click(Box::leak(format!("snippet-delete-{id}").into_boxed_str()));
    assert!(user_snippets_of(&rig).is_empty());
    assert!(rig.rendered("snippets-empty"));
    assert!(!std::fs::read_to_string(&path).unwrap().contains("Count rows"));
}

#[gpui::test]
fn a_snippet_that_cannot_be_saved_is_refused_in_the_dialog(cx: &mut TestAppContext) {
    let (mut rig, _tab, path) = snippet_rig(cx);
    snippets_page(&mut rig);
    rig.click("snippet-add");
    rig.click("snippet-name");
    rig.visual.simulate_input("No prefix");
    rig.click("snippet-save");
    assert!(rig.rendered("snippet-error"), "the empty prefix is said");
    assert!(rig.rendered("snippet-save"), "the dialog stays");
    assert!(user_snippets_of(&rig).is_empty());
    assert!(!path.exists(), "nothing was written");
}

#[gpui::test]
fn a_snippet_is_offered_by_its_prefix_and_inserted_with_the_caret_at_its_zero_stop(cx: &mut TestAppContext) {
    let (mut rig, tab, _path) = snippet_rig(cx);
    let saved = rig.app.update(rig.visual, |this, cx| {
        this.save_user_snippet(crate::snippets::Snippet::new("Count rows", "cnt", "select count(*) from $0;"), cx)
    });
    assert_eq!(saved, Ok(()));
    let editor = sql_editor(&rig, tab);
    sql_select(&mut rig, tab, 0..0);
    rig.visual.simulate_input("cn");
    settle(rig.visual);
    let (open, labels, _) = menu_state(&editor, rig.visual);
    assert!(open && labels.first().map(String::as_str) == Some("Count rows"), "{labels:?}");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert_eq!(editor_value(&editor, rig.visual), "select count(*) from ;");
    assert_eq!(cursor_of(&editor, rig.visual), "select count(*) from ".len(), "the caret is at $0");
}

#[gpui::test]
fn add_snippet_from_selection_opens_the_dialog_with_the_selected_text(cx: &mut TestAppContext) {
    let (mut rig, tab, _path) = snippet_rig(cx);
    let text = "select * from t where id = $1";
    rig.app.update(rig.visual, |this, _| this.workspace.tab_mut(tab).unwrap().sql = text.into());
    let editor = sql_editor(&rig, tab);
    rig.visual.update(|window, cx| editor.update(cx, |state, cx| state.set_value(text, window, cx)));
    sql_select(&mut rig, tab, 0..text.len());
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(AddSnippetFromSelection), cx));
    settle(rig.visual);
    assert!(rig.rendered("snippet-save"), "the dialog is open");
    rig.click("snippet-prefix");
    rig.visual.simulate_input("byid");
    rig.click("snippet-save");
    let saved = user_snippets_of(&rig);
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(saved[0].prefix, "byid");
    assert_eq!(saved[0].name, "byid", "no name: the prefix names it");
    assert_eq!(saved[0].body, "select * from t where id = \\$1", "a dollar of the text is not a tab stop");
    assert_eq!(crate::snippets::expand(&saved[0].body).text, text, "and inserts as it was");

    // No selection: it says so and opens nothing.
    rig.visual.update(|_, cx| editor.update(cx, |state, cx| state.set_selected_range(0..0, cx)));
    let before = sql_notes(&mut rig);
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(AddSnippetFromSelection), cx));
    settle(rig.visual);
    assert_eq!(sql_notes(&mut rig), before + 1);
    assert!(!rig.rendered("snippet-save"));
}

#[gpui::test]
fn the_snippets_of_a_source_are_offered_and_listed_read_only(cx: &mut TestAppContext) {
    let (mut rig, tab, _path) = snippet_rig(cx);
    let root = std::env::temp_dir().join(format!("tablex-snippet-source-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("snippets")).unwrap();
    std::fs::write(root.join("snippets/top10.sql"), "-- name: Top ten\nselect * from ${1:t} limit 10;\n").unwrap();
    let source = std::sync::Arc::new(crate::snippets::FolderSource { root: root.clone(), label: "shop project".into() });
    rig.app.update(rig.visual, |this, cx| this.add_snippet_source(source, cx));
    let editor = sql_editor(&rig, tab);
    sql_select(&mut rig, tab, 0..0);
    rig.visual.simulate_input("top1");
    settle(rig.visual);
    let (open, labels, details) = menu_state(&editor, rig.visual);
    assert!(open && labels.first().map(String::as_str) == Some("Top ten"), "{labels:?}");
    assert_eq!(details[0].as_deref(), Some("shop project"));
    snippets_page(&mut rig);
    assert!(rig.rendered("snippet-row-top10-Top ten"));
    assert!(!rig.rendered("snippet-edit-top10-Top ten") && !rig.rendered("snippet-delete-top10-Top ten"), "a project's snippet is read only");
    // The user's own come first, and the source reads again on demand.
    std::fs::write(root.join("snippets/top5.sql"), "select 5;").unwrap();
    rig.app.update(rig.visual, |this, cx| this.reload_snippet_sources(cx));
    let all = rig.app.read_with(rig.visual, |this, _| this.snippets.all.iter().map(|s| s.prefix.clone()).collect::<Vec<_>>());
    assert_eq!(all, ["top10", "top5"]);
}

#[gpui::test]
fn a_snippets_file_from_a_newer_version_is_left_alone_and_nothing_is_saved_over_it(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let path = test_data::private_file("snippets.json");
    let newer = r#"{"version": 99, "snippets": [{"id": "x", "name": "n", "prefix": "p", "body": "select 1", "color": "red"}]}"#;
    std::fs::write(&path, newer).unwrap();
    rig.app.update(rig.visual, |this, _| this.snippets = snippets_ui::SnippetsUi::new(Some(path.clone())));
    rig.tab(ConnectionKind::Postgres, "");
    snippets_page(&mut rig);
    assert!(rig.rendered("snippets-error"), "the page says the file was not read");
    let refused = rig.app.update(rig.visual, |this, cx| this.save_user_snippet(crate::snippets::Snippet::new("a", "a", "select 2"), cx));
    assert!(refused.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), newer, "the file is as it was");
    assert!(rig.app.read_with(rig.visual, |this, _| this.snippets.all.is_empty()));
}

// ---- live diagnostics ---------------------------------------------------------------------------------

/// The Tables, Views and Materialized Views lists of the fixture's `public` schema count as fully loaded.
fn load_table_like_groups(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    app.update(visual, |this, _| {
        for group in [ObjectGroup::Tables, ObjectGroup::Views, ObjectGroup::MaterializedViews] {
            let id = navigator::object_group_id(crate::ui_fixture::POSTGRES_ID, "warehouse", "public", group);
            if this.navigator.loaded_children(&id).is_some() {
                continue;
            }
            let request = this.navigator.toggle_expansion(&id).request.expect("a load request");
            let generation = this.navigator.load_generation(&request).expect("a generation");
            this.navigator.apply_load(&request, generation, Ok(Vec::new()));
        }
    });
    settle(visual);
}

fn diagnostic_runs(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> usize {
    app.read_with(visual, |this, _| this.query_editors.diagnostics.values().map(|run| run.ran).sum())
}

fn pause(visual: &mut gpui::VisualTestContext) {
    visual.cx.executor().advance_clock(Duration::from_millis(400));
    settle(visual);
}

#[gpui::test]
fn the_statement_under_the_caret_is_checked_after_the_typing_pauses_and_the_message_says_why(cx: &mut TestAppContext) {
    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    load_table_like_groups(&app, visual);
    type_in_editor(visual, "select * from ordrs");
    // The keystrokes only started a timer.
    assert_eq!(diagnostic_runs(&app, visual), 0);
    assert!(diagnostics_of(&editor, visual).is_empty());
    pause(visual);
    assert_eq!(diagnostic_runs(&app, visual), 1);
    let found = diagnostics_of(&editor, visual);
    assert_eq!(found, [(14..19, "Unknown table ordrs".to_owned())]);
    // A known table, and an edit that is on its way, leave none.
    visual.simulate_keystrokes("backspace backspace");
    settle(visual);
    assert!(diagnostics_of(&editor, visual).is_empty(), "the editor drops them at every edit");
    visual.simulate_input("ers");
    pause(visual);
    assert_eq!(editor_value(&editor, visual), "select * from orders");
    assert!(diagnostics_of(&editor, visual).is_empty());
}

#[gpui::test]
fn an_unknown_column_of_a_table_whose_columns_are_loaded_is_underlined(cx: &mut TestAppContext) {
    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    load_table_like_groups(&app, visual);
    // The columns of `orders` are loaded in the background by the completion that typing `o.` asks.
    type_in_editor(visual, "select * from orders o where o.");
    visual.simulate_keystrokes("escape");
    type_in_editor(visual, "select o.stauts, o.id, nme from orders o where flag = 1");
    pause(visual);
    let mut found = diagnostics_of(&editor, visual);
    found.sort_by_key(|(range, _)| range.start);
    let text = editor_value(&editor, visual);
    let at = |word: &str| {
        let start = text.find(word).unwrap();
        start..start + word.len()
    };
    assert_eq!(
        found,
        [
            (at("stauts"), "Unknown column stauts in orders".to_owned()),
            (at("nme"), "Unknown column nme in orders".to_owned()),
            (at("flag"), "Unknown column flag in orders".to_owned()),
        ]
    );
}

#[gpui::test]
fn nothing_is_underlined_while_the_schema_is_not_loaded_or_the_setting_is_off(cx: &mut TestAppContext) {
    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    // The Views and Materialized Views lists of the schema are not loaded: a name cannot be called unknown.
    type_in_editor(visual, "select * from ordrs");
    pause(visual);
    assert_eq!(diagnostic_runs(&app, visual), 1, "it ran");
    assert!(diagnostics_of(&editor, visual).is_empty());
    // Loaded, but the check is off.
    load_table_like_groups(&app, visual);
    app.update(visual, |this, _| {
        let mut next = (**this.settings).clone();
        next.editor.live_diagnostics = false;
        *this.settings = std::sync::Arc::new(next);
    });
    type_in_editor(visual, "select * from ordrs");
    pause(visual);
    assert_eq!(diagnostic_runs(&app, visual), 1, "no check ran");
    assert!(diagnostics_of(&editor, visual).is_empty());
    // On again: the statement is checked at the next edit.
    app.update(visual, |this, _| {
        let mut next = (**this.settings).clone();
        next.editor.live_diagnostics = true;
        *this.settings = std::sync::Arc::new(next);
    });
    type_in_editor(visual, "select * from ordrs");
    pause(visual);
    assert_eq!(diagnostics_of(&editor, visual).len(), 1);
}

#[gpui::test]
fn turning_the_check_off_takes_the_underlines_away_and_the_setting_is_on_the_editor_page(cx: &mut TestAppContext) {
    assert!(crate::settings::EditorSettings::default().live_diagnostics);
    let found = crate::settings::registry::search("unknown tables").iter().map(|row| row.id).collect::<Vec<_>>();
    assert!(found.contains(&"editor.live_diagnostics"), "{found:?}");
    let found = crate::settings::registry::search("recase keywords").iter().map(|row| row.id).collect::<Vec<_>>();
    assert!(found.contains(&"editor.recase_keywords_on_space"), "{found:?}");

    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    load_table_like_groups(&app, visual);
    type_in_editor(visual, "select * from ordrs");
    pause(visual);
    assert_eq!(diagnostics_of(&editor, visual).len(), 1);
    app.update(visual, |this, cx| {
        let mut next = (**this.settings).clone();
        next.editor.live_diagnostics = false;
        this.apply_settings(next, None, cx);
    });
    settle(visual);
    assert!(diagnostics_of(&editor, visual).is_empty());
}

#[gpui::test]
fn typing_in_a_two_thousand_line_script_only_starts_a_timer(cx: &mut TestAppContext) {
    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    load_table_like_groups(&app, visual);
    let script: String = (0..2_000)
        .map(|line| format!("select o.id, o.name from orders o where o.score > {line} and o.status = 'x';\n"))
        .collect();
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    visual.update(|window, cx| editor.update(cx, |state, cx| state.set_value(script.clone(), window, cx)));
    let middle = script.len() / 2;
    visual.update(|window, cx| {
        editor.update(cx, |state, cx| {
            state.set_selected_range(middle..middle, cx);
            state.focus(window, cx);
        })
    });
    settle(visual);
    // What an edit costs: the one timer, however long the script.
    let started = Instant::now();
    app.update(visual, |this, cx| {
        for _ in 0..1_000 {
            this.schedule_sql_diagnostics(tab, cx);
        }
    });
    let per_edit = started.elapsed() / 1_000;
    assert!(per_edit < Duration::from_micros(500), "an edit costs {per_edit:?}");
    assert_eq!(diagnostic_runs(&app, visual), 0);
    // And the check itself, after the pause, on the UI thread: one statement, not the script.
    pause(visual);
    assert_eq!(diagnostic_runs(&app, visual), 1, "the timers of the earlier edits were replaced, one check ran");
    let took = app.read_with(visual, |this, _| this.query_editors.diagnostics[&tab].last_check);
    assert!(took < Duration::from_millis(30), "the check of a statement took {took:?} on the UI thread");
    eprintln!("a check of one statement of a 2,000 line script: {took:?} on the UI thread, {per_edit:?} per edit");
    assert!(diagnostics_of(&editor, visual).is_empty(), "every table and column of the script is known");
}
