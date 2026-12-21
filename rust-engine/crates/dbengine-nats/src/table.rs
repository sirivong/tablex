//! A small row-wise builder for the pages of this driver: every page is a few hundred rows of
//! text, integers, instants and flags, so the cost of building them row by row is nothing next to
//! the round trip that produced them.

use arrow_array::builder::{BooleanBuilder, Int64Builder, StringBuilder, TimestampMicrosecondBuilder};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use engine_driver_kit::{batch_with_row_count, BackendError};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Int,
    /// Unix microseconds, UTC.
    Time,
    Bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Cell {
    Null,
    Text(String),
    Int(i64),
    Time(i64),
    Bool(bool),
}

impl From<&str> for Cell {
    fn from(value: &str) -> Self {
        Cell::Text(value.to_owned())
    }
}
impl From<String> for Cell {
    fn from(value: String) -> Self {
        Cell::Text(value)
    }
}
impl From<i64> for Cell {
    fn from(value: i64) -> Self {
        Cell::Int(value)
    }
}
impl From<u64> for Cell {
    fn from(value: u64) -> Self {
        Cell::Int(i64::try_from(value).unwrap_or(i64::MAX))
    }
}
impl From<usize> for Cell {
    fn from(value: usize) -> Self {
        Cell::Int(i64::try_from(value).unwrap_or(i64::MAX))
    }
}
impl From<bool> for Cell {
    fn from(value: bool) -> Self {
        Cell::Bool(value)
    }
}
impl<T: Into<Cell>> From<Option<T>> for Cell {
    fn from(value: Option<T>) -> Self {
        value.map_or(Cell::Null, Into::into)
    }
}

pub(crate) struct Table {
    columns: Vec<(&'static str, Kind)>,
    rows: Vec<Vec<Cell>>,
}

impl Table {
    pub(crate) fn new(columns: &[(&'static str, Kind)]) -> Self {
        Self { columns: columns.to_vec(), rows: Vec::new() }
    }

    pub(crate) fn push(&mut self, row: Vec<Cell>) {
        debug_assert_eq!(row.len(), self.columns.len());
        self.rows.push(row);
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn finish(self) -> Result<RecordBatch, BackendError> {
        let fields: Vec<Field> = self
            .columns
            .iter()
            .map(|(name, kind)| {
                Field::new(
                    *name,
                    match kind {
                        Kind::Text => DataType::Utf8,
                        Kind::Int => DataType::Int64,
                        Kind::Time => DataType::Timestamp(TimeUnit::Microsecond, None),
                        Kind::Bool => DataType::Boolean,
                    },
                    true,
                )
            })
            .collect();
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(self.columns.len());
        for (index, (_, kind)) in self.columns.iter().enumerate() {
            let cell = |row: &Vec<Cell>| row.get(index).cloned().unwrap_or(Cell::Null);
            arrays.push(match kind {
                Kind::Text => {
                    let mut builder = StringBuilder::new();
                    for row in &self.rows {
                        match cell(row) {
                            Cell::Text(text) => builder.append_value(text),
                            _ => builder.append_null(),
                        }
                    }
                    Arc::new(builder.finish())
                }
                Kind::Int => {
                    let mut builder = Int64Builder::new();
                    for row in &self.rows {
                        match cell(row) {
                            Cell::Int(value) => builder.append_value(value),
                            _ => builder.append_null(),
                        }
                    }
                    Arc::new(builder.finish())
                }
                Kind::Time => {
                    let mut builder = TimestampMicrosecondBuilder::new();
                    for row in &self.rows {
                        match cell(row) {
                            Cell::Time(value) => builder.append_value(value),
                            _ => builder.append_null(),
                        }
                    }
                    Arc::new(builder.finish())
                }
                Kind::Bool => {
                    let mut builder = BooleanBuilder::new();
                    for row in &self.rows {
                        match cell(row) {
                            Cell::Bool(value) => builder.append_value(value),
                            _ => builder.append_null(),
                        }
                    }
                    Arc::new(builder.finish())
                }
            });
        }
        batch_with_row_count(Arc::new(Schema::new(fields)), arrays, self.rows.len())
    }
}

/// The label of a column type shown in the grid header.
pub(crate) fn type_label(data_type: &DataType) -> String {
    match data_type {
        DataType::Utf8 => "text",
        DataType::Int64 => "integer",
        DataType::Timestamp(..) => "timestamp (utc)",
        DataType::Boolean => "boolean",
        _ => "unknown",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::cast::AsArray;
    use arrow_array::types::{Int64Type, TimestampMicrosecondType};

    #[test]
    fn builds_typed_columns_with_nulls() {
        let mut table = Table::new(&[("a", Kind::Text), ("b", Kind::Int), ("c", Kind::Time), ("d", Kind::Bool)]);
        table.push(vec!["x".into(), 7i64.into(), Cell::Time(1_500_000), true.into()]);
        table.push(vec![Cell::Null, Cell::Null, Cell::Null, Cell::Null]);
        assert_eq!(table.len(), 2);
        let batch = table.finish().unwrap();
        assert_eq!(batch.num_rows(), 2);
        assert_eq!(batch.column(0).as_string::<i32>().value(0), "x");
        assert_eq!(batch.column(1).as_primitive::<Int64Type>().value(0), 7);
        assert_eq!(batch.column(2).as_primitive::<TimestampMicrosecondType>().value(0), 1_500_000);
        assert!(batch.column(3).as_boolean().value(0));
        assert!(batch.column(0).is_null(1) && batch.column(3).is_null(1));
    }

    #[test]
    fn an_empty_table_is_a_batch_with_columns_and_no_rows() {
        let batch = Table::new(&[("a", Kind::Text)]).finish().unwrap();
        assert_eq!((batch.num_rows(), batch.num_columns()), (0, 1));
    }
}
