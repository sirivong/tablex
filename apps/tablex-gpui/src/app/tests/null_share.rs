// The share of NULLs beside each column's type in the grid header.

use super::results::null_share::{apply_staged_edits, null_percent_text, NULL_SHARE_COUNTS, NULL_SHARE_PAGE_WALKS};

/// The page's counts with the staged edits applied, as the header makes them.
fn loaded_null_counts(runtime: &crate::workspace::TabRuntime) -> Vec<usize> {
    let mut counts = runtime.grid.source().null_counts();
    apply_staged_edits(runtime, &mut counts);
    counts
}

#[test]
fn the_null_share_text_never_rounds_to_none_or_to_all() {
    for (nulls, rows, want) in [
        (0, 0, None),
        (0, 100, None),
        (1, 1000, Some("<1%")),
        (9, 1000, Some("<1%")),
        (10, 1000, Some("1%")),
        (12, 100, Some("12%")),
        (1, 3, Some("33%")),
        (2, 3, Some("67%")),
        (995, 1000, Some("99%")),
        (999, 1000, Some("99%")),
        (1000, 1000, Some("100%")),
        (1, 1, Some("100%")),
    ] {
        assert_eq!(null_percent_text(nulls, rows).as_deref(), want, "{nulls} of {rows}");
    }
}

/// `id` (never NULL) and `note`.
fn note_batch(notes: &[Option<&str>]) -> std::sync::Arc<arrow_array::RecordBatch> {
    use arrow_array::{Int64Array, StringArray};
    let ids = Int64Array::from((0..notes.len() as i64).collect::<Vec<_>>());
    std::sync::Arc::new(
        arrow_array::RecordBatch::try_from_iter_with_nullable([
            ("id", std::sync::Arc::new(ids) as arrow_array::ArrayRef, true),
            ("note", std::sync::Arc::new(StringArray::from(notes.to_vec())) as arrow_array::ArrayRef, true),
        ])
        .expect("batch"),
    )
}

fn runtime_of(source: GridContentSource) -> crate::workspace::TabRuntime {
    let mut runtime = crate::workspace::TabRuntime::default();
    runtime.grid = GridState::new(source);
    runtime
}

/// Stages `value` on the `note` cell of `row`, as the editors do.
fn stage_note(runtime: &mut crate::workspace::TabRuntime, row: usize, original_is_null: bool, value: crate::staged_sql::MutationValue) {
    use crate::staged_sql::MutationValue;
    runtime.pending_edits.retain(|edit| edit.row != row);
    runtime.pending_edits.push(crate::workspace::PendingCellEdit {
        row,
        column: 1,
        original_text: "".into(),
        original_is_null,
        display_text: "x".into(),
        request: crate::staged_sql::UpdateCellRequest {
            database: String::new(),
            schema: String::new(),
            table: String::new(),
            key_column: "id".into(),
            key_value: MutationValue::Number(row.to_string()),
            column: "note".into(),
            value,
        },
        key: Default::default(),
    });
    runtime.set_pending_cell_text(CellPosition { row, column: 1 }, "x".into());
}

#[test]
fn null_counts_cover_batches_pages_sorting_and_staged_rows() {
    let page = |batches| runtime_of(GridContentSource::Arrow(ArrowGridSource::new(batches)));
    let first = note_batch(&[Some("a"), None, Some("b")]);
    let second = note_batch(&[None, None]);
    let mut runtime = page(vec![first.clone(), second.clone()]);
    assert_eq!(loaded_null_counts(&runtime), [0, 3]);

    // A page with more rows appended.
    let appended = page(vec![first.clone(), second, note_batch(&[Some("c"), None])]);
    assert_eq!(loaded_null_counts(&appended), [0, 4]);
    assert_eq!(appended.grid.loaded_row_count(), 7);

    // A local sort and rows staged for insert do not change what was loaded.
    runtime.grid.sort_page(1, crate::grid::SortKind::Text, true).expect("sorted");
    runtime.grid = runtime.grid.with_staged_rows(vec![1, 4]);
    assert_eq!(loaded_null_counts(&runtime), [0, 3]);
    assert_eq!(runtime.grid.loaded_row_count(), 5);

    // No rows at all.
    assert_eq!(loaded_null_counts(&page(Vec::new())), Vec::<usize>::new());
    assert_eq!(loaded_null_counts(&page(vec![note_batch(&[])])), [0, 0]);
}

#[test]
fn null_counts_follow_staged_edits_to_and_from_null() {
    use crate::staged_sql::MutationValue;
    let mut runtime = runtime_of(GridContentSource::Arrow(ArrowGridSource::new(vec![note_batch(&[Some("a"), None, Some("b")])])));
    let before = runtime.staged_revision();
    stage_note(&mut runtime, 0, false, MutationValue::Null);
    assert!(runtime.staged_revision() > before);
    assert_eq!(loaded_null_counts(&runtime), [0, 2], "a value set to NULL");
    stage_note(&mut runtime, 1, true, MutationValue::Text("new".into()));
    assert_eq!(loaded_null_counts(&runtime), [0, 1], "a NULL given a value");
    stage_note(&mut runtime, 1, true, MutationValue::Null);
    assert_eq!(loaded_null_counts(&runtime), [0, 2], "a NULL left NULL");
    stage_note(&mut runtime, 2, false, MutationValue::Text("other".into()));
    assert_eq!(loaded_null_counts(&runtime), [0, 2], "a value changed to another value");
}

#[test]
fn null_and_dictionary_columns_count_what_the_grid_draws_as_null() {
    use arrow_array::{ArrayRef, DictionaryArray, Int8Array, NullArray, StringArray};
    let dictionary = DictionaryArray::try_new(
        Int8Array::from(vec![Some(0), None, Some(1)]),
        std::sync::Arc::new(StringArray::from(vec![Some("a"), None])),
    )
    .expect("dictionary");
    let batch = arrow_array::RecordBatch::try_from_iter_with_nullable([
        ("nothing", std::sync::Arc::new(NullArray::new(3)) as ArrayRef, true),
        ("coded", std::sync::Arc::new(dictionary) as ArrayRef, true),
    ])
    .expect("batch");
    let runtime = runtime_of(GridContentSource::Arrow(ArrowGridSource::new(vec![std::sync::Arc::new(batch)])));
    assert_eq!(loaded_null_counts(&runtime), [3, 2]);
}

#[test]
fn a_missing_document_field_is_not_counted_as_null() {
    use crate::mongo_result::PendingMongoMutation;
    use engine_driver_api::MutationRequest;
    let mut runtime = runtime_of(GridContentSource::Bson(crate::grid_bson::test_source(
        vec![
            bson::doc! { "_id": 1, "note": bson::Bson::Null },
            bson::doc! { "_id": 2 },
            bson::doc! { "_id": 3, "note": "x" },
            bson::doc! { "_id": 4, "note": "null" },
        ],
        &[("_id", "int32"), ("note", "mixed")],
    )));
    assert_eq!(loaded_null_counts(&runtime), [0, 1]);

    let request = MutationRequest {
        operation_id: engine_driver_api::OperationId(1),
        kind: "update".into(),
        database: None,
        object: None,
        identity: serde_json::json!({ "_id": 3 }),
        payload: serde_json::json!({}),
    };
    let set = |row, value| PendingMongoMutation::Update { request: request.clone(), row, field: "note".into(), value, display_text: String::new() };
    runtime.mongo.mutations.stage(set(2, serde_json::Value::Null));
    assert_eq!(loaded_null_counts(&runtime), [0, 2], "a value set to NULL");
    runtime.mongo.mutations.stage(set(1, serde_json::Value::Null));
    assert_eq!(loaded_null_counts(&runtime), [0, 3], "a missing field set to NULL");
    runtime.mongo.mutations.stage(set(0, serde_json::json!("y")));
    assert_eq!(loaded_null_counts(&runtime), [0, 2], "a NULL given a value");
    runtime.mongo.mutations.stage(PendingMongoMutation::Unset { request: request.clone(), row: 2, field: "note".into() });
    assert_eq!(loaded_null_counts(&runtime), [0, 1], "the last change of a field wins: it is removed");
}

fn header_part(visual: &mut gpui::VisualTestContext, name: &str, column: usize) -> Option<gpui::Bounds<gpui::Pixels>> {
    let selector: &'static str = Box::leak(format!("grid-header-{name}-{column}").into_boxed_str());
    visual.debug_bounds(selector)
}

/// Three columns of 8 rows: `filled` without a NULL, `sparse` with one, and a long type name with two.
fn null_share_grid() -> GridState<GridContentSource> {
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    let long = arrow_schema::Field::new("at", arrow_schema::DataType::Utf8, true).with_metadata(std::collections::HashMap::from([(
        crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_string(),
        "timestamp(3) with time zone".to_string(),
    )]));
    let schema = arrow_schema::Schema::new(vec![
        arrow_schema::Field::new("filled", arrow_schema::DataType::Int64, true),
        arrow_schema::Field::new("sparse", arrow_schema::DataType::Utf8, true),
        long,
    ]);
    let batch = arrow_array::RecordBatch::try_new(
        std::sync::Arc::new(schema),
        vec![
            std::sync::Arc::new(Int64Array::from((0..8).collect::<Vec<i64>>())) as ArrayRef,
            std::sync::Arc::new(StringArray::from((0..8).map(|row| (row != 0).then_some("x")).collect::<Vec<_>>())) as ArrayRef,
            std::sync::Arc::new(StringArray::from((0..8).map(|row| (row > 1).then_some("x")).collect::<Vec<_>>())) as ArrayRef,
        ],
    )
    .expect("batch");
    GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![std::sync::Arc::new(batch)])))
}

fn set_null_share(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, on: bool) {
    app.update(visual, |this, cx| {
        let mut settings = (**this.settings).clone();
        settings.results.show_null_share = on;
        this.apply_settings(settings, None, cx);
        this.notify_tab(this.active_id(), cx);
    });
    settle(visual);
}

#[gpui::test]
fn the_null_share_leaves_the_header_height_and_the_type_label_alone(cx: &mut TestAppContext) {
    let (app, visual) = grid_scenario_app(cx, "result-grid");
    visual.simulate_resize(gpui::size(gpui::px(1300.0), gpui::px(800.0)));
    app.update(visual, |this, cx| {
        this.set_active_grid(null_share_grid());
        let layout = &mut this.av_mut().grid_ui.layout;
        layout.set_width(0, 200.0);
        layout.set_width(1, 200.0);
        layout.set_width(2, 90.0);
        cx.notify();
    });
    settle(visual);
    set_null_share(&app, visual, false);
    let plain: Vec<_> = (0..3)
        .map(|column| (header_part(visual, "cell", column).expect("cell"), header_part(visual, "type", column).expect("type")))
        .collect();
    assert!((0..3).all(|column| header_part(visual, "null", column).is_none()), "off: nothing is shown");

    set_null_share(&app, visual, true);
    for (column, (cell, label)) in plain.iter().enumerate() {
        assert_eq!(header_part(visual, "cell", column), Some(*cell), "column {column}: the header cell");
        let shown = header_part(visual, "type", column).expect("type");
        assert_eq!((shown.origin, shown.size.height), (label.origin, label.size.height), "column {column}: the type keeps its place");
    }
    // No NULL: the header is what it was.
    assert_eq!(header_part(visual, "type", 0), Some(plain[0].1));
    assert!(header_part(visual, "null", 0).is_none());
    // Room for both: the share follows the type on the same line.
    let (label, null) = (header_part(visual, "type", 1).unwrap(), header_part(visual, "null", 1).expect("the share"));
    assert!(label.size.width < plain[1].1.size.width && null.size.width > gpui::px(40.0), "{label:?} {null:?}");
    assert_eq!((null.left(), null.top()), (label.right(), label.top()));
    // A type wider than its column: the type is laid out as without the share, which is below the drawn line.
    assert_eq!(header_part(visual, "type", 2), Some(plain[2].1));
    assert!(header_part(visual, "null", 2).is_none_or(|null| null.top() >= plain[2].1.bottom()));
    // Room for a part of the share only: it is not drawn cut (a clipped "13%" reads as 1%).
    app.update(visual, |this, cx| {
        this.av_mut().grid_ui.layout.set_width(1, 80.0);
        this.notify_tab(this.active_id(), cx);
    });
    settle(visual);
    let label = header_part(visual, "type", 1).expect("type");
    assert_eq!((label.top(), label.size.height), (plain[1].1.top(), plain[1].1.size.height));
    assert!(header_part(visual, "null", 1).is_none_or(|null| null.top() >= label.bottom()), "{label:?}");

    app.read_with(visual, |this, _| {
        let shares = this.av().grid_ui.null_shares.as_ref().expect("counted");
        assert!(shares.get(0).is_none());
        let share = shares.get(1).expect("sparse");
        assert_eq!(share.label.as_ref(), " · 13% null");
        assert_eq!(share.tooltip.lines().next(), Some("13% of the 8 loaded rows are NULL"));
        assert_eq!(shares.get(2).expect("at").label.as_ref(), " · 25% null");
    });
}

#[gpui::test]
fn the_null_share_is_counted_again_only_when_rows_or_staged_edits_change(cx: &mut TestAppContext) {
    use crate::staged_sql::MutationValue;
    let (app, visual) = grid_scenario_app(cx, "result-grid");
    app.update(visual, |this, cx| {
        this.set_active_grid(null_share_grid());
        cx.notify();
    });
    settle(visual);
    let counts = || NULL_SHARE_COUNTS.with(std::cell::Cell::get);
    let walks = || NULL_SHARE_PAGE_WALKS.with(std::cell::Cell::get);
    let label = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, column: usize| {
        app.read_with(visual, |this, _| {
            this.av().grid_ui.null_shares.as_ref().and_then(|shares| shares.get(column)).map(|share| share.label.to_string())
        })
    };
    let (first, walked) = (counts(), walks());
    for _ in 0..3 {
        app.update(visual, |this, cx| this.notify_tab(this.active_id(), cx));
        settle(visual);
    }
    assert_eq!(counts(), first, "drawing again counts nothing");

    app.update(visual, |this, cx| {
        let tab = this.active_id();
        let runtime = this.workspace.runtime_mut(tab).unwrap();
        stage_note(runtime, 1, false, MutationValue::Null);
        runtime.pending_edits[0].request.column = "sparse".into();
        this.notify_tab(tab, cx);
    });
    settle(visual);
    assert_eq!(counts(), first + 1);
    assert_eq!(walks(), walked, "a staged edit does not count the page's cells again");
    assert_eq!(label(&app, visual, 1).as_deref(), Some(" · 25% null"));

    // Pinned: the same header cell in the sticky block.
    app.update(visual, |this, cx| {
        let tab = this.active_id();
        this.workspace.runtime_mut(tab).unwrap().pending_edits.clear();
        this.workspace.runtime_mut(tab).unwrap().clear_pending_cell_texts();
        this.pin_column(tab, 1, cx);
    });
    settle(visual);
    assert_eq!(label(&app, visual, 1).as_deref(), Some(" · 13% null"));
    assert_eq!(walks(), walked, "nor does taking it back");
    assert!(header_part(visual, "null", 0).is_some(), "the pinned column is first and shows its share");
    assert!(header_part(visual, "null", 1).is_none());

    // Other rows are counted.
    app.update(visual, |this, cx| {
        this.set_active_grid(null_share_grid());
        cx.notify();
    });
    settle(visual);
    assert_eq!(walks(), walked + 1);
}

#[gpui::test]
fn the_null_share_tooltip_of_a_tab_without_profile_column_does_not_name_it(cx: &mut TestAppContext) {
    let (app, visual) = grid_scenario_app(cx, "result-grid");
    app.update(visual, |this, cx| {
        this.workspace.open_query_tab("Query");
        this.set_active_grid(null_share_grid());
        // A tab of no connection draws no grid; the count is asked for directly.
        this.sync_null_shares(this.active_id());
        cx.notify();
    });
    settle(visual);
    let tooltip = app.read_with(visual, |this, _| {
        this.av().grid_ui.null_shares.as_ref().and_then(|shares| shares.get(1)).expect("sparse").tooltip.to_string()
    });
    assert_eq!(tooltip, "13% of the 8 loaded rows are NULL");
}
