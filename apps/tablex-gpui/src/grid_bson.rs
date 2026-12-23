use crate::grid::{
    CellPosition, CellState, GridSearchScan, GridSearchStatus, GridSource, PreviewCache,
};
use arrow_array::builder::{Float64Builder, StringBuilder, TimestampMicrosecondBuilder};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use engine_mongo_script::shell_value;
use bson::raw::{RawBsonRef, RawDocument};
use engine_driver_api::PageColumn;
use engine_driver_host::PageLease;
use gpui::SharedString;
use std::collections::HashMap;
use std::fmt::{self, Write as _};
use crate::time_zone::TimeColumns;
use std::sync::{Arc, Mutex, RwLock};

const MAX_PREVIEW_BYTES: usize = 2048;

/// A document / array cell stops writing members once its preview is this long
/// (bytes), and nests at most [`DOCUMENT_PREVIEW_DEPTH`] levels, so the cost per
/// visible cell is bounded whatever the document's size.
const DOCUMENT_PREVIEW_BYTES: usize = 160;
const DOCUMENT_PREVIEW_DEPTH: usize = 2;
/// A string inside a document preview is cut after this many characters.
const DOCUMENT_PREVIEW_STRING_CHARS: usize = 48;

/// What a document without the column's field shows. mongosh leaves such a
/// field out, so the cell is a dim dash: unlike `NULL` (a present null, drawn
/// with the configured NULL text) and unlike the text `NULL` (a string).
pub const MISSING_TEXT: &str = "\u{2014}";

/// Binary payloads up to this size are written out in a cell; larger ones show
/// their size only (the detail pane has the whole value).
const MAX_INLINE_BINARY_BYTES: usize = 64;

#[derive(Clone)]
pub struct BsonGridSource {
    page: PageLease,
    columns: Vec<PageColumn>,
    row_count: usize,
    previews: Arc<Mutex<PreviewCache>>,
    /// How the date columns are shown (see [`GridSource::set_time_columns`]).
    time: Arc<RwLock<Option<Arc<TimeColumns>>>>,
}

impl fmt::Debug for BsonGridSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BsonGridSource")
            .field("generation", &self.page.generation())
            .field("row_count", &self.row_count)
            .field("column_count", &self.columns.len())
            .finish()
    }
}

impl BsonGridSource {
    pub fn new(page: PageLease, columns: Vec<PageColumn>, row_count: u64) -> Self {
        Self {
            page,
            columns,
            row_count: row_count as usize,
            previews: Arc::new(Mutex::new(PreviewCache::default())),
            time: Arc::default(),
        }
    }

    #[cfg(test)]
    pub fn page(&self) -> &PageLease {
        &self.page
    }

    fn raw_slice(&self, row: usize) -> Option<engine_driver_host::PageSlice> {
        self.page.indexed_slice(row as u64).ok()
    }

    /// `None`: the document has no such field.
    fn render_cell(&self, position: CellPosition) -> Option<String> {
        let column = self.columns.get(position.column)?;
        let slice = self.raw_slice(position.row)?;
        let document = RawDocument::from_bytes(slice.as_bytes()).ok()?;
        let value = document.get(&column.name).ok().flatten()?;
        // A column of dates (instants) reads in the zone and pattern of the settings.
        if let RawBsonRef::DateTime(date) = value {
            let time = self.time.read().ok().and_then(|slot| slot.clone());
            if let Some(resolved) = time.as_deref().and_then(|columns| columns.get(position.column)) {
                if let Some(text) = shell_value::iso_date_text(date.timestamp_millis()).and_then(|iso| resolved.display(&iso)) {
                    return Some(text);
                }
            }
        }
        // A column of one BSON type needs no marker on each value (the header
        // names the type); in a mixed one an Int64 must not read as an Int32,
        // an ObjectId or a Date as a string.
        Some(raw_value_preview(
            value,
            matches!(column.data_type.as_str(), "mixed" | "number"),
        ))
    }
}

/// One column of [`BsonGridSource::to_record_batch`], by the column's BSON type name.
enum ChartColumnBuilder {
    Number(Float64Builder),
    Time(TimestampMicrosecondBuilder),
    Text(StringBuilder),
}

impl ChartColumnBuilder {
    fn new(data_type: &str, rows: usize) -> Self {
        match data_type {
            "int32" | "int64" | "double" | "decimal128" | "number" => Self::Number(Float64Builder::with_capacity(rows)),
            "date_time" => Self::Time(TimestampMicrosecondBuilder::with_capacity(rows)),
            _ => Self::Text(StringBuilder::with_capacity(rows, rows * 8)),
        }
    }

    /// A value the column cannot hold (a string in a number column, a number in a date column) is
    /// NULL, and so is a number that is not finite (a NaN or an Infinity, as a Decimal128 or a
    /// double): it would break the chart's scales.
    fn push(&mut self, value: RawBsonRef<'_>, scratch: &mut String) {
        match self {
            Self::Number(builder) => builder.append_option(
                match value {
                    RawBsonRef::Int32(value) => Some(f64::from(value)),
                    RawBsonRef::Int64(value) => Some(value as f64),
                    RawBsonRef::Double(value) => Some(value),
                    RawBsonRef::Decimal128(value) => {
                        scratch.clear();
                        let _ = write!(scratch, "{value}");
                        scratch.parse::<f64>().ok()
                    }
                    _ => None,
                }
                .filter(|number| number.is_finite()),
            ),
            Self::Time(builder) => builder.append_option(match value {
                RawBsonRef::DateTime(value) => value.timestamp_millis().checked_mul(1000),
                _ => None,
            }),
            Self::Text(builder) => match value {
                RawBsonRef::Null => builder.append_null(),
                RawBsonRef::String(text) => builder.append_value(text),
                other => {
                    scratch.clear();
                    let _ = other.write_display(scratch);
                    builder.append_value(scratch.as_str());
                }
            },
        }
    }

    fn push_missing(&mut self) {
        match self {
            Self::Number(builder) => builder.append_null(),
            Self::Time(builder) => builder.append_null(),
            Self::Text(builder) => builder.append_null(),
        }
    }

    fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Number(builder) => Arc::new(builder.finish()),
            Self::Time(builder) => Arc::new(builder.finish()),
            Self::Text(builder) => Arc::new(builder.finish()),
        }
    }
}

impl BsonGridSource {
    /// The page as one Arrow batch for the chart: a column per grid column, numbers as Float64,
    /// dates as timestamps, everything else as its display text; a missing field or a BSON null is
    /// NULL. Each document is walked once (not once per column) and each value is copied once; it
    /// is built when the chart is shown or the page changes, never per frame. `None` only when the
    /// page has no columns.
    pub fn to_record_batch(&self) -> Option<RecordBatch> {
        let mut by_field: HashMap<&str, usize> = HashMap::with_capacity(self.columns.len());
        for (index, column) in self.columns.iter().enumerate() {
            by_field.entry(column.name.as_str()).or_insert(index);
        }
        let mut builders: Vec<ChartColumnBuilder> = self
            .columns
            .iter()
            .map(|column| ChartColumnBuilder::new(&column.data_type, self.row_count))
            .collect();
        let mut seen = vec![false; builders.len()];
        let mut scratch = String::new();
        for row in 0..self.row_count {
            seen.fill(false);
            let slice = self.raw_slice(row);
            if let Some(document) = slice.as_ref().and_then(|slice| RawDocument::from_bytes(slice.as_bytes()).ok()) {
                for (key, value) in document.iter().map_while(Result::ok) {
                    if let Some(&index) = by_field.get(key) {
                        if !seen[index] {
                            seen[index] = true;
                            builders[index].push(value, &mut scratch);
                        }
                    }
                }
            }
            for (builder, seen) in builders.iter_mut().zip(&seen) {
                if !seen {
                    builder.push_missing();
                }
            }
        }
        let fields: Vec<Field> = self
            .columns
            .iter()
            .zip(&builders)
            .map(|(column, builder)| {
                let data_type = match builder {
                    ChartColumnBuilder::Number(_) => DataType::Float64,
                    ChartColumnBuilder::Time(_) => DataType::Timestamp(TimeUnit::Microsecond, None),
                    ChartColumnBuilder::Text(_) => DataType::Utf8,
                };
                Field::new(column.name.as_str(), data_type, true)
            })
            .collect();
        let arrays: Vec<ArrayRef> = builders.iter_mut().map(ChartColumnBuilder::finish).collect();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).ok()
    }
}

impl BsonGridSource {
    /// BSON nulls per column, each document walked once. A missing field is not a NULL.
    pub fn null_counts(&self) -> Vec<usize> {
        let by_field: HashMap<&str, usize> = self.columns.iter().enumerate().map(|(index, column)| (column.name.as_str(), index)).collect();
        let mut counts = vec![0; self.columns.len()];
        // The first of a repeated key is the cell's value: `seen` holds the row that already had it.
        let mut seen = vec![usize::MAX; self.columns.len()];
        for row in 0..self.row_count {
            let Some(slice) = self.raw_slice(row) else {
                continue;
            };
            let Ok(document) = RawDocument::from_bytes(slice.as_bytes()) else {
                continue;
            };
            for (key, value) in document.iter().map_while(Result::ok) {
                if let Some(&column) = by_field.get(key) {
                    if seen[column] != row {
                        seen[column] = row;
                        counts[column] += usize::from(matches!(value, RawBsonRef::Null));
                    }
                }
            }
        }
        counts
    }
}

impl GridSource for BsonGridSource {
    fn row_count(&self) -> usize {
        self.row_count
    }

    fn column_count(&self) -> usize {
        self.columns.len()
    }

    fn column_name(&self, column: usize) -> Option<&str> {
        self.columns.get(column).map(|column| column.name.as_str())
    }

    fn column_type(&self, column: usize) -> Option<&str> {
        self.columns
            .get(column)
            .map(|column| column.data_type.as_str())
    }

    fn cell_text(&self, position: CellPosition) -> Option<SharedString> {
        if position.row >= self.row_count || position.column >= self.columns.len() {
            return None;
        }
        if let Ok(previews) = self.previews.lock() {
            if let Some(value) = previews.get(position) {
                return Some(value);
            }
        }
        let value = self
            .render_cell(position)
            .map_or_else(|| SharedString::from(MISSING_TEXT), SharedString::from);
        if let Ok(mut previews) = self.previews.lock() {
            previews.insert(position, value.clone());
        }
        Some(value)
    }

    fn time_columns(&self) -> Option<Arc<TimeColumns>> {
        self.time.read().ok().and_then(|slot| slot.clone())
    }

    fn set_time_columns(&self, columns: Option<Arc<TimeColumns>>) {
        if let Ok(mut slot) = self.time.write() {
            *slot = columns.filter(|columns| columns.any());
        }
        if let Ok(mut previews) = self.previews.lock() {
            previews.clear();
        }
    }

    fn full_cell_text(&self, position: CellPosition) -> Option<String> {
        let column = self.columns.get(position.column)?;
        let slice = self.raw_slice(position.row)?;
        let document = RawDocument::from_bytes(slice.as_bytes()).ok()?;
        let value = document.get(&column.name).ok().flatten()?;
        Some(match value {
            // The whole value in shell syntax, never the cell's bounded preview
            // (this is what the detail panel falls back on, and what is copied).
            RawBsonRef::Document(_) | RawBsonRef::Array(_) => bson::Bson::try_from(value.to_raw_bson())
                .map(|value| shell_value::to_shell(&value, false))
                .unwrap_or_else(|_| value.display_text()),
            value => value.display_text(),
        })
    }

    fn cell_is_null(&self, position: CellPosition) -> bool {
        self.cell_state(position) == CellState::Null
    }

    fn cell_state(&self, position: CellPosition) -> CellState {
        let Some(column) = self.columns.get(position.column) else {
            return CellState::Value;
        };
        let Some(slice) = self.raw_slice(position.row) else {
            return CellState::Value;
        };
        let Ok(document) = RawDocument::from_bytes(slice.as_bytes()) else {
            return CellState::Value;
        };
        match document.get(&column.name) {
            Ok(Some(RawBsonRef::Null)) => CellState::Null,
            Ok(None) => CellState::Missing,
            _ => CellState::Value,
        }
    }

    #[cfg(test)]
    fn row_values(&self, row: usize) -> Vec<(String, String)> {
        (0..self.column_count())
            .filter_map(|column| {
                Some((
                    self.column_name(column)?.to_string(),
                    self.cell_text(CellPosition { row, column })?.to_string(),
                ))
            })
            .collect()
    }

    /// Row-major scan over the raw BSON documents: each document is walked
    /// once (not once per column), strings are compared as borrowed `&str`,
    /// other values are formatted with the grid's display formatting into one
    /// reused buffer. Null and absent fields never match; the preview cache is
    /// not touched.
    fn search_cells(&self, scan: &GridSearchScan<'_>, out: &mut Vec<CellPosition>) -> GridSearchStatus {
        let mut display_by_field: HashMap<&str, usize> = HashMap::with_capacity(scan.columns.len());
        for (display, &source) in scan.columns.iter().enumerate() {
            if let Some(column) = self.columns.get(source) {
                display_by_field.entry(column.name.as_str()).or_insert(display);
            }
        }
        let mut buffer = String::new();
        let mut scratch = String::new();
        let mut hits: Vec<usize> = Vec::new();
        for row in scan.rows(self.row_count) {
            let Some(slice) = self.raw_slice(row.source) else {
                continue;
            };
            let Ok(document) = RawDocument::from_bytes(slice.as_bytes()) else {
                continue;
            };
            hits.clear();
            for (key, value) in document.iter().map_while(Result::ok) {
                let Some(&display) = display_by_field.get(key) else {
                    continue;
                };
                let text: &str = match value {
                    RawBsonRef::Null => continue,
                    RawBsonRef::String(text)
                    | RawBsonRef::Symbol(text)
                    | RawBsonRef::JavaScriptCode(text) => text,
                    other => {
                        buffer.clear();
                        let _ = other.write_display(&mut buffer);
                        buffer.as_str()
                    }
                };
                if scan.query.matches(text, &mut scratch) {
                    hits.push(display);
                }
            }
            // Documents list fields in their own order; emit by column.
            hits.sort_unstable();
            hits.dedup();
            for &column in &hits {
                if scan.push(out, CellPosition { row: row.display, column }) {
                    return GridSearchStatus::Capped;
                }
            }
        }
        scan.finish()
    }
}

/// Display text of BSON values: the single formatting definition shared by
/// the grid cell text, the copy / sort / export text and the find scan. Types
/// read the way mongosh prints them, so none can be taken for another: a
/// Double always has a decimal point or an exponent (`5.0`), a Binary is
/// `BinData(0, '…')` / `UUID('…')`, a Regex `/pattern/flags`, a Timestamp
/// `Timestamp({ t: 1, i: 2 })`, Symbol / Code / MinKey / MaxKey /
/// undefined by name. Where a column mixes types (`marked`), an Int64 is
/// `Long('5')`, a Decimal128 `Decimal128('5')`, a Date
/// `ISODate('2020-01-02T03:04:05.123Z')` and an ObjectId `ObjectId('…')`; in a
/// column of one type they are plain digits, ISO text and hex (the text copied,
/// sorted and summed).
trait RawBsonRefExt {
    /// Appends the display text to `out` (no intermediate allocation except
    /// for the odd `format!`-style type).
    fn write_display_in(self, out: &mut String, marked: bool) -> fmt::Result;

    fn write_display(self, out: &mut String) -> fmt::Result
    where
        Self: Sized,
    {
        self.write_display_in(out, false)
    }

    fn display_text(self) -> String
    where
        Self: Sized,
    {
        let mut text = String::new();
        // Writing into a `String` cannot fail.
        let _ = self.write_display(&mut text);
        text
    }
}

impl RawBsonRefExt for RawBsonRef<'_> {
    fn write_display_in(self, out: &mut String, marked: bool) -> fmt::Result {
        match self {
            RawBsonRef::String(value) => out.write_str(value),
            RawBsonRef::Symbol(value) => write!(out, "Symbol({})", quoted(value)),
            RawBsonRef::JavaScriptCode(value) => write!(out, "Code({})", quoted(value)),
            RawBsonRef::Boolean(value) => write!(out, "{value}"),
            RawBsonRef::Int32(value) => write!(out, "{value}"),
            RawBsonRef::Int64(value) if marked => write!(out, "Long('{value}')"),
            RawBsonRef::Int64(value) => write!(out, "{value}"),
            RawBsonRef::Double(value) => shell_value::write_double(out, value),
            // `ObjectId`'s Display is its lowercase hex.
            RawBsonRef::ObjectId(value) if marked => write!(out, "ObjectId('{value}')"),
            RawBsonRef::ObjectId(value) => write!(out, "{value}"),
            RawBsonRef::DateTime(value) if marked => {
                shell_value::write_date(out, value.timestamp_millis())
            }
            RawBsonRef::DateTime(value) => {
                match shell_value::iso_date_text(value.timestamp_millis()) {
                    Some(text) => out.write_str(&text),
                    None => write!(out, "Date({})", value.timestamp_millis()),
                }
            }
            RawBsonRef::Decimal128(value) if marked => write!(out, "Decimal128('{value}')"),
            RawBsonRef::Decimal128(value) => write!(out, "{value}"),
            RawBsonRef::Null => out.write_str("NULL"),
            RawBsonRef::Binary(value) => shell_value::write_binary(
                out,
                u8::from(value.subtype),
                value.bytes,
                Some(MAX_INLINE_BINARY_BYTES),
            ),
            RawBsonRef::Array(_) => out.write_str("<array>"),
            RawBsonRef::Document(_) => out.write_str("<object>"),
            RawBsonRef::Timestamp(value) => {
                shell_value::write_timestamp(out, value.time, value.increment)
            }
            RawBsonRef::RegularExpression(value) => {
                shell_value::write_regex(out, value.pattern, value.options)
            }
            RawBsonRef::JavaScriptCodeWithScope(value) => {
                write!(out, "Code({}, {{ … }})", quoted(value.code))
            }
            RawBsonRef::Undefined => out.write_str("undefined"),
            RawBsonRef::MaxKey => out.write_str("MaxKey()"),
            RawBsonRef::MinKey => out.write_str("MinKey()"),
            RawBsonRef::DbPointer(_) => out.write_str("<db-pointer>"),
        }
    }
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_default()
}

fn raw_value_preview(value: RawBsonRef<'_>, marked: bool) -> String {
    match value {
        RawBsonRef::String(value) => cap_preview(value),
        RawBsonRef::Document(_) | RawBsonRef::Array(_) => {
            let mut text = String::new();
            write_document_preview(&mut text, value, 0);
            text
        }
        value => {
            let mut text = String::new();
            // Writing into a `String` cannot fail.
            let _ = value.write_display_in(&mut text, marked);
            cap_preview(&text)
        }
    }
}

/// A one-line shell-syntax preview of a document or array for a grid cell, in
/// the notation of the detail panel (`{ "a": 1, "b": { "c": "x" } }`). Writing
/// stops at [`DOCUMENT_PREVIEW_BYTES`] (`…`), sub-documents past
/// [`DOCUMENT_PREVIEW_DEPTH`] levels are `{ … }` / `[ … ]`, and nothing outside
/// the written part is read, so the cost does not grow with the document.
fn write_document_preview(out: &mut String, value: RawBsonRef<'_>, depth: usize) {
    fn members<'a>(
        out: &mut String,
        open: char,
        close: char,
        depth: usize,
        items: impl Iterator<Item = (Option<&'a str>, RawBsonRef<'a>)>,
    ) {
        let mut items = items.peekable();
        if items.peek().is_none() {
            out.push(open);
            out.push(close);
            return;
        }
        if depth >= DOCUMENT_PREVIEW_DEPTH {
            let _ = write!(out, "{open} … {close}");
            return;
        }
        out.push(open);
        out.push(' ');
        for (index, (key, value)) in items.enumerate() {
            if out.len() >= DOCUMENT_PREVIEW_BYTES {
                out.push_str(if index == 0 { "…" } else { ", …" });
                break;
            }
            if index > 0 {
                out.push_str(", ");
            }
            if let Some(key) = key {
                out.push_str(&quoted(key));
                out.push_str(": ");
            }
            write_document_preview(out, value, depth + 1);
        }
        out.push(' ');
        out.push(close);
    }
    match value {
        RawBsonRef::Document(document) => members(
            out,
            '{',
            '}',
            depth,
            document.iter().map_while(Result::ok).map(|(key, value)| (Some(key), value)),
        ),
        RawBsonRef::Array(array) => members(
            out,
            '[',
            ']',
            depth,
            array.into_iter().map_while(Result::ok).map(|value| (None, value)),
        ),
        RawBsonRef::String(text) => {
            let end = text.char_indices().nth(DOCUMENT_PREVIEW_STRING_CHARS).map(|(end, _)| end);
            match end {
                Some(end) => out.push_str(&quoted(&format!("{}…", &text[..end]))),
                None => out.push_str(&quoted(text)),
            }
        }
        RawBsonRef::Null => out.push_str("null"),
        // Marked, so an Int64 / Date / ObjectId inside a document reads as one.
        scalar => {
            let _ = scalar.write_display_in(out, true);
        }
    }
}

fn cap_preview(value: &str) -> String {
    if value.len() <= MAX_PREVIEW_BYTES {
        return value.to_string();
    }
    let mut end = MAX_PREVIEW_BYTES;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

/// A grid source over `documents` for tests (any module of the crate).
#[cfg(test)]
pub(crate) fn test_source(
    documents: Vec<bson::Document>,
    columns: &[(&str, &str)],
) -> BsonGridSource {
    use engine_driver_api::{CPageLease, CPageSlice};
    use std::ffi::c_void;

    struct TestBacking {
        data: Vec<u8>,
        slices: Vec<CPageSlice>,
    }

    unsafe extern "C" fn release_page(context: *mut c_void) {
        if !context.is_null() {
            unsafe { drop(Box::from_raw(context.cast::<TestBacking>())) };
        }
    }

    let row_count = documents.len() as u64;
    let mut data = Vec::new();
    let mut slices = Vec::new();
    for document in documents {
        let bytes = bson::to_vec(&document).expect("BSON");
        let offset = data.len() as u64;
        data.extend_from_slice(&bytes);
        slices.push(CPageSlice {
            offset,
            length: bytes.len() as u64,
        });
    }
    let backing = Box::new(TestBacking { data, slices });
    let data_ptr = backing.data.as_ptr();
    let data_len = backing.data.len() as u64;
    let slice_ptr = backing.slices.as_ptr();
    let slice_count = backing.slices.len() as u64;
    let context = Box::into_raw(backing).cast::<c_void>();
    let page = PageLease::from_raw(CPageLease {
        data: data_ptr,
        data_len,
        generation: 1,
        release: Some(release_page),
        release_context: context,
        slices: slice_ptr,
        slice_count,
    })
    .expect("page");
    BsonGridSource::new(
        page,
        columns
            .iter()
            .map(|(name, data_type)| PageColumn {
                id: (*name).into(),
                name: (*name).into(),
                data_type: (*data_type).into(),
                nullable: true,
            })
            .collect(),
        row_count,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> BsonGridSource {
        test_source(
            vec![
                bson::doc! { "_id": 1, "name": "Ada", "active": true, "empty": bson::Bson::Null },
                bson::doc! { "_id": 2, "name": "Lin", "active": false },
            ],
            &[
                ("_id", "int32"),
                ("name", "string"),
                ("empty", "null"),
                ("missing", "string"),
            ],
        )
    }

    #[test]
    fn reads_cells_from_raw_bson_without_document_materialization() {
        let source = source();
        assert_eq!(
            source.cell_text(CellPosition { row: 0, column: 1 }),
            Some("Ada".into())
        );
        assert_eq!(
            source.cell_text(CellPosition { row: 1, column: 0 }),
            Some("2".into())
        );
        assert_eq!(
            source.full_cell_text(CellPosition { row: 0, column: 1 }),
            Some("Ada".into())
        );
    }

    #[test]
    fn the_chart_batch_types_each_column_by_its_bson_type() {
        use arrow_array::cast::AsArray;
        use arrow_array::types::{Float64Type, TimestampMicrosecondType};
        let date = bson::DateTime::from_millis(1_752_037_099_523);
        let source = test_source(
            vec![
                bson::doc! { "n": 1, "big": 5_i64, "x": 2.5, "d": date, "s": "a", "b": true, "o": bson::doc! { "k": 1 } },
                bson::doc! { "n": bson::Bson::Null, "x": "text", "s": bson::Bson::Null },
            ],
            &[
                ("n", "int32"),
                ("big", "int64"),
                ("x", "double"),
                ("d", "date_time"),
                ("s", "string"),
                ("b", "boolean"),
                ("o", "document"),
                ("missing", "string"),
            ],
        );
        let batch = source.to_record_batch().expect("a batch");
        assert_eq!((batch.num_rows(), batch.num_columns()), (2, 8));
        let numbers = |column: usize| batch.column(column).as_primitive::<Float64Type>().iter().collect::<Vec<_>>();
        assert_eq!(numbers(0), [Some(1.0), None], "a null is NULL");
        assert_eq!(numbers(1), [Some(5.0), None], "a missing field is NULL");
        assert_eq!(numbers(2), [Some(2.5), None], "text in a number column is NULL");
        assert_eq!(
            batch.column(3).as_primitive::<TimestampMicrosecondType>().iter().collect::<Vec<_>>(),
            [Some(1_752_037_099_523_000), None]
        );
        let texts = |column: usize| batch.column(column).as_string::<i32>().iter().map(|v| v.map(str::to_owned)).collect::<Vec<_>>();
        assert_eq!(texts(4), [Some("a".to_owned()), None]);
        assert_eq!(texts(5), [Some("true".to_owned()), None]);
        assert_eq!(texts(6), [Some("<object>".to_owned()), None]);
        assert_eq!(texts(7), [None, None]);
    }

    #[test]
    fn the_chart_batch_turns_non_finite_numbers_into_null() {
        use arrow_array::cast::AsArray;
        use arrow_array::types::Float64Type;
        let decimal = |text: &str| bson::Bson::Decimal128(text.parse::<bson::Decimal128>().unwrap());
        let source = test_source(
            vec![
                bson::doc! { "dec": decimal("NaN"), "dbl": f64::NAN },
                bson::doc! { "dec": decimal("Infinity"), "dbl": f64::INFINITY },
                bson::doc! { "dec": decimal("-Infinity"), "dbl": f64::NEG_INFINITY },
                bson::doc! { "dec": decimal("2.5"), "dbl": 1.5 },
            ],
            &[("dec", "decimal128"), ("dbl", "double")],
        );
        let batch = source.to_record_batch().expect("a batch");
        let numbers = |column: usize| batch.column(column).as_primitive::<Float64Type>().iter().collect::<Vec<_>>();
        assert_eq!(numbers(0), [None, None, None, Some(2.5)]);
        assert_eq!(numbers(1), [None, None, None, Some(1.5)]);
    }

    #[test]
    fn caches_only_display_previews_and_keeps_raw_page_shared() {
        let source = source();
        let clone = source.clone();
        let _ = source.cell_text(CellPosition { row: 0, column: 1 });
        assert_eq!(clone.page().slice_count(), 2);
    }

    fn search(
        source: &BsonGridSource,
        text: &str,
        columns: &[usize],
        row_order: Option<&[usize]>,
    ) -> Vec<CellPosition> {
        let query = crate::grid::GridSearchQuery::new(text, Default::default()).unwrap();
        let never = std::sync::atomic::AtomicBool::new(false);
        let scan = GridSearchScan {
            query: &query,
            columns,
            row_order,
            max_matches: 100,
            cancel: &never,
        };
        let mut out = Vec::new();
        source.search_cells(&scan, &mut out);
        out
    }

    #[test]
    fn search_walks_raw_documents_and_skips_null_and_missing_fields() {
        let source = source();
        let cell = |row, column| CellPosition { row, column };
        let all = [0, 1, 2, 3];
        assert_eq!(search(&source, "2", &all, None), [cell(1, 0)]);
        assert_eq!(search(&source, "ADA", &all, None), [cell(0, 1)]);
        // A BSON null and an absent field render as "NULL" but never match.
        assert!(search(&source, "null", &all, None).is_empty());
        // Display columns pick and reorder source columns.
        assert_eq!(search(&source, "ada", &[1, 0], None), [cell(0, 0)]);
        assert_eq!(search(&source, "2", &[1, 0], None), [cell(1, 1)]);
        assert!(search(&source, "ada", &[0, 2], None).is_empty());
        // A locally sorted page maps display rows to source rows.
        assert_eq!(search(&source, "lin", &all, Some(&[1, 0])), [cell(0, 1)]);
        assert_eq!(
            source.previews.lock().expect("preview cache").len(),
            0,
            "searching must not churn the bounded display cache"
        );
    }

    #[test]
    fn distinguishes_bson_null_from_a_missing_field() {
        let source = source();

        assert!(source.cell_is_null(CellPosition { row: 0, column: 2 }));
        assert!(!source.cell_is_null(CellPosition { row: 0, column: 3 }));
    }

    fn texts(source: &BsonGridSource, row: usize, columns: usize) -> Vec<String> {
        (0..columns)
            .map(|column| {
                source
                    .cell_text(CellPosition { row, column })
                    .expect("cell")
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn every_bson_type_reads_the_way_mongosh_prints_it() {
        use bson::spec::BinarySubtype;
        use bson::{Binary, Bson, DateTime, Regex, Timestamp};
        let uuid = |subtype| Bson::Binary(Binary { subtype, bytes: (0..16).collect() });
        let document = bson::doc! {
            "i32": 5, "i64": 5_i64, "dbl": 5.0, "dbl_f": 1.5, "dbl_e": 1.5e300, "nan": f64::NAN,
            "ninf": f64::NEG_INFINITY, "dec": "5".parse::<bson::Decimal128>().unwrap(),
            "str": "5", "null_text": "NULL", "oid": bson::oid::ObjectId::parse_str("66d4f84d0000000000000003").unwrap(),
            "date": DateTime::from_millis(1_577_934_245_123),
            "bin": Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: vec![0, 1, 255] }),
            "big_bin": Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: vec![7; 100] }),
            "uuid": uuid(BinarySubtype::Uuid), "uuid_old": uuid(BinarySubtype::UuidOld),
            "re": Bson::RegularExpression(Regex { pattern: "^a".into(), options: "i".into() }),
            "ts": Bson::Timestamp(Timestamp { time: 1_700_000_000, increment: 7 }),
            "min": Bson::MinKey, "max": Bson::MaxKey, "undef": Bson::Undefined,
            "sym": Bson::Symbol("s".into()), "js": Bson::JavaScriptCode("x".into()),
            "bool": true,
        };
        let names: Vec<_> = document.keys().cloned().collect();
        let columns: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "mixed")).collect();
        let source = test_source(vec![document], &columns);
        let shown: std::collections::HashMap<_, _> = names
            .iter()
            .cloned()
            .zip(texts(&source, 0, names.len()))
            .collect();
        let expect = [
            ("i32", "5"), ("i64", "Long('5')"), ("dbl", "5.0"), ("dbl_f", "1.5"),
            ("dbl_e", "1.5e300"), ("nan", "NaN"), ("ninf", "-Infinity"),
            ("dec", "Decimal128('5')"), ("str", "5"), ("null_text", "NULL"),
            ("oid", "ObjectId('66d4f84d0000000000000003')"),
            ("date", "ISODate('2020-01-02T03:04:05.123Z')"),
            ("bin", "BinData(0, 'AAH/')"), ("big_bin", "BinData(0, <100 bytes>)"),
            ("uuid", "UUID('00010203-0405-0607-0809-0a0b0c0d0e0f')"),
            ("uuid_old", "UUID('00010203-0405-0607-0809-0a0b0c0d0e0f', 3)"),
            ("re", "/^a/i"), ("ts", "Timestamp({ t: 1700000000, i: 7 })"),
            ("min", "MinKey()"), ("max", "MaxKey()"), ("undef", "undefined"),
            ("sym", "Symbol(\"s\")"), ("js", "Code(\"x\")"), ("bool", "true"),
        ];
        for (name, text) in expect {
            assert_eq!(shown[name], text, "{name}");
        }
        // The types that read the same as a number or string are told apart.
        assert_ne!(shown["i32"], shown["i64"]);
        assert_ne!(shown["i32"], shown["dbl"]);
        assert_ne!(shown["i32"], shown["dec"]);
        assert_ne!(shown["str"], shown["i32"].replace('5', "\"5\""), "strings are raw text");
    }

    #[test]
    fn a_date_column_reads_in_the_zone_of_the_settings_and_the_copy_text_stays_the_stored_instant() {
        use crate::time_zone::{Pattern, TimeColumns, TimeFormat, Zone};
        use bson::DateTime;
        let documents = vec![bson::doc! { "at": DateTime::from_millis(1_752_033_379_687), "n": 5 }];
        let source = test_source(documents, &[("at", "date_time"), ("n", "int32")]);
        assert_eq!(texts(&source, 0, 2), ["2025-07-09T03:56:19.687Z", "5"]);
        let format = TimeFormat { target: Zone::Named("Asia/Tokyo".into()), pattern: Pattern::DateTimeOffset, ..TimeFormat::default() };
        let columns = TimeColumns::new(vec![Some(format.resolve().unwrap()), None]);
        source.set_time_columns(Some(Arc::new(columns)));
        assert_eq!(texts(&source, 0, 2), ["2025-07-09 12:56:19+09:00", "5"]);
        assert_eq!(source.full_cell_text(CellPosition { row: 0, column: 0 }).as_deref(), Some("2025-07-09T03:56:19.687Z"));
        source.set_time_columns(None);
        assert_eq!(texts(&source, 0, 1), ["2025-07-09T03:56:19.687Z"]);
    }

    #[test]
    fn an_object_id_column_shows_bare_hex_and_a_mixed_one_marks_it() {
        let id = bson::oid::ObjectId::parse_str("66d4f84d0000000000000003").unwrap();
        let documents = vec![bson::doc! { "a": id, "b": id }];
        let source = test_source(documents, &[("a", "object_id"), ("b", "mixed")]);
        assert_eq!(texts(&source, 0, 2), ["66d4f84d0000000000000003", "ObjectId('66d4f84d0000000000000003')"]);
    }

    #[test]
    fn a_column_of_one_type_shows_plain_digits_dates_and_the_copy_text_matches() {
        use bson::{Bson, DateTime};
        let documents = vec![bson::doc! {
            "long": 5_i64, "dec": "5".parse::<bson::Decimal128>().unwrap(),
            "date": DateTime::from_millis(1_577_934_245_123), "dbl": 5.0,
        }];
        let source = test_source(
            documents,
            &[("long", "int64"), ("dec", "decimal128"), ("date", "date_time"), ("dbl", "double")],
        );
        assert_eq!(texts(&source, 0, 4), ["5", "5", "2020-01-02T03:04:05.123Z", "5.0"]);
        // What is copied, sorted and summed is the same plain text everywhere.
        let full: Vec<_> = (0..4)
            .map(|column| source.full_cell_text(CellPosition { row: 0, column }).unwrap())
            .collect();
        assert_eq!(full, ["5", "5", "2020-01-02T03:04:05.123Z", "5.0"]);
        let mixed = test_source(vec![bson::doc! { "v": Bson::Int64(5) }], &[("v", "number")]);
        assert_eq!(texts(&mixed, 0, 1), ["Long('5')"]);
        assert_eq!(mixed.full_cell_text(CellPosition { row: 0, column: 0 }).unwrap(), "5");
    }

    #[test]
    fn a_missing_field_a_null_and_the_text_null_are_three_different_cells() {
        let source = test_source(
            vec![
                bson::doc! { "f": bson::Bson::Null },
                bson::doc! { "f": "NULL" },
                bson::doc! { "other": 1 },
            ],
            &[("f", "string")],
        );
        let at = |row| CellPosition { row, column: 0 };
        assert_eq!(source.cell_state(at(0)), CellState::Null);
        assert_eq!(source.cell_state(at(1)), CellState::Value);
        assert_eq!(source.cell_state(at(2)), CellState::Missing);
        assert!(source.cell_is_null(at(0)) && !source.cell_is_null(at(1)) && !source.cell_is_null(at(2)));
        assert_eq!(source.cell_text(at(1)).unwrap(), "NULL");
        assert_eq!(source.cell_text(at(2)).unwrap(), MISSING_TEXT);
        assert_ne!(MISSING_TEXT, "NULL");
        assert!(source.full_cell_text(at(2)).is_none(), "nothing to copy from a missing field");
    }

    fn preview(document: bson::Document) -> String {
        let source = test_source(vec![document], &[("f", "document")]);
        source.cell_text(CellPosition { row: 0, column: 0 }).unwrap().to_string()
    }

    #[test]
    fn a_document_cell_is_a_one_line_shell_preview_and_copy_has_the_whole_value() {
        let document = bson::doc! { "body": { "type": "refund", "n": 5, "ok": true, "none": bson::Bson::Null }, "tags": ["a", "b"] };
        let text = preview(bson::doc! { "f": document.clone() });
        assert_eq!(
            text,
            r#"{ "body": { "type": "refund", "n": 5, "ok": true, "none": null }, "tags": [ "a", "b" ] }"#
        );
        assert!(!text.contains('\n'));
        let source = test_source(vec![bson::doc! { "f": document.clone() }], &[("f", "document")]);
        let full = source.full_cell_text(CellPosition { row: 0, column: 0 }).unwrap();
        assert_eq!(full, shell_value::to_shell(&bson::Bson::Document(document.clone()), false));
        // The copied text reads back as the same document.
        let back = shell_value::parse_document(&full, shell_value::NumberTyping::Mongosh).unwrap();
        assert_eq!(back, document);
    }

    #[test]
    fn empty_documents_and_arrays_and_arrays_of_documents_have_a_preview() {
        assert_eq!(preview(bson::doc! { "f": bson::Document::new() }), "{}");
        assert_eq!(preview(bson::doc! { "f": Vec::<bson::Bson>::new() }), "[]");
        assert_eq!(
            preview(bson::doc! { "f": [{ "itemId": "x", "price": 4_i64 }, { "itemId": "y" }] }),
            r#"[ { "itemId": "x", "price": Long('4') }, { "itemId": "y" } ]"#
        );
    }

    #[test]
    fn a_deep_document_collapses_past_two_levels() {
        let text = preview(bson::doc! { "f": { "a": { "b": { "c": 1 }, "e": [1, 2] } } });
        assert_eq!(text, r#"{ "a": { "b": { … }, "e": [ … ] } }"#);
    }

    #[test]
    fn a_long_document_stops_at_the_budget_and_ends_with_an_ellipsis() {
        let mut big = bson::Document::new();
        for index in 0..5000 {
            big.insert(format!("field{index}"), "x".repeat(300));
        }
        let text = preview(bson::doc! { "f": big });
        assert!(text.ends_with(", … }"), "{text}");
        // The budget plus one member and the closer; never the 1.5 MB document.
        assert!(text.len() <= DOCUMENT_PREVIEW_BYTES + 100, "{} bytes", text.len());
        // One long string is cut inside its quotes.
        let text = preview(bson::doc! { "f": { "s": "é".repeat(500) } });
        assert!(text.len() < 150 && text.contains("…\""), "{text}");
        let text = preview(bson::doc! { "f": (0..5000).collect::<Vec<i32>>() });
        assert!(text.ends_with(", … ]") && text.len() <= DOCUMENT_PREVIEW_BYTES + 20, "{text}");
    }
}
