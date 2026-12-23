//! The share of NULLs of each column, shown beside its type in the grid header. It is counted
//! from the rows loaded in the grid only (no query is sent): from the Arrow arrays' validity,
//! or for a document page in one walk of its documents, plus what the staged edits change.
//!
//! A NULL is what the grid draws as NULL. A MongoDB document without the column's field draws a
//! dash, not NULL: it is not counted as NULL, but its row is one of the loaded rows. The SQL,
//! Cassandra, Elasticsearch, Kafka, NATS, Redis and DuckDB-file drivers hand over Arrow nulls for
//! what they have no value for (an Elasticsearch hit without the field and a Kafka record without
//! a key included); a text `null` (a JSON value, say) is a value. Rows staged for insert are not
//! loaded rows and are not counted.

use super::super::*;
use crate::grid::{CellPosition, CellState, PageKey};
use crate::grid_source::GridContentSource;
use crate::i18n::Locale;
use crate::mongo_result::PendingMongoMutation;
use crate::staged_sql::MutationValue;
use gpui::SharedString;

#[cfg(test)]
thread_local! {
    /// How many times this thread counted a page (tests: never per frame).
    pub(in crate::app) static NULL_SHARE_COUNTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The share as the header writes it, `None` when it shows nothing (no NULL, or no row). Above 0
/// and under 1% is `<1%`; short of every row never reads `100%`.
pub(in crate::app) fn null_percent_text(nulls: usize, rows: usize) -> Option<String> {
    if nulls == 0 || rows == 0 {
        return None;
    }
    let (nulls, rows) = (nulls.min(rows) as u128, rows as u128);
    Some(if nulls == rows {
        "100%".to_owned()
    } else if nulls * 100 < rows {
        "<1%".to_owned()
    } else {
        format!("{}%", ((nulls * 100 + rows / 2) / rows).min(99))
    })
}

/// NULLs per source column of the tab's loaded rows, with the staged edits applied.
pub(in crate::app) fn loaded_null_counts(runtime: &crate::workspace::TabRuntime) -> Vec<usize> {
    let grid = &runtime.grid;
    let mut counts = grid.source().null_counts();
    let column_of = |name: &str| (0..grid.column_count()).find(|column| grid.column_name(*column) == Some(name));
    let mut change = |column: usize, was_null: bool, is_null: bool| {
        if let Some(count) = counts.get_mut(column) {
            match (was_null, is_null) {
                (false, true) => *count += 1,
                (true, false) => *count = count.saturating_sub(1),
                _ => {}
            }
        }
    };
    // One entry per staged cell (a second edit of a cell rewrites it, keeping what it was loaded as).
    for edit in &runtime.pending_edits {
        if let Some(column) = column_of(&edit.request.column) {
            change(column, edit.original_is_null, matches!(edit.request.value, MutationValue::Null));
        }
    }
    // MongoDB stages a list: the last change of a field is what the cell stands at.
    let mut seen = std::collections::HashSet::new();
    for mutation in runtime.mongo.mutations.active().iter().rev() {
        let (row, field, is_null) = match mutation {
            PendingMongoMutation::Update { row, field, value, .. } => (*row, field.as_str(), value.is_null()),
            // `$unset` leaves no field, which is not a NULL.
            PendingMongoMutation::Unset { row, field, .. } => (*row, field.as_str(), false),
            PendingMongoMutation::Insert { .. } | PendingMongoMutation::Delete { .. } => continue,
        };
        if row >= grid.row_count() || !seen.insert((row, field)) {
            continue;
        }
        if let Some(column) = column_of(field) {
            change(column, grid.cell_state(CellPosition { row, column }) == CellState::Null, is_null);
        }
    }
    counts
}

/// What a column's header shows; both texts are made once per count.
pub(in crate::app) struct NullShare {
    /// ` · 12% null`, after the type.
    pub label: SharedString,
    pub tooltip: SharedString,
}

/// The shares of one result, valid while the page, the staged edits and the language hold.
pub(in crate::app) struct NullShares {
    page: PageKey<GridContentSource>,
    staged: (u64, u64),
    locale: Locale,
    /// By source column; `None` where no loaded row is NULL.
    columns: Vec<Option<NullShare>>,
}

impl NullShares {
    pub(in crate::app) fn get(&self, source_column: usize) -> Option<&NullShare> {
        self.columns.get(source_column)?.as_ref()
    }
}

impl AppRoot {
    /// Counts the NULLs again when rows or staged edits changed; a key comparison otherwise.
    pub(in crate::app) fn sync_null_shares(&mut self, tab_id: u64) {
        if !self.grid_display.show_null_share {
            self.view_mut(tab_id).grid_ui.null_shares = None;
            return;
        }
        let Some(runtime) = self.workspace.runtime(tab_id) else {
            return;
        };
        let staged = (runtime.staged_revision(), runtime.mongo.mutations.revision());
        let locale = crate::i18n::current();
        if self
            .view(tab_id)
            .grid_ui
            .null_shares
            .as_ref()
            .is_some_and(|cache| cache.page.is(&runtime.grid) && cache.staged == staged && cache.locale == locale)
        {
            return;
        }
        #[cfg(test)]
        NULL_SHARE_COUNTS.with(|counts| counts.set(counts.get() + 1));
        let rows = runtime.grid.loaded_row_count();
        // Only a table-data tab has Profile Column, which counts the whole table.
        let profile = self.profile_target_of_tab(tab_id).is_some();
        let columns = loaded_null_counts(runtime)
            .into_iter()
            .map(|nulls| {
                let percent = null_percent_text(nulls, rows)?;
                let label = format!(" · {}", t!("grid.null_share", percent = percent));
                let mut tooltip = if rows == 1 {
                    t!("grid.null_share_tooltip_one").into_owned()
                } else {
                    t!("grid.null_share_tooltip", percent = percent, count = rows).into_owned()
                };
                if profile {
                    tooltip.push('\n');
                    tooltip.push_str(&t!("grid.null_share_tooltip_profile", action = t!("profile.menu_column")));
                }
                Some(NullShare { label: label.into(), tooltip: tooltip.into() })
            })
            .collect();
        let cache = NullShares { page: runtime.grid.page_key(), staged, locale, columns };
        self.view_mut(tab_id).grid_ui.null_shares = Some(cache);
    }
}
