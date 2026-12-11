//! What a widget's view asks of its answer: the chart spec of a line, bar, area or pie (the same [`ChartSpec`] the Chart of a
//! result takes, so the same `chart_data::prepare` and the same drawing serve both), the text of a number, the cells of a table.
//! Columns are named in the file and found by name in the answer, so a widget survives a reordered `SELECT`.

use crate::chart_data::{Aggregation, ChartColumn, ChartKind, ChartSource, ChartSpec, ColumnClass};
use crate::grid_arrow::{ArrowCellReader, BinaryDisplay};
use arrow_array::RecordBatch;
use engine_connect::dashboard::{Columns, View, Widget};

/// Rows looked at to decide whether the category repeats (Sum instead of None by default), as the result chart does.
const REPEAT_SAMPLE_ROWS: usize = 2_000;

/// The aggregation a file names; `None` when it names none this version knows.
pub fn aggregation(name: &str) -> Option<Aggregation> {
    match name {
        "none" => Some(Aggregation::None),
        "count" => Some(Aggregation::Count),
        "sum" => Some(Aggregation::Sum),
        "avg" => Some(Aggregation::Avg),
        "min" => Some(Aggregation::Min),
        "max" => Some(Aggregation::Max),
        _ => None,
    }
}

/// The name a file keeps an aggregation under.
pub fn aggregation_name(aggregation: Aggregation) -> &'static str {
    match aggregation {
        Aggregation::None => "none",
        Aggregation::Count => "count",
        Aggregation::Sum => "sum",
        Aggregation::Avg => "avg",
        Aggregation::Min => "min",
        Aggregation::Max => "max",
    }
}

/// The index of the column called `name`: an exact match, else the first that differs by case only.
pub fn column_index(columns: &[ChartColumn], name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    columns.iter().position(|column| column.name == name).or_else(|| columns.iter().position(|column| column.name.eq_ignore_ascii_case(name)))
}

/// The chart a line, bar, area or pie widget draws from `source`; `None` for a number or a table. What the widget does not name
/// is what the Chart of a result would pick (the first text or date column for X, the first number for the value).
pub fn chart_spec(widget: &Widget, source: &ChartSource) -> Option<ChartSpec> {
    let kind = match widget.view_kind() {
        View::Line => ChartKind::Line,
        View::Bar => ChartKind::Bar,
        View::Area => ChartKind::Area,
        View::Pie => ChartKind::Pie,
        View::Number | View::Table => return None,
    };
    let columns = source.columns();
    let mut spec = ChartSpec::defaults(columns, |x| source.repeats_within(x, REPEAT_SAMPLE_ROWS));
    spec.kind = kind;
    let named = &widget.columns;
    if let Some(x) = column_index(columns, &named.x) {
        spec.x = x;
    }
    let values: Vec<usize> = named.y.iter().filter_map(|name| column_index(columns, name)).collect();
    if !values.is_empty() {
        spec.values = values;
    }
    if let Some(aggregation) = aggregation(&named.aggregate) {
        spec.aggregation = aggregation;
    }
    if kind.groups_series() {
        spec.series_by = column_index(columns, &named.group);
    }
    Some(spec)
}

/// The text of a number widget: the first row of the column it names, else of the first numeric column, else of the first. `None`
/// when the answer has no rows or the cell is NULL.
pub fn number_text(batches: &[std::sync::Arc<RecordBatch>], columns: &[ChartColumn], named: &Columns) -> Option<String> {
    let batch = batches.iter().find(|batch| batch.num_rows() > 0)?;
    let index = column_index(columns, &named.value)
        .or_else(|| columns.iter().position(|column| column.class == ColumnClass::Numeric))
        .or(if columns.is_empty() { None } else { Some(0) })?;
    let reader = ArrowCellReader::new(batch.column(index).as_ref(), BinaryDisplay::ByteString);
    if reader.is_null(0) {
        return None;
    }
    let mut buffer = String::new();
    Some(reader.text(0, &mut buffer).to_owned())
}

/// The first `limit` rows as text, for the export of a table widget.
pub fn table_cells(batches: &[std::sync::Arc<RecordBatch>], limit: usize) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut buffer = String::new();
    for batch in batches {
        let readers: Vec<ArrowCellReader<'_>> = batch.columns().iter().map(|column| ArrowCellReader::new(column.as_ref(), BinaryDisplay::ByteString)).collect();
        for row in 0..batch.num_rows() {
            if rows.len() >= limit {
                return rows;
            }
            rows.push(readers.iter().map(|reader| if reader.is_null(row) { String::new() } else { reader.text(row, &mut buffer).to_owned() }).collect());
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{ArrayRef, Float64Array, Int64Array, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use std::sync::Arc;

    fn batch() -> Arc<RecordBatch> {
        let schema = Schema::new(vec![Field::new("day", DataType::Utf8, false), Field::new("Orders", DataType::Int64, true), Field::new("avg", DataType::Float64, true), Field::new("region", DataType::Utf8, true)]);
        let columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(vec!["mon", "tue", "mon", "tue"])),
            Arc::new(Int64Array::from(vec![Some(3), Some(5), None, Some(7)])),
            Arc::new(Float64Array::from(vec![1.5, 2.5, 3.5, 4.5])),
            Arc::new(StringArray::from(vec!["EU", "EU", "US", "US"])),
        ];
        Arc::new(RecordBatch::try_new(Arc::new(schema), columns).unwrap())
    }

    fn widget(view: &str, configure: impl FnOnce(&mut Columns)) -> Widget {
        let mut widget = Widget::new("w");
        widget.view = view.into();
        configure(&mut widget.columns);
        widget
    }

    #[test]
    fn the_named_columns_are_found_by_name_whatever_their_order_or_case() {
        let source = ChartSource::new(&[batch()]);
        let spec = chart_spec(&widget("bar", |c| {
            c.x = "day".into();
            c.y = vec!["orders".into(), "avg".into()];
            c.group = "region".into();
            c.aggregate = "sum".into();
        }), &source)
        .unwrap();
        assert_eq!((spec.kind, spec.x, spec.values.clone(), spec.aggregation, spec.series_by), (ChartKind::Bar, 0, vec![1, 2], Aggregation::Sum, Some(3)));
        // A name that is not in the answer is ignored: the Chart's own choice stands.
        let spec = chart_spec(&widget("line", |c| {
            c.x = "gone".into();
            c.y = vec!["gone".into()];
        }), &source)
        .unwrap();
        assert_eq!((spec.kind, spec.x, spec.values), (ChartKind::Line, 0, vec![1]));
        // A pie has no series split.
        assert_eq!(chart_spec(&widget("pie", |c| c.group = "region".into()), &source).unwrap().series_by, None);
        assert!(chart_spec(&widget("number", |_| {}), &source).is_none() && chart_spec(&widget("table", |_| {}), &source).is_none());
    }

    #[test]
    fn a_number_is_the_first_row_of_its_column_and_a_null_is_nothing() {
        let batches = [batch()];
        let source = ChartSource::new(&batches);
        assert_eq!(number_text(&batches, source.columns(), &Columns { value: "avg".into(), ..Columns::default() }).as_deref(), Some("1.5"));
        // Unnamed: the first numeric column.
        assert_eq!(number_text(&batches, source.columns(), &Columns::default()).as_deref(), Some("3"));
        assert_eq!(number_text(&[], source.columns(), &Columns::default()), None);
        let null_first = Arc::new(RecordBatch::try_new(Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, true)])), vec![Arc::new(Int64Array::from(vec![None::<i64>])) as ArrayRef]).unwrap());
        let source = ChartSource::new(std::slice::from_ref(&null_first));
        assert_eq!(number_text(&[null_first], source.columns(), &Columns::default()), None);
    }

    #[test]
    fn table_cells_are_text_and_bounded() {
        let rows = table_cells(&[batch(), batch()], 5);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], ["mon", "3", "1.5", "EU"]);
        assert_eq!(rows[2][1], "", "NULL is empty");
        assert_eq!(aggregation("avg"), Some(Aggregation::Avg));
        assert_eq!(aggregation("median"), None);
        for every in Aggregation::ALL {
            assert_eq!(aggregation(aggregation_name(every)), Some(every));
        }
    }
}
