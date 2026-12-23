//! Items as an Arrow page. Columns are the union of the page's attributes, the keys first.
//!
//! A cell of an attribute an item does not have is NULL in the array, and the column says which those
//! are (`tablex.missing`): missing is not the `NULL` type. A map or a list that holds a set or binary cannot be edited as
//! text, and the column says which rows those are (`tablex.read_only`). The first column says how the page was read
//! (`tablex.read`) and where to go on (`tablex.next_token`).

use crate::value::{column_label, nests_typed, parts, text, Item, Tag};
use arrow_array::builder::{BinaryBuilder, BooleanBuilder, StringBuilder};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use base64::Engine as _;
use engine_driver_kit::api::{PageColumn, MISSING_CELLS_METADATA, READ_ONLY_CELLS_METADATA};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

/// The rows of `items` that are `marked`, as the bitmap of `MISSING_CELLS_METADATA`; `None` when none is.
fn bitmap(items: &[Item], marked: impl Fn(&Item) -> bool) -> Option<String> {
    let mut bits = Vec::new();
    for (row, item) in items.iter().enumerate() {
        if marked(item) {
            bits.resize(items.len().div_ceil(8), 0_u8);
            bits[row / 8] |= 1 << (row % 8);
        }
    }
    (!bits.is_empty()).then(|| {
        bits.iter().fold(String::with_capacity(bits.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
    })
}

/// The cells are built from values of the column's own type only: a NULL (`{"NULL": true}`) is none.
fn array(label: &str, items: &[Item], name: &str) -> ArrayRef {
    let values = items.iter().map(|item| item.get(name));
    match label {
        "boolean" => {
            let mut builder = BooleanBuilder::with_capacity(items.len());
            for value in values {
                builder.append_option(value.and_then(parts).filter(|(tag, _)| *tag == Tag::Bool).and_then(|(_, content)| content.as_bool()));
            }
            Arc::new(builder.finish())
        }
        "binary" => {
            let mut builder = BinaryBuilder::new();
            for value in values {
                let bytes = value
                    .and_then(parts)
                    .filter(|(tag, _)| *tag == Tag::B)
                    .and_then(|(_, content)| content.as_str())
                    .and_then(|base64| base64::engine::general_purpose::STANDARD.decode(base64).ok());
                builder.append_option(bytes);
            }
            Arc::new(builder.finish())
        }
        _ => {
            let mut builder = StringBuilder::new();
            for value in values {
                builder.append_option(value.and_then(text));
            }
            Arc::new(builder.finish())
        }
    }
}

/// The page of `items` with the columns `names`; `declared` labels a column no item has a value of,
/// `metadata` goes on the first column.
pub(crate) fn build(
    items: &[Item],
    names: &[String],
    declared: impl Fn(&str) -> Option<&'static str>,
    mut metadata: HashMap<String, String>,
) -> Result<(RecordBatch, Vec<PageColumn>), String> {
    let mut fields = Vec::with_capacity(names.len());
    let mut arrays = Vec::with_capacity(names.len());
    let mut columns = Vec::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        let label = column_label(items.iter().filter_map(|item| item.get(name)))
            .or_else(|| declared(name))
            .unwrap_or("null");
        let array = array(label, items, name);
        let mut own = std::mem::take(&mut metadata);
        if let Some(rows) = bitmap(items, |item| !item.contains_key(name)) {
            own.insert(MISSING_CELLS_METADATA.to_owned(), rows);
        }
        // Only a column that holds maps or lists can have such a cell: no other is looked through.
        if matches!(label, "map" | "list" | "mixed") {
            if let Some(rows) = bitmap(items, |item| item.get(name).is_some_and(nests_typed)) {
                own.insert(READ_ONLY_CELLS_METADATA.to_owned(), rows);
            }
        }
        fields.push(Field::new(name, array.data_type().clone(), true).with_metadata(own));
        columns.push(PageColumn {
            id: index.to_string(),
            name: name.clone(),
            data_type: label.to_owned(),
            nullable: true,
        });
        arrays.push(array);
    }
    debug_assert!(arrays.iter().all(|array| array.data_type() != &DataType::Null));
    let batch = engine_driver_kit::batch_with_row_count(Arc::new(Schema::new(fields)), arrays, items.len())
        .map_err(|error| error.message)?;
    Ok((batch, columns))
}

/// The attribute values that make the key of `item`.
pub(crate) fn key_of(item: &Item, names: &[String]) -> Value {
    Value::Object(
        names
            .iter()
            .filter_map(|name| Some((name.clone(), item.get(name)?.clone())))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{Array, BinaryArray, BooleanArray, StringArray};
    use serde_json::json;

    fn items(value: Value) -> Vec<Item> {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_missing_attribute_is_told_from_a_null_one() {
        let items = items(json!([
            {"pk": {"S": "a"}, "note": {"NULL": true}, "ok": {"BOOL": true}, "raw": {"B": "Cv8="}},
            {"pk": {"S": "b"}},
            {"pk": {"S": "c"}, "note": {"S": "NULL"}, "ok": {"BOOL": false}, "mixed": {"N": "1"}},
            {"pk": {"S": "d"}, "ok": {"NULL": true}, "mixed": {"M": {"a": {"N": "1"}}}}
        ]));
        let names = ["pk", "note", "ok", "raw", "mixed"].map(String::from);
        let info = HashMap::from([("tablex.read".to_owned(), "x".to_owned())]);
        let (batch, columns) = build(&items, &names, |_| None, info).unwrap();
        let labels: Vec<_> = columns.iter().map(|column| column.data_type.as_str()).collect();
        assert_eq!(labels, ["string", "string", "boolean", "binary", "mixed"]);
        let schema = batch.schema();
        let missing = |at: usize| schema.field(at).metadata().get(MISSING_CELLS_METADATA).cloned();
        assert_eq!(missing(0), None);
        assert_eq!(schema.field(0).metadata()["tablex.read"], "x");
        // Rows 1 and 3 lack `note`; row 0 has the NULL type, row 2 the text "NULL".
        assert_eq!(missing(1).as_deref(), Some("0a"));
        let note = batch.column(1).as_any().downcast_ref::<StringArray>().unwrap();
        assert!(note.is_null(0) && note.is_null(1) && note.value(2) == "NULL");
        let flags = batch.column(2).as_any().downcast_ref::<BooleanArray>().unwrap();
        // A NULL in a boolean column is NULL, not true.
        assert!(flags.value(0) && !flags.value(2) && flags.is_null(1) && flags.is_null(3));
        assert_eq!(batch.column(3).as_any().downcast_ref::<BinaryArray>().unwrap().value(0), [0x0a, 0xff]);
        let mixed = batch.column(4).as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!((mixed.value(2), mixed.value(3)), ("1", r#"{"a":1}"#));
    }

    #[test]
    fn a_map_or_list_that_holds_a_set_or_binary_is_marked_read_only() {
        let items = items(json!([
            {"m": {"M": {"a": {"N": "1"}}}, "l": {"L": [{"S": "x"}]}, "v": {"S": "text"}, "s": {"SS": ["a"]}},
            {"m": {"M": {"a": {"M": {"b": {"L": [{"SS": ["x"]}]}}}}}, "l": {"L": [{"N": "1"}]}, "v": {"L": [{"B": "Cv8="}]}},
            {"l": {"L": [{"M": {"raw": {"B": "Cv8="}}}]}, "v": {"M": {}}},
            {"m": {"M": {"ns": {"NS": ["1"]}}}, "l": {"NULL": true}, "v": {"M": {"bs": {"BS": ["Cv8="]}}}}
        ]));
        let names = ["m", "l", "v", "s"].map(String::from);
        let (batch, columns) = build(&items, &names, |_| None, HashMap::new()).unwrap();
        assert_eq!(columns[2].data_type, "mixed");
        let schema = batch.schema();
        let marked = |at: usize| schema.field(at).metadata().get(READ_ONLY_CELLS_METADATA).cloned();
        // Rows 1 and 3; row 2; rows 1 and 3. A set itself is edited as a set.
        assert_eq!([marked(0), marked(1), marked(2), marked(3)].map(|bits| bits.unwrap_or_default()), ["0a", "04", "0a", ""]);
        // Nothing is said of a column with no such cell.
        let plain = build(&items[..1], &names, |_| None, HashMap::new()).unwrap().0;
        assert!(plain.schema().fields().iter().all(|field| !field.metadata().contains_key(READ_ONLY_CELLS_METADATA)));
    }

    #[test]
    fn an_empty_page_keeps_its_declared_columns() {
        let (batch, columns) = build(&[], &["id".to_owned()], |_| Some("decimal"), HashMap::new()).unwrap();
        assert_eq!((batch.num_rows(), columns[0].data_type.as_str()), (0, "decimal"));
        assert_eq!(key_of(&items(json!([{"a": {"S": "1"}, "b": {"S": "2"}}]))[0], &["b".to_owned()]), json!({"b": {"S": "2"}}));
    }
}
