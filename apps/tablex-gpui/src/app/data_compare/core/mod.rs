//! What Data Compare decides, with no GPUI and no driver: which columns are compared and how, the merge of two key-ordered streams
//! of pages, and the script that makes the target like the source.
//!
//! * `value`: a cell as bytes that compare, a key as bytes whose order is the key's order;
//! * `merge`: the two sides walked together in key order, one page of each in memory, the differences handed to a [`DiffSink`];
//! * `script`: DELETE / UPDATE / INSERT per dialect.
//!
//! Both sides are only ever read. The script is text; running it is the review dialog's business.

pub(in crate::app) mod merge;
pub(in crate::app) mod pairing;
pub(in crate::app) mod partition;
pub(in crate::app) mod script;
pub(in crate::app) mod spill;
pub(in crate::app) mod value;

use std::collections::HashSet;

use engine_driver_api::sql::TableColumn;

use super::super::results::column_type::base_type_head;
use super::super::data_transfer::typemap::{family_of, Family};
use crate::connections::ConnectionKind;

/// The most differing rows kept to show and to script from; the rest are only counted.
pub(in crate::app) const KEEP_LIMIT: usize = 100_000;
/// The most bytes of cell text the kept rows hold.
pub(in crate::app) const KEEP_BYTES: usize = 192 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::app) enum Side {
    Source,
    Target,
}

/// How the values of a column are compared (see `value`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Kind {
    Number,
    Float,
    Instant,
    Text,
    Bytes,
    Uuid,
}

/// One compared column: the same column on both sides, by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct ColumnPlan {
    /// The name on the target (what the script writes and the grid shows).
    pub(in crate::app) name: String,
    pub(in crate::app) source_name: String,
    pub(in crate::app) kind: Kind,
    /// A 32-bit float on a side: both are rounded to 32 bits before they are compared.
    pub(in crate::app) narrow: bool,
    /// A `CHAR` column: trailing spaces are not part of the value.
    pub(in crate::app) trim: bool,
    /// The type on the target (the script writes its literals by it).
    pub(in crate::app) target_type: String,
    /// The script writes it (a generated column is compared, not written).
    pub(in crate::app) writable: bool,
    /// An identity column of the target (SQL Server, PostgreSQL's `GENERATED … AS IDENTITY`): it takes a value only through
    /// `IDENTITY_INSERT` / `OVERRIDING SYSTEM VALUE`, and is never updated.
    pub(in crate::app) identity: bool,
    /// A guarded update may ask the old value of the column (`col = literal`): false for the kinds that cannot be compared exactly
    /// through a literal (floats, JSON, XML, geometry, SQL Server's `text`) or compared at all.
    pub(in crate::app) guard: bool,
    /// How a boolean is written to the column.
    pub(in crate::app) boolean: BoolStyle,
}

/// How a boolean (or a bit) is written to a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum BoolStyle {
    /// Not a boolean column: the text as it is.
    No,
    /// `TRUE` / `FALSE` (a PostgreSQL or DuckDB boolean refuses a number).
    Word,
    /// `1` / `0` (a number column, MySQL's `tinyint(1)`, SQL Server's `bit`).
    Digit,
}

fn guardable(kind: Kind, target_kind: ConnectionKind, data_type: &str) -> bool {
    if kind == Kind::Float {
        return false;
    }
    let head = base_type_head(data_type);
    let text_without_equality = target_kind == ConnectionKind::Mssql && matches!(head.as_str(), "text" | "ntext" | "image");
    !text_without_equality && !matches!(head.as_str(), "json" | "jsonb" | "xml" | "point") && !matches!(family_of(target_kind, data_type), Family::Json | Family::Float { .. } | Family::Other)
}

fn bool_style(target_kind: ConnectionKind, data_type: &str) -> BoolStyle {
    match family_of(target_kind, data_type) {
        Family::Boolean if matches!(target_kind, ConnectionKind::Postgres | ConnectionKind::Duckdb | ConnectionKind::Firebird | ConnectionKind::Trino) => BoolStyle::Word,
        Family::Boolean | Family::Integer { .. } => BoolStyle::Digit,
        _ => BoolStyle::No,
    }
}

/// PostgreSQL reports an identity column as `auto_increment` with no `nextval` default (a `serial` has one and takes a value as it is).
fn is_identity(target_kind: ConnectionKind, column: &TableColumn) -> bool {
    match target_kind {
        ConnectionKind::Mssql => column.auto_increment == Some(true),
        ConnectionKind::Postgres => column.auto_increment == Some(true) && !column.default_expression.as_deref().is_some_and(|default| default.trim_start().to_ascii_lowercase().starts_with("nextval(")),
        _ => false,
    }
}

impl ColumnPlan {
    pub(in crate::app) fn name_on(&self, side: Side) -> &str {
        match side {
            Side::Source => &self.source_name,
            Side::Target => &self.name,
        }
    }
}

/// What is compared: the columns, which of them make the key (positions in `columns`, in key order) and the float tolerance.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Plan {
    pub(in crate::app) columns: Vec<ColumnPlan>,
    pub(in crate::app) key: Vec<usize>,
    pub(in crate::app) tolerance: f64,
}

/// The columns the two tables share and the ones only one has.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Mapping {
    pub(in crate::app) plan: Plan,
    pub(in crate::app) only_source: Vec<String>,
    pub(in crate::app) only_target: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Number,
    Float(bool),
    Instant,
    Text(bool),
    Bytes,
    Uuid,
}

fn class_of(kind: ConnectionKind, data_type: &str) -> Class {
    match family_of(kind, data_type) {
        Family::Integer { .. } | Family::Decimal { .. } | Family::Boolean => Class::Number,
        Family::Float { double } => Class::Float(!double),
        Family::Date | Family::Time | Family::Timestamp { .. } => Class::Instant,
        Family::Text { fixed, .. } => Class::Text(fixed),
        Family::Binary => Class::Bytes,
        Family::Uuid => Class::Uuid,
        Family::Json | Family::Other => Class::Text(false),
    }
}

/// How a column of `source_type` on one server and a column of `target_type` on the other are compared: the kind, whether a
/// 32-bit float is on a side, whether a `CHAR` is.
pub(in crate::app) fn kind_of(source_kind: ConnectionKind, source_type: &str, target_kind: ConnectionKind, target_type: &str) -> (Kind, bool, bool) {
    let (a, b) = (class_of(source_kind, source_type), class_of(target_kind, target_type));
    let trim = matches!(a, Class::Text(true)) || matches!(b, Class::Text(true));
    let narrow = matches!(a, Class::Float(true)) || matches!(b, Class::Float(true));
    let kind = match (a, b) {
        (Class::Number, Class::Number) => Kind::Number,
        (Class::Float(_) | Class::Number, Class::Float(_) | Class::Number) => Kind::Float,
        (Class::Instant, Class::Instant) => Kind::Instant,
        (Class::Bytes, Class::Bytes) => Kind::Bytes,
        (Class::Uuid, Class::Uuid | Class::Text(_)) | (Class::Text(_), Class::Uuid) => Kind::Uuid,
        _ => Kind::Text,
    };
    (kind, narrow && kind == Kind::Float, trim && kind == Kind::Text)
}

fn find<'a>(columns: &'a [TableColumn], name: &str) -> Option<&'a TableColumn> {
    columns.iter().find(|column| column.name == name).or_else(|| {
        let mut same = columns.iter().filter(|column| column.name.eq_ignore_ascii_case(name));
        match (same.next(), same.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    })
}

/// The columns two tables share (by name, then by name ignoring case when that is unambiguous), minus `excluded`, with how each is
/// compared. `key` names the key columns (on the source); each must exist on both sides.
pub(in crate::app) fn build_mapping(
    source_kind: ConnectionKind,
    source: &[TableColumn],
    target_kind: ConnectionKind,
    target: &[TableColumn],
    key: &[String],
    excluded: &HashSet<String>,
    tolerance: f64,
) -> Result<Mapping, String> {
    if key.is_empty() {
        return Err(t!("data_compare.err_no_key").into_owned());
    }
    let mut columns = Vec::new();
    let mut only_source = Vec::new();
    let mut matched_target: HashSet<&str> = HashSet::new();
    for column in source {
        let Some(other) = find(target, &column.name) else {
            only_source.push(column.name.clone());
            continue;
        };
        matched_target.insert(other.name.as_str());
        if excluded.contains(&column.name) && !key.contains(&column.name) {
            continue;
        }
        let (kind, narrow, trim) = kind_of(source_kind, &column.data_type, target_kind, &other.data_type);
        columns.push(ColumnPlan {
            name: other.name.clone(),
            source_name: column.name.clone(),
            kind,
            narrow,
            trim,
            target_type: other.data_type.clone(),
            writable: !other.is_generated.unwrap_or(false),
            identity: is_identity(target_kind, other),
            guard: guardable(kind, target_kind, &other.data_type),
            boolean: bool_style(target_kind, &other.data_type),
        });
    }
    let only_target = target.iter().filter(|column| !matched_target.contains(column.name.as_str())).map(|column| column.name.clone()).collect();
    let mut positions = Vec::with_capacity(key.len());
    for name in key {
        match columns.iter().position(|column| column.source_name == *name) {
            Some(at) => positions.push(at),
            None => return Err(t!("data_compare.err_key_missing", column = name).into_owned()),
        }
    }
    if columns.len() == positions.len() {
        return Err(t!("data_compare.err_only_key").into_owned());
    }
    Ok(Mapping { plan: Plan { columns, key: positions, tolerance }, only_source, only_target })
}

/// What a row is: in both sides with different values, or on one side only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Status {
    Different,
    OnlySource,
    OnlyTarget,
}

/// A row that differs. The cells are in plan order; `None` is NULL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct DiffRow {
    pub(in crate::app) status: Status,
    pub(in crate::app) source: Option<Vec<Option<String>>>,
    pub(in crate::app) target: Option<Vec<Option<String>>>,
    /// The columns whose values differ (`Different` only).
    pub(in crate::app) changed: Vec<u32>,
}

impl DiffRow {
    /// Bytes of text the row holds.
    pub(in crate::app) fn size(&self) -> usize {
        let cells = |row: &Option<Vec<Option<String>>>| row.iter().flatten().map(|cell| cell.as_ref().map_or(0, String::len) + std::mem::size_of::<Option<String>>()).sum::<usize>();
        std::mem::size_of::<Self>() + cells(&self.source) + cells(&self.target) + self.changed.len() * 4
    }
}

/// A finished walk: the tally and, for each side read without a snapshot, why.
pub(in crate::app) type Walked = Result<(Tally, Vec<(Side, &'static str)>), CompareError>;

/// How many rows of each kind a compare found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::app) struct Tally {
    pub(in crate::app) same: u64,
    pub(in crate::app) different: u64,
    pub(in crate::app) only_source: u64,
    pub(in crate::app) only_target: u64,
    pub(in crate::app) source_rows: u64,
    pub(in crate::app) target_rows: u64,
}

impl Tally {
    pub(in crate::app) fn differences(&self) -> u64 {
        self.different + self.only_source + self.only_target
    }
}

/// Where the differences go.
pub(in crate::app) trait DiffSink {
    /// Whether the sink still wants the cells of a difference (else it is only counted).
    fn wants(&self) -> bool;
    fn push(&mut self, row: DiffRow);
    /// A difference was counted and its cells were not asked for (`wants` was false).
    fn skip(&mut self) {}
}

/// The differences kept for the tab: at most [`KEEP_LIMIT`] rows and [`KEEP_BYTES`] of text.
#[derive(Debug)]
pub(in crate::app) struct DiffStore {
    pub(in crate::app) rows: Vec<DiffRow>,
    bytes: usize,
    limit: usize,
    /// Some differences were counted but not kept.
    pub(in crate::app) truncated: bool,
}


impl Default for DiffStore {
    fn default() -> Self {
        Self::with_limit(KEEP_LIMIT)
    }
}

impl DiffStore {
    pub(in crate::app) fn with_limit(limit: usize) -> Self {
        Self { rows: Vec::new(), bytes: 0, limit, truncated: false }
    }

    /// Why the rows stopped being kept, once they have: the text they hold reached its cap (else the number of rows did).
    pub(in crate::app) fn cut_by_bytes(&self) -> bool {
        self.truncated && self.bytes >= KEEP_BYTES
    }

    #[cfg(test)]
    pub(in crate::app) fn with_byte_cap_reached(mut self) -> Self {
        self.bytes = KEEP_BYTES;
        self
    }
}

impl DiffSink for DiffStore {
    fn wants(&self) -> bool {
        self.rows.len() < self.limit && self.bytes < KEEP_BYTES
    }

    fn push(&mut self, row: DiffRow) {
        if self.wants() {
            self.bytes += row.size();
            self.rows.push(row);
        } else {
            self.truncated = true;
        }
    }

    fn skip(&mut self) {
        self.truncated = true;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum CompareError {
    Cancelled,
    /// A page could not be read.
    Read(String),
    /// A side did not come in the order of the key as bytes (the server's collation differs from byte order).
    OrderMismatch(Side),
    /// A key appears twice on a side: it does not identify a row.
    DuplicateKey(Side, String),
    KeyNull(Side, String),
    MissingColumn(Side, String),
    Failed(String),
}

impl std::fmt::Display for CompareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let side = |side: &Side| match side {
            Side::Source => t!("data_compare.source"),
            Side::Target => t!("data_compare.target"),
        };
        match self {
            Self::Cancelled => f.write_str(&t!("data_compare.cancelled")),
            Self::Read(message) | Self::Failed(message) => f.write_str(message),
            Self::OrderMismatch(which) => f.write_str(&t!("data_compare.err_order", side = side(which))),
            Self::DuplicateKey(which, key) => f.write_str(&t!("data_compare.err_duplicate", side = side(which), key = key)),
            Self::KeyNull(which, column) => f.write_str(&t!("data_compare.err_key_null", side = side(which), column = column)),
            Self::MissingColumn(which, column) => f.write_str(&t!("data_compare.err_missing_column", side = side(which), column = column)),
        }
    }
}

#[cfg(test)]
pub(in crate::app) mod tests;
