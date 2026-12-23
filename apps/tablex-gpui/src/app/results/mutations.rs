use super::super::*;
use super::column_type::partiql_number_type;
use super::editing::{is_hex_bytes, reads_as_json_container, InsertValuesError, MutationInputError};

#[derive(Debug)]
pub(in crate::app) enum CloneSqlRow {
    Ready(InsertRowRequest),
    NeedsValues {
        request: InsertRowRequest,
        missing: Vec<String>,
    },
}

pub(in crate::app) fn finish_sql_clone_draft(
    request: InsertRowRequest,
    missing: &[String],
    json: &str,
    columns: &[crate::catalog::CatalogColumn],
) -> Result<InsertRowRequest, String> {
    let values = insert_values_from_json(json, columns)?;
    check_clone_draft(request, missing, values, columns)
}

/// `request` with the `values` of its draft, which must name a new key and keep every column the row was copied from.
fn check_clone_draft(
    mut request: InsertRowRequest,
    missing: &[String],
    values: Vec<(String, MutationValue)>,
    columns: &[crate::catalog::CatalogColumn],
) -> Result<InsertRowRequest, String> {
    for name in missing {
        if !values
            .iter()
            .any(|(field, value)| field == name && !matches!(value, MutationValue::Null))
        {
            return Err(format!(
                "Enter a new non-NULL value for required primary key {name}"
            ));
        }
    }
    for (name, _) in &values {
        let column = columns
            .iter()
            .find(|column| &column.name == name)
            .ok_or("Clone column is not in the table")?;
        if column.is_generated != Some(false) || column.auto_increment != Some(false) {
            return Err(format!(
                "{name} is generated or has unknown insert metadata"
            ));
        }
    }
    for (name, _) in &request.values {
        if !values.iter().any(|(field, _)| field == name) {
            return Err(format!("Clone draft must retain source column {name}"));
        }
    }
    request.values = values;
    Ok(request)
}

/// What confirming the insert editor's `text` stages: the values of the new row `empty`. `shown` is the row the text was
/// written from (the item a clone copies, or the staged insert it replaces) and `new_keys` the keys a clone must be given.
pub(in crate::app) fn insert_from_draft(
    text: &str,
    partiql: bool,
    columns: &[crate::catalog::CatalogColumn],
    empty: InsertRowRequest,
    shown: Option<&InsertRowRequest>,
    new_keys: Option<&[String]>,
) -> Result<InsertRowRequest, String> {
    let clone = shown.zip(new_keys);
    if !partiql {
        return match clone {
            Some((template, missing)) => finish_sql_clone_draft(template.clone(), missing, text, columns),
            None => insert_values_from_json(text, columns).map(|values| InsertRowRequest { values, ..empty }).map_err(String::from),
        };
    }
    // DynamoDB takes any attribute.
    let mut columns = columns.to_vec();
    let (values, types) = partiql_insert_values(text, &mut columns, shown)?;
    match clone {
        Some((template, missing)) => check_clone_draft(template.clone(), missing, values, &columns).map(|request| InsertRowRequest { types, ..request }),
        None => Ok(InsertRowRequest { values, types, ..empty }),
    }
}

/// An attribute of a DynamoDB item as a column of a new row: `data_type` is what the page gives it (empty: nothing does).
fn new_attribute(name: &str, data_type: &str) -> crate::catalog::CatalogColumn {
    crate::catalog::CatalogColumn {
        name: name.to_owned(),
        data_type: data_type.to_owned(),
        nullable: true,
        is_generated: Some(false),
        auto_increment: Some(false),
        ..Default::default()
    }
}

/// The values of a new row, and the DynamoDB type of each that was given one.
type TypedValues = (Vec<(String, MutationValue)>, Vec<(String, String)>);

/// The values of a DynamoDB item written as JSON, and the type of each. A value left as the draft showed it keeps the value
/// and the type `shown` has: the draft is a view of a row, never where an untouched value comes from. What was changed or
/// added has the JSON's own type, whatever the column of the other items holds: a string stays a string, an array in a column
/// of sets is a set, and a column of binary values takes `0x` and lowercase hex only, which JSON has no other way to say. Keys
/// are read by their declared types. Any attribute is taken: one without a column is added to `columns`.
fn partiql_insert_values(text: &str, columns: &mut Vec<crate::catalog::CatalogColumn>, shown: Option<&InsertRowRequest>) -> Result<TypedValues, String> {
    use crate::json_text::Member;
    let members = crate::json_text::object_members(text).map_err(|error| String::from(InsertValuesError::Json(error)))?;
    let names: Vec<String> = members.iter().map(|(name, _)| name.clone()).collect();
    let (mut values, mut types) = (Vec::with_capacity(members.len()), Vec::new());
    for (name, member) in members {
        if !columns.iter().any(|column| column.name == name) {
            columns.push(new_attribute(&name, ""));
        }
        let column = columns.iter().find(|column| column.name == name).expect("just added");
        if let Some((value, kind)) = shown.and_then(|shown| left_as_shown(shown, columns, &name, &member).or_else(|| renamed(shown, columns, &names, column, &member))) {
            types.extend(kind.map(|kind| (name.clone(), kind)));
            values.push((name, value));
            continue;
        }
        if column.primary_key {
            let value = match member {
                Member::Null => return Err(InsertValuesError::NullNotAllowed(name).into()),
                Member::Bool(value) => MutationValue::Boolean(value),
                Member::Number(literal) => MutationValue::Number(literal.to_string()),
                Member::String(value) => mutation_value_from_cell(&value, partiql_number_type(&column.data_type)).map_err(|error| String::from(InsertValuesError::InvalidValue { column: name.clone(), error }))?,
                Member::Json(raw) => MutationValue::Text(raw.to_string()),
            };
            values.push((name, value));
            continue;
        }
        let (value, kind) = match member {
            Member::Null => (MutationValue::Null, None),
            Member::Bool(value) => (MutationValue::Boolean(value), Some("boolean")),
            Member::Number(literal) => (MutationValue::Number(literal.to_string()), Some("decimal")),
            Member::String(value) if column.data_type == "binary" => {
                if !is_hex_bytes(&value) || value.bytes().any(|byte| matches!(byte, b'A'..=b'F')) {
                    return Err(InsertValuesError::InvalidValue { column: name, error: MutationInputError::Binary }.into());
                }
                (MutationValue::Text(value), Some("binary"))
            }
            Member::String(value) => (MutationValue::Text(value), Some("string")),
            Member::Json(raw) => {
                let kind = match raw.trim_start().starts_with('{') {
                    true => "map",
                    false if column.data_type.starts_with("set<") => column.data_type.as_str(),
                    false => "list",
                };
                (MutationValue::Text(raw.to_string()), Some(kind))
            }
        };
        if let Some(kind) = kind {
            types.push((name.clone(), kind.to_owned()));
        }
        values.push((name, value));
    }
    Ok((values, types))
}

/// Whether `text` could be meant as something else than a string (as the driver reads it).
fn reads_as_another_type(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.parse::<f64>().is_ok() || trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("false") || trimmed.starts_with("0x") || trimmed.starts_with("0X") || trimmed.starts_with(['{', '['])
}

/// The type the draft of `row` shows `name` as: the one the row gave it, else its column's.
fn shown_kind<'a>(row: &'a InsertRowRequest, columns: &'a [crate::catalog::CatalogColumn], name: &str) -> Option<&'a str> {
    let given = row.types.iter().find(|(typed, _)| typed == name).map(|(_, kind)| kind.as_str());
    given.or_else(|| columns.iter().find(|column| column.name == name).map(|column| column.data_type.as_str()))
}

/// `number` as JSON writes it, every digit kept: no `+` and no leading zeros, a digit on each side of a point (`.5` is `0.5`,
/// `5.` is `5`, `007` is `7`). `None`: it is no number.
fn json_number(number: &str) -> Option<String> {
    let number = engine_driver_kit::partiql::number(number)?;
    let (sign, unsigned) = number.strip_prefix('-').map_or(("", number), |unsigned| ("-", unsigned));
    let (mantissa, exponent) = unsigned.split_at(unsigned.find(['e', 'E']).unwrap_or(unsigned.len()));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let whole = Some(whole.trim_start_matches('0')).filter(|whole| !whole.is_empty()).unwrap_or("0");
    let point = if fraction.is_empty() { "" } else { "." };
    Some(format!("{sign}{whole}{point}{fraction}{exponent}"))
}

/// How the draft writes `value`, of the type `kind`: as that type in JSON, where JSON has it.
fn draft_literal(value: &MutationValue, kind: Option<&str>) -> Option<String> {
    let nested = kind.is_some_and(|kind| matches!(kind, "map" | "list") || kind.starts_with("set<"));
    Some(match value {
        MutationValue::Null => "null".to_owned(),
        MutationValue::Boolean(value) => value.to_string(),
        MutationValue::Number(number) => match json_number(number) {
            Some(number) => number,
            None => serde_json::to_string(number).ok()?,
        },
        MutationValue::Text(text) if nested && reads_as_json_container(text) => text.clone(),
        MutationValue::Text(text) => serde_json::to_string(text).ok()?,
    })
}

/// The value and the type `shown` has for `name`, when `member` of the draft is still what it was written as (a map or a list
/// re-indented is).
fn left_as_shown(shown: &InsertRowRequest, columns: &[crate::catalog::CatalogColumn], name: &str, member: &crate::json_text::Member<'_>) -> Option<(MutationValue, Option<String>)> {
    use crate::json_text::Member;
    let (_, value) = shown.values.iter().find(|(held, _)| held == name)?;
    let written = format!("{{\"v\": {}}}", draft_literal(value, shown_kind(shown, columns, name))?);
    let (_, written) = crate::json_text::object_members(&written).ok()?.pop()?;
    let same = match (&written, member) {
        (Member::Json(written), Member::Json(member)) => crate::json_text::pretty(written) == crate::json_text::pretty(member),
        _ => written == *member,
    };
    same.then(|| (value.clone(), shown.types.iter().find(|(typed, _)| typed == name).map(|(_, kind)| kind.clone())))
}

/// The value and the type of the attribute of `shown` the draft now has under the new name of `column`: one that is not in `names` any
/// more and was written as `member` is. JSON has no binary value and no set, so a rename would else make them a string and a list.
/// `None` when there is none, or when two of different types were written alike.
fn renamed(shown: &InsertRowRequest, columns: &[crate::catalog::CatalogColumn], names: &[String], column: &crate::catalog::CatalogColumn, member: &crate::json_text::Member<'_>) -> Option<(MutationValue, Option<String>)> {
    if column.primary_key || shown.values.iter().any(|(held, _)| *held == column.name) {
        return None;
    }
    let is_key = |name: &str| columns.iter().any(|column| column.primary_key && column.name == name);
    let gone = shown.values.iter().map(|(held, _)| held).filter(|held| !names.contains(*held) && !is_key(held.as_str()));
    let mut found = gone.filter_map(|held| left_as_shown(shown, columns, held, member).map(|(value, _)| (value, shown_kind(shown, columns, held).map(str::to_owned))));
    let (value, kind) = found.next()?;
    found.all(|(_, other)| other == kind).then_some((value, kind))
}

/// [`insert_request_json`] for DynamoDB: each value as its type in JSON. What the draft does not change is taken from
/// `request`, not from this text (see [`partiql_insert_values`]).
fn partiql_insert_json(request: &InsertRowRequest, columns: &[crate::catalog::CatalogColumn]) -> Option<String> {
    let members = request
        .values
        .iter()
        .map(|(name, value)| Some(format!("  {}: {}", serde_json::to_string(name).ok()?, draft_literal(value, shown_kind(request, columns, name))?)))
        .collect::<Option<Vec<_>>>()?;
    Some(format!("{{\n{}\n}}", members.join(",\n")))
}

/// The values of a staged insert as the pretty JSON object the insert editor takes.
fn insert_request_json(request: &InsertRowRequest) -> Option<String> {
    let values = request
        .values
        .iter()
        .map(|(name, value)| {
            let json = match value {
                MutationValue::Null => serde_json::Value::Null,
                MutationValue::Text(value) | MutationValue::Number(value) => serde_json::Value::String(value.clone()),
                MutationValue::Boolean(value) => serde_json::Value::Bool(*value),
            };
            (name.clone(), json)
        })
        .collect::<serde_json::Map<_, _>>();
    serde_json::to_string_pretty(&values).ok()
}

const APPLY_ATOMIC_NOTICE: &str =
    "All staged SQL changes commit together or roll back together. Cancel preserves them.";
const APPLY_NON_ATOMIC_NOTICE: &str = "This database has no transactions: the changes are checked first but applied one after another, so a failure part-way can leave some of them applied. Cancel preserves them.";

/// What the Apply dialog promises about a batch on a `kind` connection.
pub(in crate::app) fn apply_notice(kind: ConnectionKind) -> &'static str {
    if kind.applies_batches_atomically() {
        APPLY_ATOMIC_NOTICE
    } else {
        APPLY_NON_ATOMIC_NOTICE
    }
}

/// A SQL row delete ready to be staged: the engine request (first key column)
/// plus the whole key of the row it was prepared on.
#[derive(Debug, Clone)]
pub(in crate::app) struct PreparedSqlDelete {
    pub(in crate::app) request: DeleteRowRequest,
    pub(in crate::app) key: crate::workspace::RowKey,
}

/// Why Clone as New Row is unavailable on a table result; the menu shows [`Self::reason`] under the
/// disabled entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum CloneBlocker {
    /// The table's columns are not loaded (yet).
    Loading,
    /// Reading the table's columns failed.
    StructureFailed,
    /// The driver does not say which columns the server fills (generated, auto-increment).
    NoMetadata,
    Applying,
    /// The tab's statement is not a plain `SELECT` of the table.
    NotPlainSelect,
}

impl CloneBlocker {
    pub(in crate::app) fn reason(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Loading => t!("grid.clone_blocked_loading"),
            Self::StructureFailed => t!("grid.clone_blocked_structure"),
            Self::NoMetadata => t!("grid.clone_blocked_metadata"),
            Self::Applying => t!("grid.clone_blocked_applying"),
            Self::NotPlainSelect => t!("grid.clone_blocked_query"),
        }
    }
}

impl AppRoot {
    pub(in crate::app) fn sql_clone_available(&self, tab_id: u64) -> bool {
        self.sql_sort_available(tab_id) && self.sql_clone_blocker(tab_id).is_none()
    }

    /// What keeps a clone of a row of this table result from being staged, if anything. A table
    /// with no key, a composite key or a key the user fills is no blocker: the clone is a staged
    /// insert of the row's values, minus the columns the server fills, and the key columns the
    /// server does not fill are asked for in the draft.
    pub(in crate::app) fn sql_clone_blocker(&self, tab_id: u64) -> Option<CloneBlocker> {
        let Some((tab, runtime)) = self
            .workspace
            .tab(tab_id)
            .and_then(|tab| Some((tab, self.workspace.runtime(tab_id)?)))
        else {
            return Some(CloneBlocker::Loading);
        };
        if runtime.sql_apply_running {
            return Some(CloneBlocker::Applying);
        }
        if runtime.structure_columns.is_empty() {
            return Some(if runtime.structure_loading || runtime.structure_error.is_none() {
                CloneBlocker::Loading
            } else {
                CloneBlocker::StructureFailed
            });
        }
        if runtime
            .structure_columns
            .iter()
            .any(|column| column.is_generated.is_none() || column.auto_increment.is_none())
        {
            return Some(CloneBlocker::NoMetadata);
        }
        let plain_select = runtime.grid.column_name(0).is_some_and(|column| {
            super::context_menu::sorted_sql_query(
                self.sql_table_dialect(tab),
                &tab.sql,
                &self.sql_row_schema(tab),
                &tab.collection,
                column,
                false,
            )
            .is_ok()
        });
        (!plain_select).then_some(CloneBlocker::NotPlainSelect)
    }
    pub(in crate::app) fn sql_row_schema(&self, tab: &Tab) -> String {
        tab.schema.clone().unwrap_or_else(|| {
            if tab.query_mode.is_sqlite_table()
                || self.saved_connections.iter().any(|saved| {
                    saved.matches_id(&tab.connection_id) && matches!(saved.kind, ConnectionKind::Sqlite | ConnectionKind::Duckdb)
                })
            {
                "main".into()
            } else {
                "public".into()
            }
        })
    }
    /// What the Apply dialog of `tab_id` promises about its batch.
    pub(in crate::app) fn apply_dialog_notice(&self, tab_id: u64) -> &'static str {
        let connection = self
            .workspace
            .tab(tab_id)
            .map(|tab| tab.connection_id.as_str());
        connection
            .and_then(|connection| {
                self.saved_connections
                    .iter()
                    .find(|saved| saved.matches_id(connection))
            })
            .map_or(APPLY_ATOMIC_NOTICE, |saved| apply_notice(saved.kind))
    }

    pub(in crate::app) fn confirm_apply_sql_changes(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(runtime) = self.workspace.runtime(tab_id) else {
            return;
        };
        if runtime.sql_apply_running {
            return;
        }
        let count = runtime.pending_edits.len() + runtime.pending_sql_rows.len();
        if count == 0 {
            return;
        }
        if self.refuse_read_only_edit(tab_id, cx) {
            return;
        }
        // A typed connection follows its type's "confirm data changes"; one
        // without a type keeps asking, as it always did.
        let effective = self.effective_for_tab(tab_id);
        if effective.connection_type.is_some() && !effective.confirm_data_change {
            self.apply_pending_edit(tab_id, cx);
            return;
        }
        let notice = self.apply_dialog_notice(tab_id);
        let virtual_notice = self.virtual_key_notice(tab_id);
        let summary = effective
            .confirm_data_change
            .then(|| self.data_change_summary_lines(tab_id));
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            dialog
                .title(format!("Apply {count} staged changes?"))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .when_some(summary.clone(), |this, lines| {
                            this.child(
                                div()
                                    .debug_selector(|| "data-change-summary".into())
                                    .flex()
                                    .flex_col()
                                    .children(lines),
                            )
                        })
                        .child(notice)
                        .when_some(virtual_notice.clone(), |this, text| {
                            this.child(
                                div()
                                    .debug_selector(|| "virtual-key-notice".into())
                                    .text_size(px(11.0))
                                    .text_color(theme::text_muted())
                                    .child(text),
                            )
                        }),
                )
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text("Apply"))
                .confirm()
                .on_ok(move |_, _, cx| {
                    let _ = root.update(cx, |this, cx| this.apply_pending_edit(tab_id, cx));
                    true
                })
        });
    }

    pub(in crate::app) fn prepare_sql_delete(
        &self,
        tab_id: u64,
        row: usize,
    ) -> Result<PreparedSqlDelete, SqlEditError> {
        let tab = self
            .workspace
            .tab(tab_id)
            .ok_or(SqlEditError::NoActiveTab)?;
        let grid = self.grid(tab_id);
        if !self.sql_sort_available(tab_id) || row >= grid.row_count() {
            return Err(SqlEditError::NotDeletable);
        }
        let runtime = self
            .workspace
            .runtime(tab.id)
            .ok_or(SqlEditError::StructureUnavailable)?;
        if runtime.sql_apply_running {
            return Err(SqlEditError::ApplyRunning);
        }
        if !runtime.query.can_run() {
            return Err(SqlEditError::QueryRunning);
        }
        let primary_key = self.sql_edit_key(tab.id)?;
        // Every key column, read now: the delete stays addressed by this key
        // whatever the grid shows by the time it is applied.
        let key = self.sql_row_key(tab.id, row)?;
        let missing = || SqlEditError::KeyValueMissing {
            row,
            column: primary_key.name.clone(),
        };
        let column = (0..grid.column_count())
            .find(|index| grid.column_name(*index) == Some(primary_key.name.as_str()))
            .ok_or_else(|| SqlEditError::KeyColumnMissing(primary_key.name.clone()))?;
        let text = grid
            .full_cell_text(CellPosition { row, column })
            .ok_or_else(missing)?;
        let key_value = self.key_cell_value(tab_id, row, column, &text, &primary_key.data_type)?;
        Ok(PreparedSqlDelete {
            request: DeleteRowRequest {
                database: tab.database.clone(),
                schema: self.sql_row_schema(tab),
                table: tab.collection.clone(),
                key_column: primary_key.name.clone(),
                key_value,
            },
            key,
        })
    }

    pub(in crate::app) fn prepare_sql_clone(
        &self,
        tab_id: u64,
        row: usize,
    ) -> Result<CloneSqlRow, String> {
        let tab = self.workspace.tab(tab_id).ok_or("No active SQL table")?;
        let grid = self.grid(tab_id);
        if !self.sql_sort_available(tab_id) || row >= grid.row_count() {
            return Err("SQL clone requires a connected table result".into());
        }
        let runtime = self
            .workspace
            .runtime(tab.id)
            .ok_or("Table structure unavailable")?;
        if runtime.sql_apply_running {
            return Err("Wait for SQL Apply to finish".into());
        }
        if runtime.structure_columns.is_empty()
            || runtime
                .structure_columns
                .iter()
                .any(|column| column.is_generated.is_none() || column.auto_increment.is_none())
        {
            return Err(
                "Cannot safely clone SQL rows: catalog generated/default metadata is unavailable"
                    .into(),
            );
        }
        let partiql = self.tab_is_partiql(tab_id);
        let column = grid.column_name(0).ok_or("Source column unavailable")?;
        super::context_menu::sorted_sql_query(
            self.sql_table_dialect(tab),
            &tab.sql,
            &self.sql_row_schema(tab),
            &tab.collection,
            column,
            false,
        )
        .map_err(|error| error.to_string())?;
        // DynamoDB: the item's own attributes (the page's columns), not the ones a sample of the table has.
        let columns = self.sql_insert_columns(tab_id);
        let mut values = Vec::with_capacity(columns.len());
        let mut types = Vec::new();
        let mut missing = Vec::new();
        for column in &columns {
            if column.is_generated == Some(true) || column.auto_increment == Some(true) {
                continue;
            }
            if column.primary_key {
                missing.push(column.name.clone());
                continue;
            }
            let source_column = (0..grid.column_count())
                .find(|index| grid.column_name(*index) == Some(column.name.as_str()))
                .ok_or_else(|| format!("{} is missing from the current result", column.name))?;
            let position = CellPosition {
                row,
                column: source_column,
            };
            let visible_columns = &self.view(tab_id).grid_ui.visible_columns;
            let display_column = if visible_columns.is_empty() {
                Some(source_column)
            } else {
                visible_columns
                    .iter()
                    .position(|index| *index == source_column)
            };
            let pending = display_column.and_then(|index| {
                runtime
                    .pending_edits
                    .iter()
                    .find(|edit| edit.row == row && edit.column == index)
            });
            // NULL is the cell's null flag, never its text: a stored string
            // `null` is cloned as that string.
            let value = if let Some(pending) = pending {
                pending.request.value.clone()
            } else if grid.cell_state(position) == crate::grid::CellState::Missing {
                // The clone of an item without the attribute has none either.
                continue;
            } else if grid.cell_is_null(position) {
                MutationValue::Null
            } else {
                let full = grid
                    .full_cell_text(position)
                    .ok_or("Full cell value unavailable")?;
                if let Some(reason) = self
                    .sql_column_read_only_reason(tab_id, source_column)
                    .or_else(|| self.sql_cell_read_only_reason(tab_id, row, source_column))
                {
                    return Err(format!("{}: {reason}", column.name));
                }
                mutation_value_from_cell(
                    &full,
                    &self.sql_edit_data_type(tab_id, source_column, row),
                )
                .map_err(|error| format!("{}: {error}", column.name))?
            };
            if partiql {
                // An insert leaves a NULL out (see the edit contract): the new item does not have the attribute.
                if matches!(value, MutationValue::Null) {
                    continue;
                }
                if matches!(column.data_type.as_str(), "mixed" | "null") && matches!(&value, MutationValue::Text(text) if reads_as_another_type(text)) {
                    return Err(format!(
                        "{}: the attribute has several types here and this text could be more than a string, so a copy cannot know which: add the item with PartiQL",
                        column.name
                    ));
                }
            }
            if matches!(value, MutationValue::Null) && !column.nullable {
                return Err(format!("{} is nonnullable", column.name));
            }
            if partiql {
                // The type the copied value has: an empty text is a string wherever it was held.
                let kind = match &value {
                    MutationValue::Text(text) if text.is_empty() || matches!(column.data_type.as_str(), "mixed" | "null") => "string",
                    _ => column.data_type.as_str(),
                };
                types.push((column.name.clone(), kind.to_owned()));
            }
            values.push((column.name.clone(), value));
        }
        let request = InsertRowRequest {
            database: tab.database.clone(),
            schema: self.sql_row_schema(tab),
            table: tab.collection.clone(),
            values,
            types,
        };
        Ok(if missing.is_empty() {
            CloneSqlRow::Ready(request)
        } else {
            CloneSqlRow::NeedsValues { request, missing }
        })
    }

    /// DynamoDB inserts no NULL (an item lacks the attribute instead): a new row shows what it will store.
    pub(in crate::app) fn leave_out_nulls(&self, tab_id: u64, request: &mut InsertRowRequest) {
        if self.tab_is_partiql(tab_id) {
            request.values.retain(|(_, value)| !matches!(value, MutationValue::Null));
        }
    }

    /// The columns a new row of the tab's table is made of. DynamoDB: the attributes of the page's items, each with the type
    /// the page gives it (the structure is a sample, so it only says which are keys), and a key the page may lack.
    pub(in crate::app) fn sql_insert_columns(&self, tab_id: u64) -> Vec<crate::catalog::CatalogColumn> {
        let Some(runtime) = self.workspace.runtime(tab_id) else {
            return Vec::new();
        };
        let structure = &runtime.structure_columns;
        if !self.tab_is_partiql(tab_id) {
            return structure.clone();
        }
        let grid = self.grid(tab_id);
        let mut columns: Vec<_> = (0..grid.column_count())
            .filter_map(|at| {
                let name = grid.column_name(at)?;
                Some(match structure.iter().find(|column| column.primary_key && column.name == name) {
                    Some(key) => key.clone(),
                    None => new_attribute(name, self.page_driver_type(tab_id, at).unwrap_or_default()),
                })
            })
            .collect();
        for key in structure.iter().filter(|column| column.primary_key) {
            if !columns.iter().any(|column| column.name == key.name) {
                columns.push(key.clone());
            }
        }
        columns
    }

    /// The row of the grid a new row is staged under: the selection's last row (`None`: nothing is selected).
    pub(in crate::app) fn current_grid_row(&self, tab_id: u64) -> Option<usize> {
        self.view(tab_id)
            .grid_ui
            .selection
            .borrow()
            .range
            .map(|range| range.normalized().end.row)
    }

    /// Stages `request` as a new row shown right under display row `after` (at the end of the grid when `None`),
    /// selected and scrolled into view.
    pub(in crate::app) fn stage_sql_insert(
        &mut self,
        mut request: InsertRowRequest,
        tab_id: u64,
        after: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_read_only_edit(tab_id, cx) {
            return;
        }
        self.leave_out_nulls(tab_id, &mut request);
        let Some(runtime) = self
            .workspace
            .runtime_mut(tab_id)
            .filter(|runtime| !runtime.sql_apply_running)
        else {
            return;
        };
        let at = runtime.stage_insert(request, after);
        self.select_grid_cell(tab_id, CellPosition { row: at, column: 0 });
        self.view(tab_id)
            .grid_scroll
            .scroll_to_item(at, gpui::ScrollStrategy::Nearest);
        self.notify_tab(tab_id, cx);
    }

    /// Stages a row with no values under the current row, for the user to fill in cell by cell: what the server
    /// fills in (an id, a default) is left to it.
    pub(in crate::app) fn stage_empty_sql_insert(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        let request = InsertRowRequest {
            database: tab.database.clone(),
            schema: self.sql_row_schema(tab),
            table: tab.collection.clone(),
            values: Vec::new(),
            types: Vec::new(),
        };
        let after = self.current_grid_row(tab_id);
        self.stage_sql_insert(request, tab_id, after, cx);
    }

    /// Takes the staged row shown at display row `row` back (it was never sent); `true` when there was one. The
    /// selection moves to the row that takes its place.
    pub(in crate::app) fn unstage_sql_insert(&mut self, tab_id: u64, row: usize, cx: &mut Context<Self>) -> bool {
        let Some(runtime) = self.workspace.runtime_mut(tab_id).filter(|runtime| !runtime.sql_apply_running) else {
            return false;
        };
        let Some(index) = runtime.pending_sql_rows.iter().position(|pending| {
            matches!(pending, crate::workspace::PendingSqlRow::Insert { row: at, .. } if *at == row)
        }) else {
            return false;
        };
        runtime.remove_staged_insert(index);
        let last = runtime.grid.row_count().checked_sub(1);
        if let Some(last) = last {
            self.select_grid_cell(tab_id, CellPosition { row: row.min(last), column: 0 });
        } else {
            self.view(tab_id).grid_ui.selection.borrow_mut().clear();
        }
        self.refresh_cell_detail(tab_id);
        self.notify_tab(tab_id, cx);
        true
    }

    #[cfg(test)]
    pub(in crate::app) fn stage_sql_delete(
        &mut self,
        prepared: PreparedSqlDelete,
        row: usize,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) {
        self.stage_sql_deletes(vec![(row, prepared)], tab_id, cx);
    }

    /// Stages the deletes of several rows, all or none: `false` when nothing was staged.
    fn stage_sql_deletes(&mut self, deletes: Vec<(usize, PreparedSqlDelete)>, tab_id: u64, cx: &mut Context<Self>) -> bool {
        if self.refuse_read_only_edit(tab_id, cx) {
            return false;
        }
        // The grid must still show the rows the dialog was opened on, and no
        // query may be about to replace them.
        if deletes.iter().any(|(row, prepared)| self.sql_row_key(tab_id, *row).as_ref() != Ok(&prepared.key)) {
            self.view_mut(tab_id).detail_ui.error = Some(SqlEditError::StaleRow.to_string());
            self.notify_tab(tab_id, cx);
            return false;
        }
        let Some(runtime) = self
            .workspace
            .runtime_mut(tab_id)
            .filter(|runtime| !runtime.sql_apply_running && runtime.query.can_run())
        else {
            return false;
        };
        let mut staged = std::collections::HashSet::with_capacity(deletes.len());
        for (row, PreparedSqlDelete { request, key }) in deletes {
            if runtime.pending_deleted_rows.insert(row) {
                staged.insert(row);
                runtime
                    .pending_sql_rows
                    .push(crate::workspace::PendingSqlRow::Delete { row, request, key });
            }
        }
        let removed = runtime
            .pending_edits
            .iter()
            .filter(|edit| staged.contains(&edit.row))
            .map(|edit| CellPosition { row: edit.row, column: edit.column })
            .collect::<Vec<_>>();
        runtime.pending_edits.retain(|edit| !staged.contains(&edit.row));
        for position in removed {
            runtime.remove_pending_cell_text(position);
        }
        self.notify_tab(tab_id, cx);
        true
    }

    /// Whether the selection covers rows (not picked columns) and `position` is in it.
    pub(in crate::app) fn selected_rows_include(&self, tab_id: u64, position: CellPosition) -> bool {
        let selection = self.view(tab_id).grid_ui.selection.borrow();
        selection.columns.is_none() && selection.includes(position)
    }

    /// The display rows a delete acts on: those of the selected cells that are not staged for deletion yet. Picked
    /// columns select no rows.
    pub(in crate::app) fn rows_to_delete(&self, tab_id: u64) -> Vec<usize> {
        let selection = self.view(tab_id).grid_ui.selection.borrow();
        let Some(range) = selection.range.filter(|_| selection.columns.is_none()).map(|range| range.normalized()) else {
            return Vec::new();
        };
        let Some(runtime) = self.workspace.runtime(tab_id) else {
            return Vec::new();
        };
        let end = (range.end.row + 1).min(runtime.grid.row_count());
        (range.start.row..end).filter(|row| !runtime.pending_deleted_rows.contains(row)).collect()
    }

    /// Asks before staging the deletion of the selected rows (every one of them; all or none).
    pub(in crate::app) fn confirm_delete_selected_row(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.workspace.tab(tab_id).cloned() else {
            return;
        };
        // A Kafka message is never deleted from here: the keyboard gets the same answer as the buttons that are not there.
        if self.tab_connection_kind(tab_id) == Some(ConnectionKind::Kafka) && self.refuse_read_only_edit(tab_id, cx) {
            return;
        }
        let rows = self.rows_to_delete(tab_id);
        if rows.is_empty() {
            return;
        }
        if tab.query_mode.is_mongo_find() {
            self.confirm_delete_mongo_rows(tab, rows, window, cx);
            return;
        }
        // A row staged for insert was never stored: taking it back needs no confirmation.
        if let [row] = rows[..] {
            if self.unstage_sql_insert(tab_id, row, cx) {
                return;
            }
        }
        let (new, stored): (Vec<usize>, Vec<usize>) = rows.into_iter().partition(|row| self.grid(tab_id).is_staged_row(*row));
        let deletes: Result<Vec<_>, _> =
            stored.iter().map(|row| self.prepare_sql_delete(tab_id, *row).map(|prepared| (*row, prepared))).collect();
        let deletes = match deletes {
            Ok(deletes) => deletes,
            Err(error) => {
                let error = error.to_string();
                window.open_alert_dialog(cx, move |dialog, _, _| {
                    dialog.title(t!("grid.cannot_stage_deletion")).child(error.clone())
                });
                return;
            }
        };
        if deletes.is_empty() {
            self.discard_new_rows(tab_id, &new, cx);
            return;
        }
        let (title, body) = match stored[..] {
            [row] => (t!("grid.stage_deletion_one", row = row + 1), t!("grid.stage_deletion_note_one")),
            _ => (t!("grid.stage_deletion_other", count = stored.len()), t!("grid.stage_deletion_note_other")),
        };
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            let (deletes, new) = (deletes.clone(), new.clone());
            dialog
                .title(title.clone())
                .child(body.clone())
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text(t!("grid.delete")),
                )
                .confirm()
                .on_ok(move |_, _, cx| {
                    let deletes = deletes.clone();
                    let _ = root.update(cx, |this, cx| {
                        // The new rows go last: taking one back moves the rows under it.
                        if this.stage_sql_deletes(deletes, tab_id, cx) {
                            this.discard_new_rows(tab_id, &new, cx);
                        }
                    });
                    true
                })
        });
        self.notify_tab(tab_id, cx);
    }

    /// Takes back the staged inserts shown at `rows` (ascending), from the last up so the others keep their place.
    fn discard_new_rows(&mut self, tab_id: u64, rows: &[usize], cx: &mut Context<Self>) {
        for row in rows.iter().rev() {
            self.unstage_sql_insert(tab_id, *row, cx);
        }
    }

    fn confirm_delete_mongo_rows(
        &mut self,
        tab: Tab,
        rows: Vec<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut deletes = Vec::with_capacity(rows.len());
        for row in &rows {
            let Ok(row_fields) = self.mongo_row_fields(tab.id, *row) else {
                return;
            };
            // A row the page has no `_id` for cannot be addressed: say so instead
            // of staging a delete that could hit nothing, or something else.
            if row_fields.mutation_identity.is_null() {
                let message = super::mongo::MongoEditRefusal::NoIdentity.to_string();
                window.open_alert_dialog(cx, move |dialog, _, _| {
                    dialog.title(t!("grid.cannot_stage_deletion")).child(message.clone())
                });
                return;
            }
            deletes.push((*row, row_fields.mutation_identity.clone()));
        }
        let root = cx.entity().downgrade();
        let database = tab.database.clone();
        let collection = tab.collection.clone();
        let (title, body) = match rows[..] {
            [row] => (t!("grid.delete_document_one", row = row + 1), t!("grid.delete_document_note_one")),
            _ => (t!("grid.delete_document_other", count = rows.len()), t!("grid.delete_document_note_other")),
        };
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            let database = database.clone();
            let collection = collection.clone();
            let deletes = deletes.clone();
            dialog
                .title(title.clone())
                .child(body.clone())
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text(t!("grid.delete")),
                )
                .confirm()
                .footer(
                    gpui_component::dialog::DialogFooter::new()
                        .child(
                            gpui_component::dialog::DialogClose::new()
                                .trigger(|button| button.label(t!("common.cancel"))),
                        )
                        .child(
                            div()
                                .debug_selector(|| "mongo-delete-confirm".into())
                                .child(
                                    gpui_component::dialog::DialogAction::new()
                                        .child(Button::new("delete").label(t!("grid.delete")).primary()),
                                ),
                        ),
                )
                .on_ok(move |_, _, cx| {
                    let mutations = deletes
                        .iter()
                        .map(|(row, identity)| PendingMongoMutation::Delete {
                            request: MutationRequest {
                                operation_id: crate::mongo_result::STAGED_OPERATION_ID,
                                kind: "delete".into(),
                                database: Some(database.clone()),
                                object: Some(collection.clone()),
                                identity: identity.clone(),
                                payload: serde_json::json!({}),
                            },
                            row: *row,
                        })
                        .collect();
                    // One undo step for all of them.
                    let _ = root.update(cx, |this, cx| this.stage_mongo_mutations(tab.id, mutations, cx));
                    true
                })
        });
        cx.notify();
    }

    pub(in crate::app) fn open_insert_row_editor(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.workspace.tab(tab_id).cloned() else {
            return;
        };
        if self.tab_connection_kind(tab_id) == Some(ConnectionKind::Kafka) && self.refuse_read_only_edit(tab_id, cx) {
            return;
        }
        if tab.query_mode.is_mongo_find() {
            self.open_mongo_insert_row_editor(tab, window, cx);
            return;
        }
        if !self.sql_sort_available(tab_id) {
            window.open_alert_dialog(cx, |dialog, _, _| {
                dialog
                    .title("Insert unavailable")
                    .child("A connected SQL table result is required to stage a row insert.")
            });
            return;
        }
        if self
            .workspace
            .runtime(tab.id)
            .is_some_and(|runtime| runtime.sql_apply_running)
        {
            window.open_alert_dialog(cx, |dialog, _, _| {
                dialog
                    .title("Insert unavailable")
                    .child("Wait for SQL Apply to finish.")
            });
            return;
        }
        if self
            .workspace
            .runtime(tab.id)
            .is_none_or(|runtime| runtime.structure_columns.is_empty())
        {
            return;
        }
        // The new row appears in the grid, under the current row, for the user to fill in.
        self.stage_empty_sql_insert(tab_id, cx);
    }

    pub(in crate::app) fn insert_editor_json(&self, tab_id: u64, request: &InsertRowRequest, columns: &[crate::catalog::CatalogColumn]) -> Option<String> {
        match self.tab_is_partiql(tab_id) {
            true => partiql_insert_json(request, columns),
            false => insert_request_json(request),
        }
    }

    pub(in crate::app) fn open_sql_clone_draft_editor(
        &mut self,
        tab_id: u64,
        request: InsertRowRequest,
        missing: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.workspace.tab(tab_id).cloned() else {
            return;
        };
        let columns = self.sql_insert_columns(tab_id);
        let Some(default_json) = self.insert_editor_json(tab_id, &request, &columns) else {
            return;
        };
        self.open_sql_insert_row_editor_with_default(
            tab,
            columns,
            default_json,
            Some(request),
            Some(missing),
            None,
            window,
            cx,
        );
    }

    /// Opens the staged insert number `index` (among the staged inserts) in the insert editor; saving
    /// replaces it.
    pub(in crate::app) fn open_staged_sql_insert_editor(
        &mut self,
        tab_id: u64,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.workspace.tab(tab_id).cloned() else {
            return;
        };
        let Some(runtime) = self.workspace.runtime(tab_id).filter(|runtime| !runtime.sql_apply_running) else {
            return;
        };
        let columns = self.sql_insert_columns(tab_id);
        let Some((shown, default_json)) = runtime.staged_inserts().nth(index).and_then(|request| Some((request.clone(), self.insert_editor_json(tab_id, request, &columns)?))) else {
            return;
        };
        self.open_sql_insert_row_editor_with_default(tab, columns, default_json, Some(shown), None, Some(index), window, cx);
    }

    pub(in crate::app) fn replace_staged_sql_insert(&mut self, tab_id: u64, index: usize, mut request: InsertRowRequest, cx: &mut Context<Self>) {
        self.leave_out_nulls(tab_id, &mut request);
        let Some(runtime) = self.workspace.runtime_mut(tab_id).filter(|runtime| !runtime.sql_apply_running) else {
            return;
        };
        if let Some(slot) = runtime
            .pending_sql_rows
            .iter_mut()
            .filter_map(|row| match row {
                crate::workspace::PendingSqlRow::Insert { request, .. } => Some(request),
                _ => None,
            })
            .nth(index)
        {
            *slot = request;
        }
        self.notify_tab(tab_id, cx);
    }

    #[allow(clippy::too_many_arguments)] // each parameter is one input of the editor; a parameter struct would only rename the list
    fn open_sql_insert_row_editor_with_default(
        &mut self,
        tab: Tab,
        columns: Vec<crate::catalog::CatalogColumn>,
        default_json: String,
        // The row the JSON was written from: the item a clone copies, or the staged insert being edited.
        shown: Option<InsertRowRequest>,
        // A clone: the keys its copy must be given.
        new_keys: Option<Vec<String>>,
        // The staged insert this editor replaces (its number among the staged inserts).
        replace: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .line_number(true)
                .default_value(default_json)
        });
        let root = cx.entity().downgrade();
        let tab_id = tab.id;
        let partiql = self.tab_is_partiql(tab_id);
        let schema = self.sql_row_schema(&tab);
        let error = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
        window.open_alert_dialog(cx, move |dialog, window, _| {
            let root = root.clone();
            let input = input.clone();
            let columns = columns.clone();
            let tab = tab.clone();
            let schema = schema.clone();
            let (shown, new_keys) = (shown.clone(), new_keys.clone());
            let error = error.clone();
            let message = error.borrow().clone();
            dialog
                .width((window.viewport_size().width - px(48.0)).min(px(640.0)))
                .title(if new_keys.is_some() {
                    format!("Clone as new row in {}", tab.collection)
                } else if replace.is_some() {
                    format!("Edit staged insert into {}", tab.collection)
                } else {
                    format!("Stage insert into {}", tab.collection)
                })
                .when_some(new_keys.as_ref(), |dialog, missing| {
                    dialog.child(format!("Enter a new primary key: {}", missing.join(", ")))
                })
                .child(
                    div()
                        .debug_selector(|| "document-editor".into())
                        .h(px(
                            (f32::from(window.viewport_size().height) - 260.0).clamp(160.0, 440.0)
                        ))
                        .child(Editor::new(&input).appearance(true).h_full()),
                )
                .when_some(message, |dialog, message| {
                    dialog.child(div().text_color(theme::danger()).child(message))
                })
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text("Stage Insert"),
                )
                .confirm()
                .on_ok(move |_, window, cx| {
                    let text = input.read(cx).value().to_string();
                    let empty = InsertRowRequest { database: tab.database.clone(), schema: schema.clone(), table: tab.collection.clone(), values: Vec::new(), types: Vec::new() };
                    let result = insert_from_draft(&text, partiql, &columns, empty, shown.as_ref(), new_keys.as_deref());
                    let request = match result {
                        Ok(request) => request,
                        Err(message) => {
                            *error.borrow_mut() = Some(message);
                            window.refresh();
                            return false;
                        }
                    };
                    let _ = root.update(cx, |this, cx| match replace {
                        Some(index) => this.replace_staged_sql_insert(tab_id, index, request, cx),
                        None => {
                            let after = this.current_grid_row(tab_id);
                            this.stage_sql_insert(request, tab_id, after, cx)
                        }
                    });
                    true
                })
        });
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn open_mongo_insert_row_editor(
        &mut self,
        tab: Tab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_mongo_insert_row_editor_with_default(tab, "{}".into(), window, cx);
    }

    pub(in crate::app) fn open_mongo_duplicate_row_editor(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.workspace.tab(tab_id).cloned() else {
            return;
        };
        let Some(row) = self
            .view(tab_id)
            .grid_ui
            .selection
            .borrow()
            .range
            .map(|range| range.normalized().start.row)
        else {
            return;
        };
        let Ok(row_fields) = self.mongo_row_fields(tab.id, row) else {
            return;
        };
        let Some(default_value) = super::mongo::mongo_duplicate_text(&row_fields.fields) else {
            return;
        };
        self.open_mongo_insert_row_editor_with_default(tab, default_value, window, cx);
    }

    fn open_mongo_insert_row_editor_with_default(
        &mut self,
        tab: Tab,
        default_value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .line_number(true)
                .default_value(default_value)
        });
        let root = cx.entity().downgrade();
        let validation_error = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
        window.open_alert_dialog(cx, move |dialog, window, _| {
            let root = root.clone();
            let input = input.clone();
            let tab = tab.clone();
            let error = validation_error.clone();
            let message = error.borrow().clone();
            dialog
                .width((window.viewport_size().width - px(48.0)).min(px(640.0)))
                .title(format!("Insert into {}", tab.collection))
                .child(
                    div()
                        .debug_selector(|| "document-editor".into())
                        .h(px(
                            (f32::from(window.viewport_size().height) - 260.0).clamp(160.0, 440.0)
                        ))
                        .child(Editor::new(&input).appearance(true).h_full()),
                )
                .when_some(message, |this, message| {
                    this.child(
                        div()
                            .debug_selector(|| "document-editor-error".into())
                            .text_size(px(12.0))
                            .text_color(theme::danger())
                            .child(message),
                    )
                })
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text("Insert"),
                )
                .confirm()
                .on_ok(move |_, window, cx| {
                    // Shell syntax or Extended JSON; a plain number is typed like
                    // mongosh types it, and `Long('5')` / `ISODate('…')` / `{"$numberLong": "5"}`
                    // give a value its type. The request carries canonical
                    // Extended JSON, so no value changes type on the way.
                    let payload = match engine_mongo_script::shell_value::parse_document(
                        input.read(cx).value().as_ref(),
                        engine_mongo_script::shell_value::NumberTyping::Mongosh,
                    ) {
                        Ok(document) => bson::Bson::Document(document).into_canonical_extjson(),
                        Err(parse_error) => {
                            *error.borrow_mut() =
                                Some(format!("Enter a document {{ … }}: {parse_error}"));
                            window.refresh();
                            return false;
                        }
                    };
                    let document = payload.clone();
                    let request = MutationRequest {
                        operation_id: crate::mongo_result::STAGED_OPERATION_ID,
                        kind: "insert".into(),
                        database: Some(tab.database.clone()),
                        object: Some(tab.collection.clone()),
                        identity: serde_json::json!({}),
                        payload,
                    };
                    let _ = root.update(cx, |this, cx| {
                        this.stage_mongo_mutation(
                            tab.id,
                            PendingMongoMutation::Insert { request, document },
                            cx,
                        );
                    });
                    true
                })
        });
        cx.notify();
    }
}

/// The label of a delete of `rows` rows: with their number when there are several.
pub(in crate::app) fn delete_rows_label(rows: usize) -> gpui::SharedString {
    match rows {
        0 | 1 => t!("grid.delete_row").into(),
        count => t!("grid.delete_rows", count = count).into(),
    }
}
