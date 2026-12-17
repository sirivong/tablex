//! The catalog: keyspaces, tables, views, types, functions and indexes, read from `system_schema`
//! (and `system_virtual_schema` for the virtual keyspaces of Cassandra), the tables ScyllaDB has
//! too. Nothing here depends on the keyspace the session is in: every name is spelled out.
//!
//! Each query is `SELECT *` and the columns are read by name, so a column a server version adds
//! (or drops) does not break it. Results come back through a pager of [`PAGE`] rows, so a keyspace
//! of thousands of tables is not one huge reply.

use crate::cql::string_literal;
use crate::errors::Area;
use engine_driver_kit::BackendError;
use crate::types::Ty;
use futures_util::StreamExt;
use scylla::client::session::Session;
use scylla::statement::Statement;
use scylla::value::{CqlValue, Row};

const PAGE: i32 = 2000;

/// The keyspaces of Cassandra's virtual tables: their catalog is `system_virtual_schema`.
const VIRTUAL: [&str; 2] = ["system_views", "system_virtual_schema"];

/// Keyspaces the server owns. Shown first-class but marked, and never offered for editing.
pub(crate) fn is_system(keyspace: &str) -> bool {
    keyspace == "system"
        || keyspace.starts_with("system_")
        || keyspace.starts_with("dse_")
        || keyspace == "OpsCenter"
}

pub(crate) fn is_virtual(keyspace: &str) -> bool {
    VIRTUAL.contains(&keyspace)
}

/// `system_schema` or `system_virtual_schema`: where `keyspace`'s catalog is.
fn catalog(keyspace: &str) -> &'static str {
    if is_virtual(keyspace) {
        "system_virtual_schema"
    } else {
        "system_schema"
    }
}

/// The rows of one catalog query, readable by column name.
pub(crate) struct Rows {
    names: Vec<String>,
    pub(crate) rows: Vec<Row>,
}

impl Rows {
    pub(crate) fn empty() -> Self {
        Self {
            names: Vec::new(),
            rows: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn of(names: Vec<String>, rows: Vec<Row>) -> Self {
        Self { names, rows }
    }

    fn value<'a>(&self, row: &'a Row, name: &str) -> Option<&'a CqlValue> {
        let index = self.names.iter().position(|candidate| candidate == name)?;
        row.columns.get(index)?.as_ref()
    }

    pub(crate) fn text(&self, row: &Row, name: &str) -> Option<String> {
        match self.value(row, name)? {
            CqlValue::Text(text) | CqlValue::Ascii(text) => Some(text.clone()),
            _ => None,
        }
    }

    pub(crate) fn int(&self, row: &Row, name: &str) -> Option<i64> {
        match self.value(row, name)? {
            CqlValue::Int(number) => Some(i64::from(*number)),
            CqlValue::BigInt(number) => Some(*number),
            CqlValue::SmallInt(number) => Some(i64::from(*number)),
            CqlValue::TinyInt(number) => Some(i64::from(*number)),
            _ => None,
        }
    }

    pub(crate) fn flag(&self, row: &Row, name: &str) -> Option<bool> {
        match self.value(row, name)? {
            CqlValue::Boolean(flag) => Some(*flag),
            _ => None,
        }
    }

    /// A `list<text>` or `set<text>`.
    pub(crate) fn texts(&self, row: &Row, name: &str) -> Vec<String> {
        match self.value(row, name) {
            Some(CqlValue::List(items) | CqlValue::Set(items)) => items
                .iter()
                .filter_map(|item| match item {
                    CqlValue::Text(text) | CqlValue::Ascii(text) => Some(text.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// A `map<text, text>`, in the server's order.
    pub(crate) fn map(&self, row: &Row, name: &str) -> Vec<(String, String)> {
        match self.value(row, name) {
            Some(CqlValue::Map(entries)) => entries
                .iter()
                .filter_map(|(key, value)| match (key, value) {
                    (CqlValue::Text(key) | CqlValue::Ascii(key), CqlValue::Text(value) | CqlValue::Ascii(value)) => {
                        Some((key.clone(), value.clone()))
                    }
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The cells of the row in the server's column order, with their CQL values.
    pub(crate) fn cells<'a>(&'a self, row: &'a Row) -> impl Iterator<Item = (&'a str, Option<&'a CqlValue>)> {
        self.names
            .iter()
            .zip(&row.columns)
            .map(|(name, value)| (name.as_str(), value.as_ref()))
    }
}

/// A catalog query that failed: its text, and the kind of failure the app may act on.
#[derive(Debug)]
pub(crate) struct CatalogError {
    message: String,
    /// `timeout` or `not_connected` (both worth a retry), or nothing more to say.
    code: Option<&'static str>,
}

impl CatalogError {
    pub(crate) fn of(error: &dyn std::fmt::Display) -> Self {
        let message = error.to_string();
        let lower = message.to_lowercase();
        let code = if lower.contains("client timeout") || lower.contains("timed out") {
            Some("timeout")
        } else if lower.contains("no connections") || lower.contains("broken connection") || lower.contains("connection pool") {
            Some("not_connected")
        } else {
            None
        };
        Self { message, code }
    }

    pub(crate) fn into_backend(self, area: Area) -> BackendError {
        match self.code {
            Some(code) => BackendError::with_code(area.code(code), self.message).retryable(),
            None => BackendError::with_code(area.code("failed"), self.message),
        }
    }
}

/// Runs a catalog query and reads it to its end.
pub(crate) async fn fetch(session: &Session, cql: &str) -> Result<Rows, CatalogError> {
    let pager = session
        .query_iter(Statement::new(cql).with_page_size(PAGE), &[])
        .await
        .map_err(|error| CatalogError::of(&error))?;
    let names: Vec<String> = pager.column_specs().iter().map(|spec| spec.name().to_owned()).collect();
    let mut stream = pager.rows_stream::<Row>().map_err(|error| CatalogError::of(&error))?;
    let mut rows = Vec::new();
    while let Some(row) = stream.next().await {
        rows.push(row.map_err(|error| CatalogError::of(&error))?);
    }
    Ok(Rows { names, rows })
}

/// What a column is to the primary key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Partition,
    Clustering,
    Static,
    Regular,
}

impl Kind {
    fn parse(text: &str) -> Self {
        match text {
            "partition_key" => Self::Partition,
            "clustering" => Self::Clustering,
            "static" => Self::Static,
            _ => Self::Regular,
        }
    }

    pub(crate) fn is_key(self) -> bool {
        matches!(self, Self::Partition | Self::Clustering)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    pub name: String,
    /// The type as CQL writes it.
    pub cql_type: String,
    pub ty: Ty,
    pub kind: Kind,
    /// `false` for a clustering column ordered `DESC`.
    pub ascending: bool,
}

impl Column {
    /// `partition key`, `clustering key ASC`, `static (read-only)` or nothing.
    pub(crate) fn role(&self) -> Option<String> {
        match self.kind {
            Kind::Partition => Some("partition key".into()),
            Kind::Clustering => Some(format!("clustering key {}", if self.ascending { "ASC" } else { "DESC" })),
            Kind::Static => Some("static (read-only)".into()),
            Kind::Regular => None,
        }
    }
}

/// Where a column goes: the key, then every other column by name (a static one among them, as
/// `SELECT *` lists them).
fn rank(kind: Kind) -> u8 {
    match kind {
        Kind::Partition => 0,
        Kind::Clustering => 1,
        Kind::Static | Kind::Regular => 2,
    }
}

/// The columns of one `system_schema.columns` result, with their table, in the order CQL lists
/// them: by table, then the partition key, the clustering columns, then the static and regular
/// ones by name.
fn ordered(rows: &Rows) -> Vec<(String, Column)> {
    let mut columns: Vec<(String, i64, Column)> = rows
        .rows
        .iter()
        .filter_map(|row| {
            let kind = Kind::parse(&rows.text(row, "kind")?);
            let cql_type = rows.text(row, "type")?;
            Some((
                rows.text(row, "table_name")?,
                rows.int(row, "position").unwrap_or(-1),
                Column {
                    name: rows.text(row, "column_name")?,
                    ty: Ty::parse(&cql_type),
                    cql_type,
                    kind,
                    // `desc` on Cassandra, `DESC` on ScyllaDB.
                    ascending: !rows.text(row, "clustering_order").is_some_and(|order| order.eq_ignore_ascii_case("desc")),
                },
            ))
        })
        .collect();
    columns.sort_by(|(left_table, left_position, left), (right_table, right_position, right)| {
        left_table
            .cmp(right_table)
            .then(rank(left.kind).cmp(&rank(right.kind)))
            .then_with(|| match left.kind {
                Kind::Partition | Kind::Clustering => left_position.cmp(right_position),
                _ => left.name.cmp(&right.name),
            })
    });
    columns.into_iter().map(|(table, _, column)| (table, column)).collect()
}

/// The columns of a table or view.
pub(crate) async fn columns(session: &Session, keyspace: &str, table: &str) -> Result<Vec<Column>, CatalogError> {
    let rows = fetch(
        session,
        &format!(
            "SELECT * FROM {}.columns WHERE keyspace_name = {} AND table_name = {}",
            catalog(keyspace),
            string_literal(keyspace),
            string_literal(table)
        ),
    )
    .await?;
    Ok(ordered(&rows).into_iter().map(|(_, column)| column).collect())
}

/// The columns of every table and view of a keyspace, by table name.
pub(crate) async fn all_columns(session: &Session, keyspace: &str) -> Result<Vec<(String, Column)>, CatalogError> {
    let rows = fetch(
        session,
        &format!(
            "SELECT * FROM {}.columns WHERE keyspace_name = {}",
            catalog(keyspace),
            string_literal(keyspace)
        ),
    )
    .await?;
    let hidden = if is_virtual(keyspace) { Vec::new() } else { index_views(session, keyspace).await? };
    Ok(ordered(&rows).into_iter().filter(|(table, _)| !hidden.contains(table)).collect())
}

/// What a name is in a keyspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Object {
    Table,
    View,
}

/// The views a server builds for its secondary indexes. ScyllaDB implements an index as a view
/// named `<index>_index` of the indexed table: the index is shown with its table, and these views
/// (and their columns) are not objects of the keyspace.
async fn index_views(session: &Session, keyspace: &str) -> Result<Vec<String>, CatalogError> {
    let ks = string_literal(keyspace);
    let indexes = fetch(session, &format!("SELECT index_name, table_name FROM system_schema.indexes WHERE keyspace_name = {ks}")).await?;
    let indexed: Vec<(String, String)> = indexes
        .rows
        .iter()
        .filter_map(|row| Some((format!("{}_index", indexes.text(row, "index_name")?), indexes.text(row, "table_name")?)))
        .collect();
    if indexed.is_empty() {
        return Ok(Vec::new());
    }
    let views = fetch(session, &format!("SELECT view_name, base_table_name FROM system_schema.views WHERE keyspace_name = {ks}")).await?;
    Ok(views
        .rows
        .iter()
        .filter_map(|row| Some((views.text(row, "view_name")?, views.text(row, "base_table_name")?)))
        .filter(|view| indexed.contains(view))
        .map(|(name, _)| name)
        .collect())
}

/// The tables and the materialized views of a keyspace, by name.
pub(crate) async fn objects(session: &Session, keyspace: &str) -> Result<Vec<(String, Object)>, CatalogError> {
    let catalog = catalog(keyspace);
    let ks = string_literal(keyspace);
    let tables = fetch(session, &format!("SELECT table_name FROM {catalog}.tables WHERE keyspace_name = {ks}")).await?;
    let mut objects: Vec<(String, Object)> = tables
        .rows
        .iter()
        .filter_map(|row| Some((tables.text(row, "table_name")?, Object::Table)))
        .collect();
    // Virtual keyspaces have no views, and a server without them (the catalog has no table) says so.
    if !is_virtual(keyspace) {
        let hidden = index_views(session, keyspace).await?;
        let views = fetch(session, &format!("SELECT view_name FROM {catalog}.views WHERE keyspace_name = {ks}")).await?;
        objects.extend(
            views
                .rows
                .iter()
                .filter_map(|row| views.text(row, "view_name"))
                .filter(|name| !hidden.contains(name))
                .map(|name| (name, Object::View)),
        );
    }
    objects.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(objects)
}

/// The names of every keyspace the server has, virtual ones included.
pub(crate) async fn keyspaces(session: &Session) -> Result<Vec<String>, CatalogError> {
    let rows = fetch(session, "SELECT keyspace_name FROM system_schema.keyspaces").await?;
    let mut names: Vec<String> = rows
        .rows
        .iter()
        .filter_map(|row| rows.text(row, "keyspace_name"))
        .collect();
    // A server without virtual keyspaces has no such catalog: nothing to add.
    if let Ok(rows) = fetch(session, "SELECT keyspace_name FROM system_virtual_schema.keyspaces").await {
        names.extend(rows.rows.iter().filter_map(|row| rows.text(row, "keyspace_name")));
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// What a table or view has besides columns.
pub(crate) struct Definition {
    /// One row: the object's.
    pub rows: Rows,
}

impl Definition {
    pub(crate) fn row(&self) -> &Row {
        &self.rows.rows[0]
    }
}

/// The `system_schema.tables` (or `views`) row of one object.
pub(crate) async fn definition(
    session: &Session,
    keyspace: &str,
    name: &str,
    object: Object,
) -> Result<Option<Definition>, CatalogError> {
    let (table, column) = match object {
        Object::Table => ("tables", "table_name"),
        Object::View => ("views", "view_name"),
    };
    let rows = fetch(
        session,
        &format!(
            "SELECT * FROM {}.{table} WHERE keyspace_name = {} AND {column} = {}",
            catalog(keyspace),
            string_literal(keyspace),
            string_literal(name)
        ),
    )
    .await?;
    Ok((!rows.rows.is_empty()).then_some(Definition { rows }))
}

/// Which of the two an existing name is (a table first), `None` when there is no such object.
pub(crate) async fn kind_of(session: &Session, keyspace: &str, name: &str) -> Result<Option<Object>, CatalogError> {
    if definition(session, keyspace, name, Object::Table).await?.is_some() {
        return Ok(Some(Object::Table));
    }
    if !is_virtual(keyspace) && definition(session, keyspace, name, Object::View).await?.is_some() {
        return Ok(Some(Object::View));
    }
    Ok(None)
}

/// The secondary indexes of a table.
pub(crate) async fn indexes(session: &Session, keyspace: &str, table: &str) -> Result<Rows, CatalogError> {
    if is_virtual(keyspace) {
        return Ok(Rows::empty());
    }
    fetch(
        session,
        &format!(
            "SELECT * FROM system_schema.indexes WHERE keyspace_name = {} AND table_name = {}",
            string_literal(keyspace),
            string_literal(table)
        ),
    )
    .await
}

/// The user-defined types, functions or aggregates of a keyspace: `kind` is the catalog table
/// (`types`, `functions`, `aggregates`).
pub(crate) async fn routines(session: &Session, keyspace: &str, catalog_table: &str) -> Result<Rows, CatalogError> {
    if is_virtual(keyspace) {
        return Ok(Rows::empty());
    }
    fetch(
        session,
        &format!(
            "SELECT * FROM system_schema.{catalog_table} WHERE keyspace_name = {}",
            string_literal(keyspace)
        ),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_keyspaces_are_the_servers_own() {
        for name in ["system", "system_schema", "system_auth", "system_distributed", "system_traces", "system_views", "dse_perf"] {
            assert!(is_system(name), "{name}");
        }
        for name in ["shop", "systems", "my_system", "System"] {
            assert!(!is_system(name), "{name}");
        }
        assert!(is_virtual("system_views") && is_virtual("system_virtual_schema") && !is_virtual("system"));
        assert_eq!(catalog("system_views"), "system_virtual_schema");
        assert_eq!(catalog("shop"), "system_schema");
    }

    #[test]
    fn a_column_says_its_role_in_the_key() {
        let column = |kind, ascending| Column {
            name: "c".into(),
            cql_type: "int".into(),
            ty: Ty::Int,
            kind,
            ascending,
        };
        assert_eq!(column(Kind::Partition, true).role().as_deref(), Some("partition key"));
        assert_eq!(column(Kind::Clustering, false).role().as_deref(), Some("clustering key DESC"));
        assert_eq!(column(Kind::Clustering, true).role().as_deref(), Some("clustering key ASC"));
        assert_eq!(column(Kind::Static, true).role().as_deref(), Some("static (read-only)"));
        assert_eq!(column(Kind::Regular, true).role(), None);
        assert!(Kind::parse("partition_key").is_key() && Kind::parse("clustering").is_key());
        assert!(!Kind::parse("regular").is_key() && !Kind::parse("static").is_key());
    }
}
