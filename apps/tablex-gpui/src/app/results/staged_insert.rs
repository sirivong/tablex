//! Rows staged for insert, shown among the loaded rows of a table grid: what their cells hold, and editing them
//! cell by cell with the grid's inline editor. A cell the user leaves unset is not sent: the server fills it in
//! (an id, a default, a generated value); NULL is sent only when the user sets it.

use super::super::*;
use super::editing::cell_editor_should_float;

/// The text a staged insert's value shows as in a cell.
fn value_text(value: &MutationValue) -> String {
    match value {
        MutationValue::Null => "NULL".into(),
        MutationValue::Text(text) | MutationValue::Number(text) => text.clone(),
        MutationValue::Boolean(value) => value.to_string(),
    }
}

impl AppRoot {
    /// What the staged insert shown at display `position.row` sends for the cell's column: `None` when the row is
    /// no staged insert, or the insert leaves the column to the server.
    fn staged_insert_value(&self, tab_id: u64, position: CellPosition) -> Option<&MutationValue> {
        let runtime = self.workspace.runtime(tab_id)?;
        let (_, request) = runtime.staged_insert_at(position.row)?;
        let source_column = self.source_column_for_display(tab_id, position.column)?;
        let name = runtime.grid.column_name(source_column)?;
        request.values.iter().find(|(sent, _)| sent == name).map(|(_, value)| value)
    }

    /// What the staged insert shown at display `row` sends for `source_column`, as text.
    pub(in crate::app) fn staged_insert_source_text(&self, tab_id: u64, row: usize, source_column: usize) -> Option<String> {
        let runtime = self.workspace.runtime(tab_id)?;
        let (_, request) = runtime.staged_insert_at(row)?;
        let name = runtime.grid.column_name(source_column)?;
        request.values.iter().find(|(sent, _)| sent == name).map(|(_, value)| value_text(value))
    }

    /// The text of the cell at display `position` when it belongs to a staged insert that sends a value for it.
    pub(in crate::app) fn staged_insert_cell_text(
        &self,
        tab_id: u64,
        position: CellPosition,
    ) -> Option<gpui::SharedString> {
        self.staged_insert_value(tab_id, position).map(|value| value_text(value).into())
    }

    /// Whether the staged insert at `position`'s row sends NULL for the cell's column.
    pub(in crate::app) fn staged_insert_cell_is_null(&self, tab_id: u64, position: CellPosition) -> bool {
        matches!(self.staged_insert_value(tab_id, position), Some(MutationValue::Null))
    }

    /// Sets (or, with `None`, unsets) what the staged insert at display `row` sends for `column`.
    pub(in crate::app) fn set_staged_insert_value(
        &mut self,
        tab_id: u64,
        row: usize,
        column: &str,
        value: Option<MutationValue>,
    ) -> Result<(), SqlEditError> {
        let runtime = self.workspace.runtime_mut(tab_id).ok_or(SqlEditError::StructureUnavailable)?;
        if runtime.sql_apply_running {
            return Err(SqlEditError::ApplyRunning);
        }
        let request = runtime
            .pending_sql_rows
            .iter_mut()
            .find_map(|pending| match pending {
                crate::workspace::PendingSqlRow::Insert { request, row: at } if *at == row => Some(request),
                _ => None,
            })
            .ok_or(SqlEditError::StaleRow)?;
        request.values.retain(|(name, _)| name != column);
        // A cell filled in the grid is of its column.
        request.types.retain(|(name, _)| name != column);
        if let Some(value) = value {
            request.values.push((column.to_owned(), value));
        }
        Ok(())
    }

    /// Opens the inline editor on a cell of a staged insert. A refusal goes to the status row, as for a loaded row.
    pub(in crate::app) fn begin_staged_insert_edit(
        &mut self,
        tab_id: u64,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = CellPosition { row, column };
        let refuse = |this: &mut Self, message: String, cx: &mut Context<Self>| {
            this.view_mut(tab_id).detail_ui.error = Some(message);
            this.notify_tab(tab_id, cx);
        };
        let Some(runtime) = self.workspace.runtime(tab_id) else {
            return;
        };
        if runtime.sql_apply_running {
            return refuse(self, SqlEditError::ApplyRunning.to_string(), cx);
        }
        if runtime.structure_columns.is_empty() {
            self.ensure_table_structure(tab_id, cx);
            let error = match self.workspace.runtime(tab_id) {
                Some(runtime) if runtime.structure_loading => SqlEditError::StructureLoading,
                _ => SqlEditError::StructureUnavailable,
            };
            return refuse(self, error.to_string(), cx);
        }
        let Some(source_column) = self.source_column_for_display(tab_id, column) else {
            return;
        };
        let Some(column_name) = self.grid(tab_id).column_name(source_column).map(str::to_owned) else {
            return;
        };
        if let Some(reason) = self.sql_column_read_only_reason(tab_id, source_column) {
            return refuse(self, reason.into(), cx);
        }
        let Some(catalog) = self.sql_insert_columns(tab_id).into_iter().find(|catalog| catalog.name == column_name) else {
            return refuse(self, format!("{column_name} is not a column of the table."), cx);
        };
        if catalog.is_generated == Some(true) {
            return refuse(self, format!("{column_name} is generated: the server fills it in."), cx);
        }
        self.view_mut(tab_id).detail_ui.error = None;
        let current = self.staged_insert_value(tab_id, position).map(value_text).unwrap_or_default();
        let current = if self.staged_insert_cell_is_null(tab_id, position) { String::new() } else { current };
        let floating = cell_editor_should_float(
            window,
            &current,
            self.view(tab_id)
                .grid_ui
                .layout
                .widths
                .get(column)
                .copied()
                .unwrap_or(crate::grid::ColumnLayout::DEFAULT_WIDTH),
        );
        let editor = if floating {
            cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 6).soft_wrap(true).default_value(current.clone()))
                .into()
        } else {
            cx.new(|cx| InputState::new(window, cx).default_value(current.clone())).into()
        };
        let data_type = match self.tab_is_partiql(tab_id) {
            true => super::column_type::partiql_number_type(&catalog.data_type).to_owned(),
            false => catalog.data_type,
        };
        InlineEditPayload::StagedInsert { column_name, data_type }.store(
            self,
            tab_id,
            position,
            editor,
            current.into(),
            floating,
            false,
            window,
            cx,
        );
    }

    /// Stores what was typed into a staged cell: empty leaves the column to the server, anything else is the
    /// value of the column's type.
    pub(in crate::app) fn commit_staged_insert_edit(
        &mut self,
        tab_id: u64,
        row: usize,
        column_name: &str,
        data_type: &str,
        text: &str,
    ) -> Result<(), SqlEditError> {
        let value = match text.is_empty() {
            true => None,
            false => Some(mutation_value_from_cell(text, data_type)?),
        };
        self.set_staged_insert_value(tab_id, row, column_name, value)
    }

    /// Set NULL on the selected cells when they all belong to staged inserts: the insert then sends NULL for them.
    /// `Ok(false)`: the selection is not (only) staged cells.
    pub(in crate::app) fn set_staged_selection_null(&mut self, tab_id: u64) -> Result<bool, String> {
        let Some(range) = self.view(tab_id).grid_ui.selection.borrow().range.map(|range| range.normalized()) else {
            return Ok(false);
        };
        let grid = self.grid(tab_id);
        if !(range.start.row..=range.end.row).all(|row| grid.is_staged_row(row)) {
            return Ok(false);
        }
        let columns = self.sql_insert_columns(tab_id);
        let mut targets = Vec::new();
        for position in range.cells() {
            let source = self.source_column_for_display(tab_id, position.column).ok_or("Cell is outside the grid")?;
            let name = self.grid(tab_id).column_name(source).ok_or("Cell is outside the grid")?.to_owned();
            let catalog = columns.iter().find(|catalog| catalog.name == name).ok_or_else(|| SqlEditError::StructureUnavailable.to_string())?;
            if catalog.is_generated == Some(true) || !catalog.nullable {
                return Err(format!("{name} cannot be NULL"));
            }
            targets.push((position.row, name));
        }
        // DynamoDB inserts no NULL: the new item goes without the attribute.
        let value = (!self.tab_is_partiql(tab_id)).then_some(MutationValue::Null);
        for (row, name) in targets {
            self.set_staged_insert_value(tab_id, row, &name, value.clone()).map_err(|error| error.to_string())?;
        }
        Ok(true)
    }

    /// Whether the cells of `range` include a row staged for insert.
    pub(in crate::app) fn range_has_staged_row(&self, tab_id: u64, range: crate::grid::CellRange) -> bool {
        let range = range.normalized();
        let grid = self.grid(tab_id);
        grid.staged_rows().iter().any(|row| (range.start.row..=range.end.row).contains(row))
    }
}
