//! Apply without reloading the page. After the changes of a table tab were stored, the page on screen is changed
//! to match instead of being read again: deleted rows leave it, edited cells show their stored values and a staged
//! row stays exactly where it was shown and becomes an ordinary row. The rows that were inserted or edited are read
//! back by their key (one `SELECT`, apart from the tab's own result) so what the server filled in (an id, a
//! default, a trigger's value, a generated column) shows. Scroll position and selection stay.
//!
//! A row that cannot be identified (no complete key, an auto-increment id the driver did not report, a locally
//! sorted page, a read-back that fails or finds another row) makes the whole Apply fall back to reloading the
//! page, keeping the view (`keep_grid_view_for_reload`).

use super::super::*;
use super::copy::{CopyCell, SqlTarget};
use super::editing::reconcile_submitted_sql_batch;
use crate::grid::GridSource;
use crate::grid_arrow::SpliceRow;
use serde_json::Value as Json;

/// The most rows one read-back asks for; an Apply of more reloads the page.
const MAX_READBACK_ROWS: usize = 500;
/// How long the read-back waits for a busy session (`READBACK_LOCK_ATTEMPTS` tries, `READBACK_LOCK_WAIT` apart).
const READBACK_LOCK_ATTEMPTS: u32 = 10;
const READBACK_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
/// How long the read-back may take before it is cancelled and the page is read again instead: the tab's Apply must
/// not wait on it for long.
const READBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A row of the page after the Apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum NextRow {
    /// A row of the page as it is: its row in the source.
    Keep(usize),
    /// A row read back: the number of its key in [`InPlacePlan::keys`].
    Fresh(usize),
}

/// How the page changes after an Apply that stored `edits` and `rows`.
#[derive(Debug)]
pub(in crate::app) struct InPlacePlan {
    /// The page the plan was made for.
    grid: GridState<GridContentSource>,
    /// The page after the Apply, in order.
    rows: Vec<NextRow>,
    /// The key of every row to read back (an inserted row, an edited one).
    keys: Vec<crate::workspace::RowKey>,
    /// The display rows (of the page the plan was made for) the Apply deletes, ascending.
    deleted: Vec<usize>,
    /// The page's columns, which the read-back selects.
    columns: Vec<String>,
    /// The table's key columns.
    key_columns: Vec<crate::catalog::CatalogColumn>,
}

fn json_of(value: &MutationValue) -> Json {
    match value {
        MutationValue::Null => Json::Null,
        MutationValue::Text(text) | MutationValue::Number(text) => Json::String(text.clone()),
        MutationValue::Boolean(value) => Json::Bool(*value),
    }
}

/// The text a key value is compared and written by.
fn key_text(value: &Json) -> Option<String> {
    match value {
        Json::String(text) => Some(text.clone()),
        Json::Number(number) => Some(number.to_string()),
        Json::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// A key's text with the spellings of one number made one (`007`, `+7` and `7`).
fn normalized(text: &str) -> String {
    let text = text.trim();
    text.parse::<i128>().map_or_else(|_| text.to_owned(), |number| number.to_string())
}

/// What an Apply of `edits` and `rows` does to `grid`, or `None` when some row cannot be told apart from the
/// others afterwards (the page is then reloaded). `inserted_keys` are the keys the driver says the server gave the
/// inserted rows, one per insert in staging order (empty: the driver does not say).
pub(in crate::app) fn plan_in_place(
    grid: &GridState<GridContentSource>,
    structure: &[crate::catalog::CatalogColumn],
    edits: &[crate::workspace::PendingCellEdit],
    rows: &[crate::workspace::PendingSqlRow],
    inserted_keys: &[serde_json::Map<String, Json>],
) -> Option<InPlacePlan> {
    use crate::workspace::PendingSqlRow;
    // A page of another source (a document store) or one sorted locally is not rebuilt.
    if !matches!(grid.source(), GridContentSource::Arrow(_)) || grid.is_page_sorted() {
        return None;
    }
    let key_columns: Vec<_> = structure.iter().filter(|column| column.primary_key).cloned().collect();
    let columns: Vec<String> = (0..grid.column_count()).filter_map(|column| grid.column_name(column).map(str::to_owned)).collect();
    if key_columns.is_empty()
        || columns.len() != grid.column_count()
        || !key_columns.iter().all(|key| columns.contains(&key.name))
    {
        return None;
    }
    let inserts = rows.iter().filter(|pending| matches!(pending, PendingSqlRow::Insert { .. })).count();
    if !inserted_keys.is_empty() && inserted_keys.len() != inserts {
        return None;
    }
    let mut keys = Vec::new();
    let mut fresh_of_row: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    let mut deleted = Vec::new();
    let mut next_insert = 0;
    for pending in rows {
        match pending {
            PendingSqlRow::Insert { request, row } => {
                let reported = inserted_keys.get(next_insert);
                next_insert += 1;
                // Each key column: what the server reported for the row, else what the insert gave.
                let mut key = crate::workspace::RowKey::new();
                for column in &key_columns {
                    let value = reported.and_then(|reported| reported.get(&column.name)).cloned().or_else(|| {
                        request
                            .values
                            .iter()
                            .find(|(name, value)| *name == column.name && !matches!(value, MutationValue::Null))
                            .map(|(_, value)| json_of(value))
                    })?;
                    key.insert(column.name.clone(), value);
                }
                fresh_of_row.insert(*row, keys.len());
                keys.push(key);
            }
            PendingSqlRow::Delete { row, .. } => deleted.push(*row),
        }
    }
    deleted.sort_unstable();
    deleted.dedup();
    for edit in edits {
        // The row is read back by the key it had: an edit that changes a key column moves it to another.
        if key_columns.iter().any(|key| key.name == edit.request.column) {
            return None;
        }
        if deleted.binary_search(&edit.row).is_err() && !fresh_of_row.contains_key(&edit.row) {
            fresh_of_row.insert(edit.row, keys.len());
            keys.push(edit.key.clone());
        }
    }
    if keys.len() > MAX_READBACK_ROWS {
        return None;
    }
    let mut next = Vec::with_capacity(grid.row_count());
    for row in 0..grid.row_count() {
        if deleted.binary_search(&row).is_ok() {
            continue;
        }
        match fresh_of_row.get(&row) {
            Some(fresh) => next.push(NextRow::Fresh(*fresh)),
            // A staged row the inserts above do not account for cannot be placed.
            None if grid.is_staged_row(row) => return None,
            None => next.push(NextRow::Keep(grid.source_row(row))),
        }
    }
    Some(InPlacePlan { grid: grid.clone(), rows: next, keys, deleted, columns, key_columns })
}

/// The `SELECT` that reads the plan's rows back by their key: `key IN (...)`, or an OR of the keys' conditions for a
/// composite key.
pub(in crate::app) fn readback_sql(
    target: SqlTarget,
    schema: Option<&str>,
    table: &str,
    plan: &InPlacePlan,
) -> Result<String, String> {
    let literal = |column: &crate::catalog::CatalogColumn, key: &crate::workspace::RowKey| -> Result<String, String> {
        let text = key.get(&column.name).and_then(key_text).ok_or("a key value cannot be written")?;
        CopyCell::new(&text, &column.data_type, false).sql(target)
    };
    let columns = plan.columns.iter().map(|name| target.quote(name)).collect::<Result<Vec<_>, _>>()?;
    let from = crate::sql_table::qualified_table(target.dialect, schema, table).map_err(|error| error.to_string())?;
    let condition = match plan.key_columns.as_slice() {
        [only] => {
            let literals = plan.keys.iter().map(|key| literal(only, key)).collect::<Result<Vec<_>, _>>()?;
            format!("{} IN ({})", target.quote(&only.name)?, literals.join(", "))
        }
        several => plan
            .keys
            .iter()
            .map(|key| {
                let parts = several
                    .iter()
                    .map(|column| Ok(format!("{} = {}", target.quote(&column.name)?, literal(column, key)?)))
                    .collect::<Result<Vec<_>, String>>()?;
                Ok(format!("({})", parts.join(" AND ")))
            })
            .collect::<Result<Vec<_>, String>>()?
            .join(" OR "),
    };
    Ok(format!("SELECT {} FROM {from} WHERE {condition}", columns.join(", ")))
}

/// The page after the Apply: the plan's rows, the read-back ones taken from `fresh`. `None` when a key was not
/// found in `fresh` (or two rows have it), or Arrow cannot build the page.
pub(in crate::app) fn splice_plan(
    plan: &InPlacePlan,
    source: &crate::grid_arrow::ArrowGridSource,
    fresh: &RecordBatch,
) -> Option<crate::grid_arrow::ArrowGridSource> {
    let reader = crate::grid_arrow::ArrowGridSource::new(vec![Arc::new(fresh.clone())]);
    let key_at: Vec<usize> = plan
        .key_columns
        .iter()
        .map(|key| (0..reader.column_count()).find(|column| reader.column_name(*column) == Some(key.name.as_str())))
        .collect::<Option<_>>()?;
    let mut rows_of_key: std::collections::HashMap<Vec<String>, usize> = std::collections::HashMap::new();
    for row in 0..fresh.num_rows() {
        let tuple: Vec<String> = key_at
            .iter()
            .map(|column| reader.full_cell_text(CellPosition { row, column: *column }).map(|text| normalized(&text)))
            .collect::<Option<_>>()?;
        if rows_of_key.insert(tuple, row).is_some() {
            return None;
        }
    }
    let fresh_rows: Vec<usize> = plan
        .keys
        .iter()
        .map(|key| {
            let tuple: Vec<String> = plan
                .key_columns
                .iter()
                .map(|column| key.get(&column.name).and_then(key_text).map(|text| normalized(&text)))
                .collect::<Option<_>>()?;
            rows_of_key.get(&tuple).copied()
        })
        .collect::<Option<_>>()?;
    // Two rows of the page cannot be one row read back.
    let mut seen = std::collections::HashSet::new();
    if !fresh_rows.iter().all(|row| seen.insert(*row)) {
        return None;
    }
    let rows: Vec<SpliceRow> = plan
        .rows
        .iter()
        .map(|row| match row {
            NextRow::Keep(source_row) => SpliceRow::Page(*source_row),
            NextRow::Fresh(key) => SpliceRow::Fresh(fresh_rows[*key]),
        })
        .collect();
    source.spliced(fresh, &rows)
}

use arrow_array::RecordBatch;

impl AppRoot {
    /// The plan for an Apply that just stored everything staged on `tab_id`, if the page can be changed in place.
    pub(in crate::app) fn plan_apply_in_place(
        &self,
        tab_id: u64,
        edits: &[crate::workspace::PendingCellEdit],
        rows: &[crate::workspace::PendingSqlRow],
        inserted_keys: &[serde_json::Map<String, Json>],
    ) -> Option<InPlacePlan> {
        let tab = self.workspace.tab(tab_id)?;
        if !tab.query_mode.is_table_data() || self.scenario_ui.service.is_some() {
            return None;
        }
        // The rows of an Elasticsearch or OpenSearch table are read by a search request, not by a SELECT on the key (SQL cannot select
        // `_id`): the page reloads instead.
        if self.sql_table_dialect(tab).search {
            return None;
        }
        // DynamoDB: a read of several keys is eventually consistent (it could show the values from before the Apply), and a
        // page's columns are what its items hold, so the page is read again.
        if self.sql_table_dialect(tab).partiql {
            return None;
        }
        let runtime = self.workspace.runtime(tab_id)?;
        // Only when nothing else is staged: the page is not changed under changes that stay.
        if runtime.pending_edits.len() != edits.len() || runtime.pending_sql_rows.len() != rows.len() {
            return None;
        }
        plan_in_place(&runtime.grid, &runtime.structure_columns, edits, rows, inserted_keys)
    }

    /// Reads back the rows of `plan` and changes the page on screen, or reloads it when that is not possible.
    /// The tab stays in "applying" until then.
    pub(in crate::app) fn apply_in_place(
        &mut self,
        tab_id: u64,
        plan: InPlacePlan,
        edits: Vec<crate::workspace::PendingCellEdit>,
        rows: Vec<crate::workspace::PendingSqlRow>,
        cx: &mut Context<Self>,
    ) {
        if plan.keys.is_empty() {
            // Deletions only: nothing to read.
            self.finish_in_place(tab_id, plan, None, edits, rows, cx);
            return;
        }
        let Some(tab) = self.workspace.tab(tab_id).cloned() else {
            return;
        };
        let target = SqlTarget {
            dialect: self.sql_table_dialect(&tab),
            binary: self.binary_literal_for_connection(&tab.connection_id),
        };
        let sql = match readback_sql(target, tab.schema.as_deref(), &tab.collection, &plan) {
            Ok(sql) => sql,
            Err(_) => return self.finish_in_place(tab_id, plan, None, edits, rows, cx),
        };
        let prepared = match self.begin_driver_query(&tab.connection_id) {
            Ok(prepared) => prepared,
            Err(_) => return self.finish_in_place(tab_id, plan, None, edits, rows, cx),
        };
        let PreparedDriverQuery { session, runner, operation } = prepared;
        let operation_id = operation.operation_id;
        // Registered like the Apply's own: the tab's Cancel reaches it (the page is then read again), and so does the
        // time limit below.
        self.driver_runtime.query_operations.insert(tab_id, operation);
        let request = serde_json::to_string(&engine_driver_api::QueryRequest {
            kind: "sql".into(),
            operation_id,
            database: Some(tab.database.clone()).filter(|database| !database.is_empty()),
            object: None,
            offset: 0,
            limit: plan.keys.len() as u64 + 1,
            payload: serde_json::json!({ "sql": sql }),
        })
        .expect("a read-back request serializes");
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let page = runner.open_query(&request)?;
                let session_for_guard = Arc::clone(&session);
                // The Apply has landed and waits for this only a moment: a session that stays busy (a long navigator
                // call holds its lock) makes the page be read again instead, which does not hold the Apply back.
                let mut attempts = 0;
                let mut session = loop {
                    match session.try_lock() {
                        Ok(session) => break session,
                        Err(_) if attempts < READBACK_LOCK_ATTEMPTS => {
                            attempts += 1;
                            std::thread::sleep(READBACK_LOCK_WAIT);
                        }
                        Err(_) => {
                            runner.release_page(page.page_id);
                            return Err(DriverQueryError::Session("the session is busy".into()));
                        }
                    }
                };
                session.adopt_page(&runner, page.page_id)?;
                let guard = DriverPageGuard::new(session_for_guard, page.page_id);
                let lease = session.acquire_arrow_page(page.page_id, 0, page.row_count)?;
                // SAFETY: the lease holds the Arrow C Data pair the driver exported for this page; import consumes it once.
                let imported = unsafe { lease.into_record_batch() }?;
                // The rows are copied into the page on screen before the page goes back to the driver.
                let batch = imported.batch.clone();
                drop(imported);
                drop(guard);
                Ok::<_, DriverQueryError>(batch)
            })
            .await
        });
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                // Only this read-back's own operation: a Cancel already took it.
                if this.driver_runtime.query_operations.get(&tab_id).is_some_and(|operation| operation.operation_id == operation_id) {
                    this.driver_runtime.query_operations.remove(&tab_id);
                }
                this.finish_in_place(tab_id, plan, result.ok(), edits, rows, cx);
            });
        });
        task.detach();
        // The time limit: a read-back still going after it is cancelled, which ends it as a failure and the page is
        // read again.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(READBACK_TIMEOUT).await;
            let _ = this.update(cx, |this, cx| {
                if this.driver_runtime.query_operations.get(&tab_id).is_some_and(|operation| operation.operation_id == operation_id) {
                    if let Some(operation) = this.driver_runtime.query_operations.remove(&tab_id) {
                        cancel_driver_operation(operation, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Puts the Apply's result on the page on screen. Without `fresh` rows when nothing was to be read; a failed
    /// read-back (`None` with rows to read) or one that does not fit the page reloads the page instead.
    pub(in crate::app) fn finish_in_place(
        &mut self,
        tab_id: u64,
        plan: InPlacePlan,
        fresh: Option<RecordBatch>,
        edits: Vec<crate::workspace::PendingCellEdit>,
        rows: Vec<crate::workspace::PendingSqlRow>,
        cx: &mut Context<Self>,
    ) {
        let rebuilt = self.workspace.runtime(tab_id).and_then(|runtime| {
            // The page must still be the one the plan was made for.
            if !runtime.grid.same_source(&plan.grid) {
                return None;
            }
            let GridContentSource::Arrow(source) = runtime.grid.source() else {
                return None;
            };
            let fresh = match fresh {
                Some(fresh) => fresh,
                None if plan.keys.is_empty() => RecordBatch::new_empty(source.batches().first()?.schema()),
                None => return None,
            };
            splice_plan(&plan, source, &fresh)
        });
        let Some(source) = rebuilt else {
            // Back to the plain path: the page is read again where it was.
            self.finish_sql_apply_with(tab_id, &edits, &rows, Ok(()), Vec::new(), false, cx);
            return;
        };
        // The row at the top of the view, to keep it there: the pixel offset would move the view by the rows deleted
        // above it.
        let scroll = self.view(tab_id).grid_scroll.clone();
        let offset = scroll.0.borrow().base_handle.offset();
        let top = (-f32::from(offset.y)).max(0.0);
        let first = (top / theme::ROW_HEIGHT) as usize;
        let into_row = top - first as f32 * theme::ROW_HEIGHT;
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.sql_apply_running = false;
            reconcile_submitted_sql_batch(runtime, &edits, &rows);
            runtime.applied_rows = None;
            runtime.grid = GridState::new(GridContentSource::Arrow(source));
            // The pages after this one start where the rows left by the deletions now are; a known total and the
            // next page follow the rows removed and inserted.
            let inserted = rows.iter().filter(|pending| matches!(pending, crate::workspace::PendingSqlRow::Insert { .. })).count();
            let page_rows = runtime.grid.row_count();
            runtime.pagination.note_rows_changed_in_place(plan.deleted.len(), inserted, page_rows);
        }
        let first = first - plan.deleted.partition_point(|row| *row < first);
        scroll.0.borrow().base_handle.set_offset(gpui::point(offset.x, gpui::px(-(first as f32 * theme::ROW_HEIGHT + into_row))));
        // The selection keeps its place among the rows that are left.
        let count = self.grid(tab_id).row_count();
        let remap = |position: CellPosition| CellPosition {
            row: (position.row - plan.deleted.partition_point(|row| *row < position.row)).min(count.saturating_sub(1)),
            ..position
        };
        {
            let mut selection = self.view(tab_id).grid_ui.selection.borrow_mut();
            selection.anchor = selection.anchor.map(remap);
            selection.range = selection.range.map(|range| crate::grid::CellRange { start: remap(range.start), end: remap(range.end) });
            if count == 0 {
                selection.clear();
            }
        }
        self.view_mut(tab_id).detail_ui.error = None;
        self.refresh_cell_detail(tab_id);
        self.notify_tab(tab_id, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid_arrow::ArrowGridSource;
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use crate::catalog::CatalogColumn;

    fn column(name: &str, data_type: &str, primary_key: bool) -> CatalogColumn {
        CatalogColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..Default::default() }
    }

    fn batch(rows: &[(i64, &str)]) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false), Field::new("name", DataType::Utf8, true)]));
        let ids: ArrayRef = Arc::new(Int64Array::from(rows.iter().map(|row| row.0).collect::<Vec<_>>()));
        let names: ArrayRef = Arc::new(StringArray::from(rows.iter().map(|row| row.1).collect::<Vec<_>>()));
        RecordBatch::try_new(schema, vec![ids, names]).unwrap()
    }

    fn grid(rows: &[(i64, &str)]) -> GridState<GridContentSource> {
        GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(batch(rows))])))
    }

    fn text(source: &ArrowGridSource, row: usize, column: usize) -> String {
        source.full_cell_text(CellPosition { row, column }).unwrap()
    }

    fn structure() -> Vec<CatalogColumn> {
        vec![column("id", "bigint", true), column("name", "text", false)]
    }

    fn insert(values: &[(&str, MutationValue)], row: usize) -> crate::workspace::PendingSqlRow {
        crate::workspace::PendingSqlRow::Insert {
            request: InsertRowRequest {
                database: String::new(),
                schema: "public".into(),
                table: "t".into(),
                values: values.iter().map(|(name, value)| ((*name).to_owned(), value.clone())).collect(),
                types: Vec::new(),
            },
            row,
        }
    }

    fn delete(row: usize, id: i64) -> crate::workspace::PendingSqlRow {
        crate::workspace::PendingSqlRow::Delete {
            row,
            request: crate::staged_sql::DeleteRowRequest {
                database: String::new(),
                schema: "public".into(),
                table: "t".into(),
                key_column: "id".into(),
                key_value: MutationValue::Number(id.to_string()),
            },
            key: serde_json::json!({"id": id}).as_object().cloned().unwrap(),
        }
    }

    fn reported(id: i64) -> serde_json::Map<String, Json> {
        serde_json::json!({"id": id.to_string()}).as_object().cloned().unwrap()
    }

    #[test]
    fn an_inserted_row_stays_where_it_was_and_is_read_back_by_the_key_the_server_gave_it() {
        // Rows 1..=4; a staged row under row 2 (display row 2); the page after: 1, 2, new, 3, 4.
        let page = grid(&[(1, "a"), (2, "b"), (3, "c"), (4, "d")]).with_staged_rows(vec![2]);
        let pending = [insert(&[("name", MutationValue::Text("copy".into()))], 2)];
        let plan = plan_in_place(&page, &structure(), &[], &pending, &[reported(201)]).expect("a plan");
        assert_eq!(
            plan.rows,
            [NextRow::Keep(0), NextRow::Keep(1), NextRow::Fresh(0), NextRow::Keep(2), NextRow::Keep(3)]
        );
        let target = SqlTarget::POSTGRES;
        assert_eq!(
            readback_sql(target, Some("public"), "t", &plan).unwrap(),
            r#"SELECT "id", "name" FROM "public"."t" WHERE "id" IN (201)"#
        );
        // The read-back has the id the server gave and the value a trigger changed.
        let GridContentSource::Arrow(source) = page.source() else { panic!() };
        let spliced = splice_plan(&plan, source, &batch(&[(201, "COPY")])).expect("spliced");
        let rows: Vec<(String, String)> = (0..spliced.row_count()).map(|row| (text(&spliced, row, 0), text(&spliced, row, 1))).collect();
        assert_eq!(
            rows,
            [("1", "a"), ("2", "b"), ("201", "COPY"), ("3", "c"), ("4", "d")].map(|(id, name)| (id.to_owned(), name.to_owned()))
        );
    }

    #[test]
    fn an_edited_row_is_read_back_and_a_deleted_row_leaves_the_others_in_place() {
        let page = grid(&[(1, "a"), (2, "b"), (3, "c")]);
        let edit = crate::workspace::PendingCellEdit {
            row: 0,
            column: 1,
            original_text: "a".into(),
            original_is_null: false,
            display_text: "A".into(),
            request: crate::staged_sql::UpdateCellRequest {
                database: String::new(),
                schema: String::new(),
                table: String::new(),
                key_column: "id".into(),
                key_value: MutationValue::Number("1".into()),
                column: "name".into(),
                value: MutationValue::Text("A".into()),
            },
            key: serde_json::json!({"id": 1}).as_object().cloned().unwrap(),
        };
        let plan = plan_in_place(&page, &structure(), &[edit], &[delete(1, 2)], &[]).expect("a plan");
        assert_eq!(plan.rows, [NextRow::Fresh(0), NextRow::Keep(2)]);
        assert_eq!(plan.deleted, [1]);
        let GridContentSource::Arrow(source) = page.source() else { panic!() };
        let spliced = splice_plan(&plan, source, &batch(&[(1, "A!")])).expect("spliced");
        assert_eq!((text(&spliced, 0, 1), text(&spliced, 1, 1), spliced.row_count()), ("A!".to_owned(), "c".to_owned(), 2));
        // A read-back that lacks a requested row, or one with other columns, is not used.
        assert!(splice_plan(&plan, source, &batch(&[(9, "x")])).is_none());
        assert!(splice_plan(&plan, source, &batch(&[])).is_none());
    }

    #[test]
    fn a_column_the_read_back_rows_leave_null_may_come_back_typed_as_text() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("n", DataType::Int64, true),
        ]));
        let page = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![1])) as ArrayRef,
                Arc::new(StringArray::from(vec!["a"])),
                Arc::new(Int64Array::from(vec![Some(5)])),
            ],
        )
        .unwrap();
        // A driver typed `n` as text for the one row it read, because the row has no value for it.
        let read_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("n", DataType::Utf8, true),
        ]));
        let read = RecordBatch::try_new(
            read_schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![7])) as ArrayRef,
                Arc::new(StringArray::from(vec!["new"])),
                Arc::new(StringArray::from(vec![None::<&str>])),
            ],
        )
        .unwrap();
        let source = ArrowGridSource::new(vec![Arc::new(page)]);
        let rows = [SpliceRow::Page(0), SpliceRow::Fresh(0)];
        let spliced = source.spliced(&read, &rows).expect("the NULLs take the page's type");
        assert_eq!(spliced.row_count(), 2);
        assert!(spliced.cell_is_null(CellPosition { row: 1, column: 2 }));
        assert_eq!(text(&spliced, 1, 1), "new");
        assert_eq!(text(&spliced, 0, 2), "5");
        // A column of another type that holds a value is not the page's column.
        let other = RecordBatch::try_new(
            read_schema,
            vec![
                Arc::new(Int64Array::from(vec![7])) as ArrayRef,
                Arc::new(StringArray::from(vec!["new"])),
                Arc::new(StringArray::from(vec!["x"])),
            ],
        )
        .unwrap();
        assert!(source.spliced(&other, &rows).is_none());
    }

    #[test]
    fn an_edit_of_a_key_column_or_two_rows_read_back_as_one_make_the_page_reload() {
        let page = grid(&[(1, "a"), (2, "b")]);
        let edit = |column: &str, key: i64| crate::workspace::PendingCellEdit {
            row: 0,
            column: 0,
            original_text: "1".into(),
            original_is_null: false,
            display_text: "9".into(),
            request: crate::staged_sql::UpdateCellRequest {
                database: String::new(),
                schema: String::new(),
                table: String::new(),
                key_column: "id".into(),
                key_value: MutationValue::Number(key.to_string()),
                column: column.into(),
                value: MutationValue::Text("9".into()),
            },
            key: serde_json::json!({"id": key}).as_object().cloned().unwrap(),
        };
        // The row is read back by the key it had: an edit of the key moves it elsewhere.
        assert!(plan_in_place(&page, &structure(), &[edit("id", 1)], &[], &[]).is_none());
        assert!(plan_in_place(&page, &structure(), &[edit("name", 1)], &[], &[]).is_some());
        // Two entries that find the same row read back (two edits of rows with one key).
        let mut second = edit("name", 1);
        second.row = 1;
        let plan = plan_in_place(&page, &structure(), &[edit("name", 1), second], &[], &[]).expect("a plan");
        let GridContentSource::Arrow(source) = page.source() else { panic!() };
        assert!(splice_plan(&plan, source, &batch(&[(1, "x")])).is_none());
    }

    #[test]
    fn a_key_a_trigger_rewrote_is_not_found_by_the_read_back_and_the_page_reloads() {
        let page = grid(&[(1, "a")]).with_staged_rows(vec![1]);
        let pending = [insert(&[("id", MutationValue::Number("7".into())), ("name", MutationValue::Text("x".into()))], 1)];
        let plan = plan_in_place(&page, &structure(), &[], &pending, &[reported(7)]).expect("a plan");
        let GridContentSource::Arrow(source) = page.source() else { panic!() };
        // The stored row has the id the trigger made, not the one reported.
        assert!(splice_plan(&plan, source, &batch(&[])).is_none());
        assert!(splice_plan(&plan, source, &batch(&[(1007, "x")])).is_none());
        assert!(splice_plan(&plan, source, &batch(&[(7, "x")])).is_some());
    }

    #[test]
    fn a_row_that_cannot_be_identified_makes_the_page_reload() {
        let page = grid(&[(1, "a")]).with_staged_rows(vec![1]);
        let pending = [insert(&[("name", MutationValue::Text("x".into()))], 1)];
        // The driver reports no key and the insert gives none.
        assert!(plan_in_place(&page, &structure(), &[], &pending, &[]).is_none());
        // It reports fewer keys than there are inserts.
        assert!(plan_in_place(&page, &structure(), &[], &pending, &[reported(5), reported(6)]).is_none());
        // The key was given by the insert itself: no report needed.
        let given = [insert(&[("id", MutationValue::Number("77".into()))], 1)];
        assert!(plan_in_place(&page, &structure(), &[], &given, &[]).is_some());
        // A table without a key.
        let keyless = [column("id", "bigint", false), column("name", "text", false)];
        assert!(plan_in_place(&page, &keyless, &[], &given, &[]).is_none());
    }

    #[test]
    fn a_composite_key_reads_back_with_an_or_of_conditions_and_a_text_key_is_quoted() {
        let page = grid(&[(1, "a")]).with_staged_rows(vec![1]);
        let structure = vec![column("id", "bigint", true), column("name", "text", true)];
        let pending = [insert(&[("name", MutationValue::Text("it's".into()))], 1)];
        let plan = plan_in_place(&page, &structure, &[], &pending, &[reported(5)]).expect("a plan");
        assert_eq!(
            readback_sql(SqlTarget::POSTGRES, None, "t", &plan).unwrap(),
            r#"SELECT "id", "name" FROM "t" WHERE ("id" = 5 AND "name" = 'it''s')"#
        );
    }
}
