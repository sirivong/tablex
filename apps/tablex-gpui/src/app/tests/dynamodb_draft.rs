// The insert editor's JSON is a view of a new DynamoDB item, never where an untouched value comes from: whatever way a value got
// into the row, opening the draft and confirming it unchanged sends exactly what was going to be sent. No server and no driver: the
// page is made by hand, as the driver gives it.

/// The page's columns and the type the driver reports for each.
const DRAFT_COLUMNS: [(&str, &str); 13] = [
    ("pk", "string"),
    ("sk", "decimal"),
    ("s", "string"),
    ("n", "decimal"),
    ("bool", "boolean"),
    ("nul", "null"),
    ("miss", "decimal"),
    ("b", "binary"),
    ("ss", "set<string>"),
    ("ns", "set<decimal>"),
    ("bs", "set<binary>"),
    ("l", "list"),
    ("m", "map"),
];
const DRAFT_DIGITS: &str = "12345678901234567890123456789012345678";
/// Strings that read as something else, and numbers spelled in ways JSON has not.
const DRAFT_STRINGS: [&str; 7] = ["5", "true", "null", "0x01", "007", "", " x "];
const DRAFT_NUMBERS: [&str; 6] = [".5", "+5", "007", "5.", "1E+100", DRAFT_DIGITS];

#[derive(Clone, Copy)]
enum DraftCell {
    Missing,
    Null,
    Is(&'static str),
}

/// Row 0 holds one value of each type; row 1 has the attribute row 0 misses; the others hold the odd spellings.
fn draft_rows() -> Vec<Vec<DraftCell>> {
    use DraftCell::{Is, Missing, Null};
    let base = vec![Is("a"), Is("1"), Is("text"), Is("42"), Is("true"), Null, Missing, Is("0x01ff"), Is(r#"["a","b"]"#), Is("[1,12345678901234567890123456789012345678]"), Is(r#"["0x01"]"#),
        Is(r#"[1,"1",{"x":null}]"#), Is(r#"{"k":0.1000000000000000000001}"#)];
    let mut second = base.clone();
    second[4] = Missing;
    second[6] = Is("7");
    let mut rows = vec![base.clone(), second];
    for (at, string) in DRAFT_STRINGS.into_iter().enumerate() {
        let mut row = base.clone();
        row[2] = Is(string);
        row[3] = Is(DRAFT_NUMBERS.get(at).copied().unwrap_or("-0.5e-7"));
        rows.push(row);
    }
    rows
}

/// Puts the page (again) into the fixture's tab, a DynamoDB table tab with nothing staged.
fn draft_page(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    use arrow_array::{ArrayRef, BinaryArray, BooleanArray, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    app.update(visual, |this, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = ConnectionKind::Dynamodb;
        saved.uri = "dynamodb://AKID@eu-west-1".into();
        let rows = draft_rows();
        let (fields, arrays): (Vec<Field>, Vec<ArrayRef>) = DRAFT_COLUMNS
            .iter()
            .enumerate()
            .map(|(column, (name, kind))| {
                let cells = rows.iter().map(|row| row[column]);
                let text = cells.clone().map(|cell| match cell {
                    DraftCell::Is(text) => Some(text),
                    DraftCell::Missing | DraftCell::Null => None,
                });
                let (data_type, array): (DataType, ArrayRef) = match *kind {
                    "boolean" => (DataType::Boolean, std::sync::Arc::new(BooleanArray::from(text.map(|text| text.map(|text| text == "true")).collect::<Vec<_>>()))),
                    "binary" => (DataType::Binary, std::sync::Arc::new(BinaryArray::from_iter(text.map(|text| text.map(|_| [1_u8, 255]))))),
                    _ => (DataType::Utf8, std::sync::Arc::new(StringArray::from(text.collect::<Vec<_>>()))),
                };
                let mut missing = vec![0_u8; rows.len().div_ceil(8)];
                for (row, cell) in cells.enumerate() {
                    if matches!(cell, DraftCell::Missing) {
                        missing[row / 8] |= 1 << (row % 8);
                    }
                }
                let mut field = Field::new(*name, data_type, true);
                if missing.iter().any(|byte| *byte != 0) {
                    let bitmap: String = missing.iter().map(|byte| format!("{byte:02x}")).collect();
                    field = field.with_metadata(std::collections::HashMap::from([(engine_driver_api::MISSING_CELLS_METADATA.to_owned(), bitmap)]));
                }
                (field, array)
            })
            .unzip();
        let batch = RecordBatch::try_new(std::sync::Arc::new(Schema::new(fields)), arrays).expect("a page");
        let tab = this.active_id();
        let target = this.workspace.tab_mut(tab).unwrap();
        target.database = "eu-west-1".into();
        target.schema = Some("eu-west-1".into());
        target.collection = "t".into();
        target.query_mode = Some(QueryMode::SqlTable);
        target.sql = "SELECT * FROM \"t\"".into();
        let connection = target.connection_id.clone();
        this.driver_runtime.capabilities.insert(connection, std::sync::Arc::new(engine_driver_api::DriverCapabilities::new("dynamodb", "DynamoDB", vec!["mutation.batch".into(), "mutation.insert".into(), "mutation.update".into()])));
        let runtime = this.workspace.runtime_mut(tab).unwrap();
        runtime.pending_edits.clear();
        runtime.pending_sql_rows.clear();
        runtime.pending_deleted_rows.clear();
        runtime.clear_pending_cell_texts();
        runtime.structure_columns = DRAFT_COLUMNS
            .iter()
            .enumerate()
            .map(|(at, (name, kind))| crate::catalog::CatalogColumn { name: (*name).into(), data_type: (*kind).into(), nullable: at > 1, primary_key: at < 2, is_generated: Some(false), auto_increment: Some(false), ..Default::default() })
            .collect();
        let source = crate::grid_arrow::ArrowGridSource::new(vec![std::sync::Arc::new(batch)]).with_driver_types(DRAFT_COLUMNS.map(|(_, kind)| kind.to_owned()));
        this.set_active_grid(crate::grid::GridState::new(crate::grid_source::GridContentSource::Arrow(source)));
        this.reset_active_view();
        this.view_mut(tab).detail_ui.error = None;
        cx.notify();
    });
    settle(visual);
}

struct DraftRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    tab: u64,
    failures: Vec<String>,
    checked: usize,
}

impl DraftRig<'_> {
    fn column(&self, name: &str) -> usize {
        DRAFT_COLUMNS.iter().position(|(column, _)| *column == name).unwrap()
    }

    fn reset(&mut self) {
        draft_page(&self.app, self.visual);
    }

    /// The inline editor, or the Value panel's (`detail`): opened on the cell, `text` set, confirmed.
    fn edit(&mut self, row: usize, column: &str, text: &str, detail: bool) {
        let (tab, position) = (self.tab, CellPosition { row, column: self.column(column) });
        if detail {
            self.app.update(self.visual, |this, cx| {
                this.select_grid_cell(tab, position);
                this.open_cell_detail_tab(tab, crate::cell_detail::CellDetailTab::Details, cx);
            });
            settle(self.visual);
            self.app.update_in(self.visual, |this, window, cx| this.open_cell_detail_editor(tab, window, cx));
            settle(self.visual);
            if let Some(editor) = self.app.read_with(self.visual, |this, _| this.view(tab).detail_ui.edit.as_ref().map(|edit| edit.editor.clone())) {
                self.app.update_in(self.visual, |this, window, cx| {
                    editor.set_value(text, window, cx);
                    this.commit_cell_detail_editor(tab, cx);
                });
            }
        } else {
            self.app.update_in(self.visual, |this, window, cx| this.begin_inline_edit(tab, position.row, position.column, window, cx));
            settle(self.visual);
            if let Some(editor) = self.app.read_with(self.visual, |this, _| this.view(tab).grid_ui.inline_edit.as_ref().map(|edit| edit.editor.clone())) {
                if let Some(input) = editor.as_input() {
                    input.update_in(self.visual, |state, window, cx| state.set_value(text, window, cx));
                }
                self.app.update_in(self.visual, |this, window, cx| {
                    this.commit_inline_edit(tab, InlineEditExit::Submit, Some(window), cx);
                    this.view_mut(tab).grid_ui.inline_edit = None;
                });
            }
        }
        settle(self.visual);
    }

    /// "Empty String" (`empty`) or "Set NULL" on the cell.
    fn command(&mut self, row: usize, column: &str, empty: bool) {
        let (tab, position) = (self.tab, CellPosition { row, column: self.column(column) });
        self.app.update_in(self.visual, |this, window, cx| {
            this.view(tab).grid_ui.selection.borrow_mut().select(position);
            match empty {
                true => {
                    let _ = this.generate_context_selection(tab, crate::app::results::context_menu::GenerateKind::EmptyString, cx);
                }
                false => this.set_context_selection_null(tab, window, cx),
            }
        });
        settle(self.visual);
        // A refusal is a dialog of its own.
        self.visual.simulate_keystrokes("escape");
        settle(self.visual);
    }

    /// The batch request the one staged insert is sent as.
    fn sent(&mut self, request: crate::staged_sql::InsertRowRequest) -> serde_json::Value {
        let tab = self.tab;
        self.app.update(self.visual, |this, _| {
            let target = this.workspace.tab(tab).unwrap().clone();
            let row = crate::workspace::PendingSqlRow::Insert { request, row: 0 };
            this.driver_sql_batch_request(&target, &[], std::slice::from_ref(&row)).expect("a batch").payload
        })
    }

    /// Opens the draft of `shown` (a staged insert, or a clone's row with the keys typed into the draft), confirms it unchanged
    /// and compares what would be sent.
    fn round_trip(&mut self, what: &str, shown: crate::staged_sql::InsertRowRequest, clone: bool) {
        let tab = self.tab;
        let (text, columns) = self.app.read_with(self.visual, |this, _| {
            let columns = this.sql_insert_columns(tab);
            (this.insert_editor_json(tab, &shown, &columns).expect("a draft"), columns)
        });
        let mut direct = shown.clone();
        let text = match clone {
            true => {
                direct.values.push(("pk".into(), MutationValue::Text("new".into())));
                direct.values.push(("sk".into(), MutationValue::Number("9".into())));
                text.replacen('{', "{\n  \"pk\": \"new\",\n  \"sk\": 9,", 1)
            }
            false => text,
        };
        let empty = crate::staged_sql::InsertRowRequest { values: Vec::new(), types: Vec::new(), ..shown.clone() };
        let draft = (shown, vec!["pk".to_owned(), "sk".to_owned()]);
        let confirmed = crate::app::results::mutations::insert_from_draft(&text, true, &columns, empty, Some(&draft.0), clone.then_some(draft.1.as_slice()));
        self.checked += 1;
        let expected = self.sent(direct);
        match confirmed {
            Ok(request) => {
                let sent = self.sent(request);
                if sent != expected {
                    let (was, now) = (&expected["changes"][0], &sent["changes"][0]);
                    let differs: Vec<String> = was["values"].as_object().into_iter().flatten().filter(|(name, value)| now["values"][name.as_str()] != **value || now["types"][name.as_str()] != was["types"][name.as_str()])
                        .map(|(name, value)| format!("{name}: {value} {} -> {} {}", was["types"][name.as_str()], now["values"][name.as_str()], now["types"][name.as_str()])).collect();
                    self.failures.push(format!("{what}: {}", differs.join(", ")));
                }
            }
            Err(error) => self.failures.push(format!("{what}: refused: {error}")),
        }
    }

    /// Clone Row of `row`, as it is now (staged edits included), round trip.
    fn clone_row(&mut self, what: &str, row: usize) {
        let tab = self.tab;
        match self.app.read_with(self.visual, |this, _| this.prepare_sql_clone(tab, row)) {
            Ok(crate::app::results::mutations::CloneSqlRow::NeedsValues { request, .. }) => self.round_trip(what, request, true),
            Ok(other) => panic!("{what}: {other:?}"),
            // What the text cannot tell the type of is not cloned at all.
            Err(error) if error.contains("several types") => {}
            Err(error) => {
                self.checked += 1;
                self.failures.push(format!("{what}: Clone Row refused: {error}"));
            }
        }
    }

    /// A new row with its keys, under row 0; the display row it is on.
    fn new_row(&mut self) -> usize {
        self.reset();
        let tab = self.tab;
        self.app.update(self.visual, |this, cx| {
            this.view(tab).grid_ui.selection.borrow_mut().select(CellPosition { row: 0, column: 0 });
            this.stage_empty_sql_insert(tab, cx)
        });
        settle(self.visual);
        let row = self.app.read_with(self.visual, |this, _| this.active_grid().staged_rows()[0]);
        self.edit(row, "pk", "new", false);
        self.edit(row, "sk", "9", false);
        row
    }

    fn staged(&self) -> crate::staged_sql::InsertRowRequest {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| this.workspace.runtime(tab).unwrap().staged_inserts().next().expect("a staged row").clone())
    }
}

/// S, N, BOOL, NULL, missing, B, SS, NS, BS, L and M, each got in as a loaded cell, an inline or Value panel edit, "Empty String",
/// "Set NULL", a clone, a new row's cell or the draft's own JSON: confirming the draft unchanged sends the same request.
#[gpui::test]
fn an_unchanged_draft_sends_what_was_going_to_be_sent_however_the_value_got_in(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    visual.simulate_resize(gpui::size(gpui::px(2400.0), gpui::px(900.0)));
    let tab = app.read_with(visual, |this, _| this.active_id());
    let mut rig = DraftRig { app, visual, tab, failures: Vec::new(), checked: 0 };
    // What an editor of each column is given; the first is also a value "as it comes".
    let edits: [(&str, &[&str]); 11] = [
        ("s", &DRAFT_STRINGS),
        ("n", &DRAFT_NUMBERS),
        ("bool", &["false", "1"]),
        ("nul", &["5", "abc"]),
        ("miss", &["7", ".5", "+5", "007", "5."]),
        ("b", &["0x0A0b", "0x"]),
        ("ss", &[r#"["z","5"]"#]),
        ("ns", &["[5, 7]"]),
        ("bs", &[r#"["0x0a"]"#]),
        ("l", &[r#"[1, "007", true]"#]),
        ("m", &[r#"{"a": "5"}"#]),
    ];
    // Loaded cells: every row of the page, cloned.
    for row in 0..draft_rows().len() {
        rig.reset();
        rig.clone_row(&format!("loaded row {row}, cloned"), row);
    }
    for (column, texts) in edits {
        for text in texts {
            for detail in [false, true] {
                rig.reset();
                rig.edit(0, column, text, detail);
                rig.clone_row(&format!("{column} {text:?} by the {} editor, cloned", if detail { "Value panel" } else { "inline" }), 0);
            }
            let row = rig.new_row();
            rig.edit(row, column, text, false);
            let shown = rig.staged();
            rig.round_trip(&format!("{column} {text:?} filled into a new row"), shown, false);
        }
        for empty in [true, false] {
            let name = if empty { "Empty String" } else { "Set NULL" };
            rig.reset();
            rig.command(0, column, empty);
            rig.clone_row(&format!("{column} after {name}, cloned"), 0);
            let row = rig.new_row();
            rig.edit(row, column, texts[0], false);
            rig.command(row, column, empty);
            let shown = rig.staged();
            rig.round_trip(&format!("{column} after {name} on a new row"), shown, false);
        }
    }
    // The draft's own JSON, confirmed once and then again.
    let typed: [(&str, &[&str]); 11] = [
        ("s", &[r#""5""#, r#""true""#, r#""null""#, r#""0x01""#, r#""007""#, r#""""#, r#"" x ""#, "5", "true", r#"{"a":1}"#]),
        ("n", &["0.5", "5", "1E+100", DRAFT_DIGITS, r#""007""#, "-0.5e-7"]),
        ("bool", &["true", "false", r#""true""#]),
        ("nul", &["null", r#""x""#]),
        ("miss", &["7", r#""7""#]),
        ("b", &[r#""0x0aff""#]),
        ("ss", &[r#"["z"]"#]),
        ("ns", &["[5,7]"]),
        ("bs", &[r#"["0x0a"]"#]),
        ("l", &[r#"[1,"a",{"b":1.50}]"#]),
        ("m", &[r#"{"a":1}"#, r#""{not a map}""#]),
    ];
    for (column, literals) in typed {
        for literal in literals {
            rig.new_row();
            let text = format!("{{\"pk\": \"new\", \"sk\": 9, \"{column}\": {literal}}}");
            let (shown, tab) = (rig.staged(), rig.tab);
            let columns = rig.app.read_with(rig.visual, |this, _| this.sql_insert_columns(tab));
            let empty = crate::staged_sql::InsertRowRequest { values: Vec::new(), types: Vec::new(), ..shown.clone() };
            match crate::app::results::mutations::insert_from_draft(&text, true, &columns, empty, Some(&shown), None) {
                Ok(request) => rig.round_trip(&format!("{column} {literal} typed in the JSON"), request, false),
                Err(error) => rig.failures.push(format!("{column} {literal} typed in the JSON: refused: {error}")),
            }
        }
    }
    assert!(rig.failures.is_empty(), "{} of {} rows differ:\n{}", rig.failures.len(), rig.checked, rig.failures.join("\n"));
}

/// The draft shows a number as JSON writes it, every digit kept, so that what is read is what is stored; and a string in quotes.
#[gpui::test]
fn the_draft_shows_numbers_as_json_numbers(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    draft_page(&app, visual);
    app.read_with(visual, |this, _| {
        let tab = this.active_id();
        let columns = this.sql_insert_columns(tab);
        let shown = |name: &str, value: MutationValue| {
            let request = crate::staged_sql::InsertRowRequest { database: "d".into(), schema: "d".into(), table: "t".into(), values: vec![(name.into(), value)], types: Vec::new() };
            this.insert_editor_json(tab, &request, &columns).expect("a draft")
        };
        for (spelled, written) in [(".5", "0.5"), ("+5", "5"), ("007", "7"), ("5.", "5"), ("-.50", "-0.50"), ("-007.0e+02", "-7.0e+02"), ("000", "0"), ("1E+100", "1E+100"), (DRAFT_DIGITS, DRAFT_DIGITS)] {
            assert_eq!(shown("n", MutationValue::Number(spelled.into())), format!("{{\n  \"n\": {written}\n}}"), "{spelled}");
        }
        assert_eq!(shown("s", MutationValue::Text("007".into())), "{\n  \"s\": \"007\"\n}");
    });
}

/// A column of binary values takes `0x` and lowercase hex only: anything else is refused, not stored as a string.
#[test]
fn a_binary_column_refuses_text_that_is_not_lowercase_hex() {
    let columns = vec![crate::catalog::CatalogColumn { name: "b".into(), data_type: "binary".into(), ..Default::default() }];
    let empty = || crate::staged_sql::InsertRowRequest { database: "d".into(), schema: "d".into(), table: "t".into(), values: Vec::new(), types: Vec::new() };
    let confirm = |literal: &str| crate::app::results::mutations::insert_from_draft(&format!("{{\"b\": {literal}}}"), true, &columns, empty(), None, None);
    for good in [r#""0x""#, r#""0x0aff""#] {
        assert_eq!(confirm(good).unwrap().types, [("b".to_owned(), "binary".to_owned())], "{good}");
    }
    for bad in [r#""0x0AFF""#, r#""0X0a""#, r#""0x0""#, r#""0xzz""#, r#""0aff""#, r#""hello""#, r#""""#, r#"" 0x0a""#] {
        let refused = confirm(bad).expect_err(bad);
        assert!(refused.contains('b') && refused.contains("0x"), "{bad}: {refused}");
    }
}

/// Only white space in an editor of a number or a boolean the item does not have adds nothing, as an empty one.
#[gpui::test]
fn white_space_in_a_missing_number_or_boolean_adds_no_attribute(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    visual.simulate_resize(gpui::size(gpui::px(2400.0), gpui::px(900.0)));
    let tab = app.read_with(visual, |this, _| this.active_id());
    let mut rig = DraftRig { app, visual, tab, failures: Vec::new(), checked: 0 };
    for (row, column) in [(0, "miss"), (1, "bool")] {
        for detail in [false, true] {
            rig.reset();
            rig.edit(row, column, " \t ", detail);
            let staged = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().pending_edits.len());
            assert_eq!(staged, 0, "{column} {detail}");
            // A value there is staged, so the editor did take the text.
            rig.edit(row, column, "1", detail);
            let staged = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().pending_edits.len());
            assert_eq!(staged, 1, "{column} {detail}");
        }
    }
}

/// An attribute given another name in the draft keeps its value and its type, which JSON cannot say for binary values and sets.
#[test]
fn a_renamed_attribute_keeps_its_type() {
    let columns = vec![crate::catalog::CatalogColumn { name: "set".into(), data_type: "set<decimal>".into(), ..Default::default() }];
    let empty = || crate::staged_sql::InsertRowRequest { database: "d".into(), schema: "d".into(), table: "t".into(), values: Vec::new(), types: Vec::new() };
    let row = |held: &[(&str, &str, &str)]| crate::staged_sql::InsertRowRequest {
        values: held.iter().map(|(name, text, _)| ((*name).into(), MutationValue::Text((*text).into()))).collect(),
        types: held.iter().filter(|(_, _, kind)| !kind.is_empty()).map(|(name, _, kind)| ((*name).into(), (*kind).into())).collect(),
        ..empty()
    };
    let confirm = |draft: &str, shown: &crate::staged_sql::InsertRowRequest| crate::app::results::mutations::insert_from_draft(draft, true, &columns, empty(), Some(shown), None).unwrap();
    let typed = |held: &[(&str, &str)]| held.iter().map(|(name, kind)| ((*name).to_owned(), (*kind).to_owned())).collect::<Vec<_>>();

    // The type of `set` is its column's: the row gave it none.
    let shown = row(&[("b", "0x01", "binary"), ("set", "[1,2]", ""), ("s", "0x02", "string")]);
    let sent = confirm(r#"{"b2": "0x01", "set2": [1, 2], "s2": "0x02"}"#, &shown);
    assert_eq!(sent.types, typed(&[("b2", "binary"), ("set2", "set<decimal>"), ("s2", "string")]));
    assert_eq!(sent.values[1], ("set2".into(), MutationValue::Text("[1,2]".into())));
    // Added beside the one it repeats, or renamed and changed: the JSON's own type.
    assert_eq!(confirm(r#"{"b": "0x01", "b2": "0x01"}"#, &shown).types, typed(&[("b", "binary"), ("b2", "string")]));
    assert_eq!(confirm(r#"{"set2": [1, 3]}"#, &shown).types, typed(&[("set2", "list")]));
    // Two of different types that were written alike: which one was renamed cannot be told.
    let alike = row(&[("b", "0x01", "binary"), ("s", "0x01", "string")]);
    assert_eq!(confirm(r#"{"x": "0x01"}"#, &alike).types, typed(&[("x", "string")]));
}
