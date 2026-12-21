//! A result as the commands build it (typed cells in rows) and its Arrow batch.

use arrow_array::builder::{BooleanBuilder, Int32Builder, Int64Builder, StringBuilder, TimestampMillisecondBuilder};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{Field, Schema};
use engine_driver_kit::api::PageColumn;
use engine_driver_kit::{batch_with_row_count, BackendError};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ty {
    Int,
    Long,
    Text,
    Bool,
    /// Milliseconds since the epoch, UTC.
    Time,
}

impl Ty {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Int => "int",
            Self::Long => "bigint",
            Self::Text => "text",
            Self::Bool => "boolean",
            Self::Time => "timestamp",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cell {
    Null,
    Int(i64),
    Text(String),
    Bool(bool),
}

impl Cell {
    pub(crate) fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub(crate) fn opt_text(text: Option<impl Into<String>>) -> Self {
        text.map_or(Self::Null, |text| Self::Text(text.into()))
    }
}

pub(crate) struct Table {
    pub columns: Vec<(&'static str, Ty)>,
    pub rows: Vec<Vec<Cell>>,
}

impl Table {
    pub(crate) fn new(columns: &[(&'static str, Ty)]) -> Self {
        Self { columns: columns.to_vec(), rows: Vec::new() }
    }

    /// A one-column table of what a command did.
    pub(crate) fn result(lines: impl IntoIterator<Item = String>) -> Self {
        Self { columns: vec![("result", Ty::Text)], rows: lines.into_iter().map(|line| vec![Cell::Text(line)]).collect() }
    }

    /// `(property, value)` rows.
    pub(crate) fn properties(rows: impl IntoIterator<Item = (&'static str, String)>) -> Self {
        Self {
            columns: vec![("property", Ty::Text), ("value", Ty::Text)],
            rows: rows.into_iter().map(|(name, value)| vec![Cell::text(name), Cell::Text(value)]).collect(),
        }
    }

    pub(crate) fn page_columns(&self) -> Vec<PageColumn> {
        self.columns
            .iter()
            .enumerate()
            .map(|(index, (name, ty))| PageColumn {
                id: index.to_string(),
                name: (*name).to_owned(),
                data_type: ty.label().to_owned(),
                nullable: true,
            })
            .collect()
    }

    pub(crate) fn batch(&self) -> Result<RecordBatch, BackendError> {
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(self.columns.len());
        for (index, (_, ty)) in self.columns.iter().enumerate() {
            let cells = self.rows.iter().map(|row| row.get(index).unwrap_or(&Cell::Null));
            arrays.push(match ty {
                Ty::Int => {
                    let mut builder = Int32Builder::with_capacity(self.rows.len());
                    for cell in cells {
                        match cell {
                            Cell::Int(value) => builder.append_value(*value as i32),
                            _ => builder.append_null(),
                        }
                    }
                    Arc::new(builder.finish())
                }
                Ty::Long => {
                    let mut builder = Int64Builder::with_capacity(self.rows.len());
                    for cell in cells {
                        match cell {
                            Cell::Int(value) => builder.append_value(*value),
                            _ => builder.append_null(),
                        }
                    }
                    Arc::new(builder.finish())
                }
                Ty::Time => {
                    let mut builder = TimestampMillisecondBuilder::with_capacity(self.rows.len());
                    for cell in cells {
                        match cell {
                            Cell::Int(value) => builder.append_value(*value),
                            _ => builder.append_null(),
                        }
                    }
                    Arc::new(builder.finish())
                }
                Ty::Bool => {
                    let mut builder = BooleanBuilder::with_capacity(self.rows.len());
                    for cell in cells {
                        match cell {
                            Cell::Bool(value) => builder.append_value(*value),
                            _ => builder.append_null(),
                        }
                    }
                    Arc::new(builder.finish())
                }
                Ty::Text => {
                    let mut builder = StringBuilder::with_capacity(self.rows.len(), 0);
                    for cell in cells {
                        match cell {
                            Cell::Text(value) => builder.append_value(value),
                            Cell::Int(value) => builder.append_value(value.to_string()),
                            Cell::Bool(value) => builder.append_value(value.to_string()),
                            Cell::Null => builder.append_null(),
                        }
                    }
                    Arc::new(builder.finish())
                }
            });
        }
        let fields: Vec<Field> = self
            .columns
            .iter()
            .zip(&arrays)
            .map(|((name, _), array)| Field::new(*name, array.data_type().clone(), true))
            .collect();
        batch_with_row_count(Arc::new(Schema::new(fields)), arrays, self.rows.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::Array;

    #[test]
    fn cells_become_typed_columns_and_nulls() {
        let mut table = Table::new(&[("partition", Ty::Int), ("offset", Ty::Long), ("timestamp", Ty::Time), ("key", Ty::Text), ("ok", Ty::Bool)]);
        table.rows.push(vec![Cell::Int(2), Cell::Int(1 << 40), Cell::Int(1_700_000_000_123), Cell::text("k"), Cell::Bool(true)]);
        table.rows.push(vec![Cell::Int(0), Cell::Int(5), Cell::Null]);
        let batch = table.batch().unwrap();
        assert_eq!((batch.num_rows(), batch.num_columns()), (2, 5));
        assert_eq!(batch.column(1).data_type(), &arrow_schema::DataType::Int64);
        assert!(matches!(batch.column(2).data_type(), arrow_schema::DataType::Timestamp(arrow_schema::TimeUnit::Millisecond, None)));
        assert_eq!(batch.column(2).null_count(), 1);
        assert_eq!(batch.column(3).null_count(), 1);
        let labels: Vec<_> = table.page_columns().iter().map(|column| column.data_type.clone()).collect();
        assert_eq!(labels, ["int", "bigint", "timestamp", "text", "boolean"]);
    }

    #[test]
    fn an_empty_table_still_has_its_columns() {
        let table = Table::new(&[("a", Ty::Text)]);
        let batch = table.batch().unwrap();
        assert_eq!((batch.num_rows(), batch.num_columns()), (0, 1));
    }
}
