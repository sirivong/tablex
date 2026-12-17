//! `describe_object`: the Properties/DDL data of one table, view, type, function or aggregate.
//!
//! Request: a `SqlObjectRef` (`database` = the keyspace, defaulting to the URI's; `object`
//! required). Response: a serialized `engine_driver_api::sql::TableProperties`:
//!
//! * `columns`: the columns in CQL's order, with their CQL types; the primary key columns are
//!   `primary_key` and not nullable.
//! * `keys`: the one `PRIMARY KEY`, its columns partition key first, and its definition
//!   (`PRIMARY KEY ((tenant), id)`) which says where the partition key ends.
//! * `indexes`: the secondary indexes (`system_schema.indexes`), with the `CREATE INDEX` statement.
//! * `foreign_keys`, `references`, `triggers`: empty (CQL has none of them as constraints).
//! * `ddl`: `DESCRIBE` of the server when it has one (Cassandra 5, recent ScyllaDB), else the
//!   statement rebuilt from `system_schema` (`CREATE TABLE` with its options, `CREATE MATERIALIZED
//!   VIEW`, then the table's `CREATE INDEX` statements). The two read the same catalog; the
//!   rebuilt one lists the options the server reports, in the server's column order.
//!
//! A request that carries a `kind` is a `SchemaObjectRef`: `materialized_view`, `type` or
//! `function` (`identity: aggregate` for an aggregate, `arguments` to pick one overload), and the
//! response is the `CREATE` statement as a `SchemaObjectSource`.

use crate::cql::{display_ident, string_literal};
use crate::errors::Area;
use crate::navigator::details_of;
use crate::schema::{self, Column, Definition, Kind, Object, Rows};
use crate::CassConnection;
use engine_driver_kit::api::sql::{
    ConstraintKind, SchemaObjectKind, SchemaObjectRef, SchemaObjectSource, SqlObjectRef, TableConstraint, TableIndex,
    TableProperties,
};
use engine_driver_kit::BackendError;
use scylla::statement::Statement;
use scylla::value::CqlValue;
use serde_json::Value;
use std::fmt::Write;
use std::sync::atomic::Ordering;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("describe.bad_request", message)
}

fn not_found(keyspace: &str, object: &str) -> BackendError {
    BackendError::with_code(
        "describe.not_found",
        format!("`{keyspace}`.`{object}` does not exist"),
    )
}

fn failed(error: String) -> BackendError {
    BackendError::with_code("describe.failed", error)
}

pub(crate) fn describe_object(connection: &CassConnection, request: &Value) -> Result<Value, BackendError> {
    connection.check_open(Area::Describe)?;
    let keyspace_of = |keyspace: Option<String>| {
        keyspace
            .filter(|keyspace| !keyspace.is_empty())
            .or_else(|| connection.settings.keyspace.clone())
            .ok_or_else(|| bad_request("the object needs a keyspace"))
    };
    if request.get("kind").is_some() {
        let object: SchemaObjectRef = serde_json::from_value(request.clone())
            .map_err(|error| bad_request(format!("request is not a SchemaObjectRef: {error}")))?;
        let keyspace = keyspace_of(object.database.clone())?;
        let source = routine_source(connection, &keyspace, &object)?;
        return serde_json::to_value(SchemaObjectSource { source }).map_err(|error| BackendError::new(error.to_string()));
    }
    let object: SqlObjectRef = serde_json::from_value(request.clone())
        .map_err(|error| bad_request(format!("request is not a SqlObjectRef: {error}")))?;
    if object.object.is_empty() {
        return Err(bad_request("missing object"));
    }
    let keyspace = keyspace_of(object.database)?;
    let properties = load(connection, &keyspace, &object.object)?;
    serde_json::to_value(properties).map_err(|error| BackendError::new(error.to_string()))
}

/// `CREATE ...` of a materialized view, type, function or aggregate.
fn routine_source(connection: &CassConnection, keyspace: &str, object: &SchemaObjectRef) -> Result<String, BackendError> {
    let session = &connection.session;
    match object.kind {
        SchemaObjectKind::MaterializedView => {
            let found = connection
                .bounded(Area::Describe, schema::definition(session, keyspace, &object.name, Object::View))?
                .map_err(failed)?;
            let definition = found.ok_or_else(|| not_found(keyspace, &object.name))?;
            let columns = connection
                .bounded(Area::Describe, schema::columns(session, keyspace, &object.name))?
                .map_err(failed)?;
            Ok(server_describe(connection, "MATERIALIZED VIEW", keyspace, &object.name)
                .unwrap_or_else(|| view_ddl(keyspace, &object.name, &definition, &columns)))
        }
        SchemaObjectKind::Type => {
            let rows = connection
                .bounded(Area::Describe, schema::routines(session, keyspace, "types"))?
                .map_err(failed)?;
            let row = rows
                .rows
                .iter()
                .find(|row| rows.text(row, "type_name").as_deref() == Some(object.name.as_str()))
                .ok_or_else(|| not_found(keyspace, &object.name))?;
            Ok(server_describe(connection, "TYPE", keyspace, &object.name).unwrap_or_else(|| type_ddl(keyspace, &rows, row)))
        }
        SchemaObjectKind::Function => {
            let aggregate = object.identity.as_deref() == Some("aggregate");
            let (table, name_column) = if aggregate {
                ("aggregates", "aggregate_name")
            } else {
                ("functions", "function_name")
            };
            let rows = connection
                .bounded(Area::Describe, schema::routines(session, keyspace, table))?
                .map_err(failed)?;
            let row = rows
                .rows
                .iter()
                .find(|row| {
                    rows.text(row, name_column).as_deref() == Some(object.name.as_str())
                        && object
                            .arguments
                            .as_ref()
                            .is_none_or(|arguments| *arguments == rows.texts(row, "argument_types").join(", "))
                })
                .ok_or_else(|| not_found(keyspace, &object.name))?;
            Ok(if aggregate {
                aggregate_ddl(keyspace, &rows, row)
            } else {
                function_ddl(keyspace, &rows, row)
            })
        }
        other => Err(bad_request(format!("Cassandra has no `{}` objects", other.as_str()))),
    }
}

/// The server's own `DESCRIBE`, when it has one: its `create_statement`. `None` for a server
/// without the statement (asked once, remembered) or when it did not answer.
fn server_describe(connection: &CassConnection, what: &str, keyspace: &str, name: &str) -> Option<String> {
    if connection.server_describe.load(Ordering::Relaxed) == 2 {
        return None;
    }
    let cql = format!(
        "DESCRIBE {what} {}",
        crate::cql::qualified(keyspace, name)
    );
    let outcome = connection.bounded(Area::Describe, async {
        connection.session.query_unpaged(Statement::new(cql), &[]).await
    });
    match outcome {
        Ok(Ok(result)) => {
            let rows = result.into_rows_result().ok()?;
            let names: Vec<String> = rows.column_specs().iter().map(|spec| spec.name().to_owned()).collect();
            let at = names.iter().position(|name| name == "create_statement")?;
            let mut parts: Vec<String> = Vec::new();
            for row in rows.rows::<scylla::value::Row>().ok()? {
                if let Some(CqlValue::Text(text)) = row.ok()?.columns.get(at)? {
                    parts.push(text.clone());
                }
            }
            connection.server_describe.store(1, Ordering::Relaxed);
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        }
        // The server does not know the statement: do not ask again.
        Ok(Err(scylla::errors::ExecutionError::LastAttemptError(scylla::errors::RequestAttemptError::DbError(
            scylla::errors::DbError::SyntaxError | scylla::errors::DbError::Invalid,
            _,
        )))) => {
            connection.server_describe.store(2, Ordering::Relaxed);
            None
        }
        _ => None,
    }
}

fn load(connection: &CassConnection, keyspace: &str, object: &str) -> Result<TableProperties, BackendError> {
    let session = &connection.session;
    let area = Area::Describe;
    let kind = connection
        .bounded(area, schema::kind_of(session, keyspace, object))?
        .map_err(failed)?
        .ok_or_else(|| not_found(keyspace, object))?;
    let columns = connection
        .bounded(area, schema::columns(session, keyspace, object))?
        .map_err(failed)?;
    let definition = connection
        .bounded(area, schema::definition(session, keyspace, object, kind))?
        .map_err(failed)?
        .ok_or_else(|| not_found(keyspace, object))?;
    let index_rows = match kind {
        Object::Table => connection
            .bounded(area, schema::indexes(session, keyspace, object))?
            .map_err(failed)?,
        Object::View => Rows::empty(),
    };
    let key_columns: Vec<&Column> = columns.iter().filter(|column| column.kind.is_key()).collect();
    let keys = (!key_columns.is_empty()).then(|| TableConstraint {
        name: "PRIMARY KEY".into(),
        kind: ConstraintKind::PrimaryKey,
        columns: key_columns.iter().map(|column| column.name.clone()).collect(),
        definition: Some(primary_key(&columns)),
    });
    let indexes: Vec<TableIndex> = index_rows
        .rows
        .iter()
        .filter_map(|row| {
            let name = index_rows.text(row, "index_name")?;
            let options = index_rows.map(row, "options");
            let target = options
                .iter()
                .find(|(key, _)| key == "target")
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
            Some(TableIndex {
                columns: vec![target_column(&target)],
                unique: false,
                primary: false,
                method: index_rows.text(row, "kind").map(|kind| kind.to_lowercase()),
                definition: Some(index_ddl(keyspace, object, &index_rows, row)),
                name,
            })
        })
        .collect();
    let mut ddl = match kind {
        Object::Table => server_describe(connection, "TABLE", keyspace, object)
            .unwrap_or_else(|| table_ddl(keyspace, object, &definition, &columns, &index_rows)),
        Object::View => server_describe(connection, "MATERIALIZED VIEW", keyspace, object)
            .unwrap_or_else(|| view_ddl(keyspace, object, &definition, &columns)),
    };
    if ddl.trim().is_empty() {
        ddl = String::new();
    }
    Ok(TableProperties {
        columns: columns.iter().map(details_of).collect(),
        keys: Some(keys.into_iter().collect()),
        foreign_keys: Some(Vec::new()),
        indexes: Some(indexes),
        references: Some(Vec::new()),
        triggers: Some(Vec::new()),
        ddl: Some(ddl).filter(|ddl| !ddl.is_empty()),
    })
}

/// The column an index target (`col`, `values(col)`, `keys(col)`, `entries(col)`, `full(col)`) names.
fn target_column(target: &str) -> String {
    match (target.find('('), target.rfind(')')) {
        (Some(open), Some(close)) if open < close => target[open + 1..close].trim_matches('"').to_owned(),
        _ => target.trim_matches('"').to_owned(),
    }
}

/// `PRIMARY KEY ((a, b), c, d)`.
fn primary_key(columns: &[Column]) -> String {
    let names = |kind: Kind| -> Vec<String> {
        columns
            .iter()
            .filter(|column| column.kind == kind)
            .map(|column| display_ident(&column.name))
            .collect()
    };
    let (partition, clustering) = (names(Kind::Partition), names(Kind::Clustering));
    let mut text = if partition.len() == 1 {
        format!("PRIMARY KEY ({}", partition[0])
    } else {
        format!("PRIMARY KEY (({})", partition.join(", "))
    };
    for name in clustering {
        text.push_str(", ");
        text.push_str(&name);
    }
    text.push(')');
    text
}

fn clustering_order(columns: &[Column]) -> Option<String> {
    let order: Vec<String> = columns
        .iter()
        .filter(|column| column.kind == Kind::Clustering)
        .map(|column| format!("{} {}", display_ident(&column.name), if column.ascending { "ASC" } else { "DESC" }))
        .collect();
    (!order.is_empty()).then(|| order.join(", "))
}

/// A table option's value as CQL writes it; `None` for a value that is not an option.
fn option_value(value: &CqlValue) -> Option<String> {
    Some(match value {
        CqlValue::Text(text) | CqlValue::Ascii(text) => string_literal(text),
        CqlValue::Boolean(flag) => flag.to_string(),
        CqlValue::Int(number) => number.to_string(),
        CqlValue::BigInt(number) => number.to_string(),
        CqlValue::Double(number) => number.to_string(),
        CqlValue::Float(number) => number.to_string(),
        CqlValue::Map(entries) => {
            let mut text = String::from("{");
            for (index, (key, value)) in entries.iter().enumerate() {
                if index > 0 {
                    text.push_str(", ");
                }
                let literal = |value: &CqlValue| match value {
                    CqlValue::Text(text) | CqlValue::Ascii(text) => Some(string_literal(text)),
                    _ => None,
                };
                let _ = write!(text, "{}: {}", literal(key)?, literal(value)?);
            }
            text.push('}');
            text
        }
        _ => return None,
    })
}

/// What the catalog row says besides names and keys, as `WITH` options.
fn options(definition: &Definition) -> Vec<String> {
    const NOT_OPTIONS: [&str; 12] = [
        "keyspace_name", "table_name", "view_name", "base_table_id", "base_table_name", "id", "flags", "extensions",
        "where_clause", "include_all_columns", "cdc", "dclocal_read_repair_chance",
    ];
    definition
        .rows
        .cells(definition.row())
        .filter(|(name, _)| !NOT_OPTIONS.contains(name))
        .filter_map(|(name, value)| Some(format!("{name} = {}", option_value(value?)?)))
        .collect()
}

fn column_lines(columns: &[Column]) -> Vec<String> {
    columns
        .iter()
        .map(|column| {
            format!(
                "{} {}{}",
                display_ident(&column.name),
                column.cql_type,
                if column.kind == Kind::Static { " static" } else { "" }
            )
        })
        .collect()
}

fn with_clause(columns: &[Column], definition: &Definition) -> String {
    let mut clauses: Vec<String> = Vec::new();
    if let Some(order) = clustering_order(columns) {
        clauses.push(format!("CLUSTERING ORDER BY ({order})"));
    }
    clauses.extend(options(definition));
    if clauses.is_empty() {
        String::new()
    } else {
        format!(" WITH {}", clauses.join("\n    AND "))
    }
}

pub(crate) fn table_ddl(keyspace: &str, table: &str, definition: &Definition, columns: &[Column], indexes: &Rows) -> String {
    let mut lines = column_lines(columns);
    lines.push(primary_key(columns));
    let mut ddl = format!(
        "CREATE TABLE {}.{} (\n    {}\n){};",
        display_ident(keyspace),
        display_ident(table),
        lines.join(",\n    "),
        with_clause(columns, definition)
    );
    for row in &indexes.rows {
        ddl.push_str("\n\n");
        ddl.push_str(&index_ddl(keyspace, table, indexes, row));
    }
    ddl
}

pub(crate) fn view_ddl(keyspace: &str, view: &str, definition: &Definition, columns: &[Column]) -> String {
    let rows = &definition.rows;
    let base = rows.text(definition.row(), "base_table_name").unwrap_or_default();
    let selection = if rows.flag(definition.row(), "include_all_columns") == Some(true) {
        "*".to_owned()
    } else {
        columns.iter().map(|column| display_ident(&column.name)).collect::<Vec<_>>().join(", ")
    };
    format!(
        "CREATE MATERIALIZED VIEW {}.{} AS\n    SELECT {selection}\n    FROM {}.{}\n    WHERE {}\n    {}{};",
        display_ident(keyspace),
        display_ident(view),
        display_ident(keyspace),
        display_ident(&base),
        rows.text(definition.row(), "where_clause").unwrap_or_default(),
        primary_key(columns),
        with_clause(columns, definition)
    )
}

pub(crate) fn index_ddl(keyspace: &str, table: &str, rows: &Rows, row: &scylla::value::Row) -> String {
    let name = rows.text(row, "index_name").unwrap_or_default();
    let options = rows.map(row, "options");
    let target = options
        .iter()
        .find(|(key, _)| key == "target")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    // The target is `col` or `values(col)`; a column name that needs quotes is written back in them.
    let target = match (target.find('('), target.rfind(')')) {
        (Some(open), Some(close)) if open < close => {
            format!("{}({})", &target[..open], display_ident(target[open + 1..close].trim_matches('"')))
        }
        _ => display_ident(target.trim_matches('"')),
    };
    let custom = rows.text(row, "kind").as_deref() == Some("CUSTOM");
    let mut ddl = format!(
        "CREATE {}INDEX {} ON {}.{} ({target})",
        if custom { "CUSTOM " } else { "" },
        display_ident(&name),
        display_ident(keyspace),
        display_ident(table)
    );
    if custom {
        if let Some((_, class)) = options.iter().find(|(key, _)| key == "class_name") {
            let _ = write!(ddl, " USING {}", string_literal(class));
        }
        let rest: Vec<String> = options
            .iter()
            .filter(|(key, _)| key != "target" && key != "class_name")
            .map(|(key, value)| format!("{}: {}", string_literal(key), string_literal(value)))
            .collect();
        if !rest.is_empty() {
            let _ = write!(ddl, " WITH OPTIONS = {{{}}}", rest.join(", "));
        }
    }
    ddl.push(';');
    ddl
}

fn type_ddl(keyspace: &str, rows: &Rows, row: &scylla::value::Row) -> String {
    let names = rows.texts(row, "field_names");
    let types = rows.texts(row, "field_types");
    let fields: Vec<String> = names
        .iter()
        .zip(&types)
        .map(|(name, ty)| format!("{} {ty}", display_ident(name)))
        .collect();
    format!(
        "CREATE TYPE {}.{} (\n    {}\n);",
        display_ident(keyspace),
        display_ident(&rows.text(row, "type_name").unwrap_or_default()),
        fields.join(",\n    ")
    )
}

/// A `$$`-quoted body, or a `'`-quoted one when the body holds `$$`.
fn body_literal(body: &str) -> String {
    if body.contains("$$") {
        string_literal(body)
    } else {
        format!("$${body}$$")
    }
}

fn function_ddl(keyspace: &str, rows: &Rows, row: &scylla::value::Row) -> String {
    let names = rows.texts(row, "argument_names");
    let types = rows.texts(row, "argument_types");
    let arguments: Vec<String> = names
        .iter()
        .zip(&types)
        .map(|(name, ty)| format!("{} {ty}", display_ident(name)))
        .collect();
    format!(
        "CREATE OR REPLACE FUNCTION {}.{} ({})\n    {} ON NULL INPUT\n    RETURNS {}\n    LANGUAGE {}\n    AS {};",
        display_ident(keyspace),
        display_ident(&rows.text(row, "function_name").unwrap_or_default()),
        arguments.join(", "),
        if rows.flag(row, "called_on_null_input") == Some(true) { "CALLED" } else { "RETURNS NULL" },
        rows.text(row, "return_type").unwrap_or_default(),
        rows.text(row, "language").unwrap_or_default(),
        body_literal(&rows.text(row, "body").unwrap_or_default())
    )
}

fn aggregate_ddl(keyspace: &str, rows: &Rows, row: &scylla::value::Row) -> String {
    let mut ddl = format!(
        "CREATE OR REPLACE AGGREGATE {}.{} ({})\n    SFUNC {}\n    STYPE {}",
        display_ident(keyspace),
        display_ident(&rows.text(row, "aggregate_name").unwrap_or_default()),
        rows.texts(row, "argument_types").join(", "),
        display_ident(&rows.text(row, "state_func").unwrap_or_default()),
        rows.text(row, "state_type").unwrap_or_default()
    );
    if let Some(finalize) = rows.text(row, "final_func") {
        let _ = write!(ddl, "\n    FINALFUNC {}", display_ident(&finalize));
    }
    if let Some(initial) = rows.text(row, "initcond") {
        let _ = write!(ddl, "\n    INITCOND {initial}");
    }
    ddl.push(';');
    ddl
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Ty;
    use scylla::value::Row;

    fn column(name: &str, cql_type: &str, kind: Kind, ascending: bool) -> Column {
        Column {
            name: name.into(),
            cql_type: cql_type.into(),
            ty: Ty::parse(cql_type),
            kind,
            ascending,
        }
    }

    fn definition(cells: Vec<(&str, Option<CqlValue>)>) -> Definition {
        Definition {
            rows: Rows::of(
                cells.iter().map(|(name, _)| (*name).to_owned()).collect(),
                vec![Row {
                    columns: cells.iter().map(|(_, value)| value.clone()).collect(),
                }],
            ),
        }
    }

    fn text(value: &str) -> Option<CqlValue> {
        Some(CqlValue::Text(value.into()))
    }

    fn map(entries: &[(&str, &str)]) -> Option<CqlValue> {
        Some(CqlValue::Map(
            entries
                .iter()
                .map(|(key, value)| (CqlValue::Text((*key).into()), CqlValue::Text((*value).into())))
                .collect(),
        ))
    }

    fn orders() -> Vec<Column> {
        vec![
            column("tenant", "int", Kind::Partition, true),
            column("region", "text", Kind::Partition, true),
            column("placed", "timestamp", Kind::Clustering, false),
            column("id", "uuid", Kind::Clustering, true),
            column("Note", "text", Kind::Regular, true),
            column("total", "decimal", Kind::Static, true),
        ]
    }

    #[test]
    fn the_primary_key_says_where_the_partition_key_ends() {
        assert_eq!(primary_key(&orders()), "PRIMARY KEY ((tenant, region), placed, id)");
        assert_eq!(
            primary_key(&[column("a", "int", Kind::Partition, true)]),
            "PRIMARY KEY (a)"
        );
        assert_eq!(
            primary_key(&[column("a", "int", Kind::Partition, true), column("Order", "int", Kind::Clustering, true)]),
            "PRIMARY KEY (a, \"Order\")"
        );
    }

    #[test]
    fn a_table_is_rebuilt_with_its_options_in_the_servers_order() {
        let definition = definition(vec![
            ("keyspace_name", text("shop")),
            ("table_name", text("orders")),
            ("bloom_filter_fp_chance", Some(CqlValue::Double(0.01))),
            ("caching", map(&[("keys", "ALL"), ("rows_per_partition", "NONE")])),
            ("comment", text("it's")),
            ("default_time_to_live", Some(CqlValue::Int(0))),
            ("flags", Some(CqlValue::Set(vec![CqlValue::Text("compound".into())]))),
            ("id", None),
            ("memtable", None),
            ("incremental_backups", Some(CqlValue::Boolean(true))),
        ]);
        let ddl = table_ddl("shop", "orders", &definition, &orders(), &Rows::empty());
        assert_eq!(
            ddl,
            "CREATE TABLE shop.orders (\n    tenant int,\n    region text,\n    placed timestamp,\n    id uuid,\n    \"Note\" text,\n    total decimal static,\n    PRIMARY KEY ((tenant, region), placed, id)\n) WITH CLUSTERING ORDER BY (placed DESC, id ASC)\n    AND bloom_filter_fp_chance = 0.01\n    AND caching = {'keys': 'ALL', 'rows_per_partition': 'NONE'}\n    AND comment = 'it''s'\n    AND default_time_to_live = 0\n    AND incremental_backups = true;"
        );
        // No clustering column and no option: no WITH.
        let plain = table_ddl("Shop", "t", &self::definition(vec![("keyspace_name", text("Shop"))]), &[column("a", "int", Kind::Partition, true)], &Rows::empty());
        assert_eq!(plain, "CREATE TABLE \"Shop\".t (\n    a int,\n    PRIMARY KEY (a)\n);");
    }

    #[test]
    fn a_view_is_rebuilt_from_its_base_and_where_clause() {
        let definition = definition(vec![
            ("keyspace_name", text("shop")),
            ("view_name", text("by_city")),
            ("base_table_name", text("orders")),
            ("include_all_columns", Some(CqlValue::Boolean(false))),
            ("where_clause", text("city IS NOT NULL AND id IS NOT NULL")),
            ("comment", text("")),
        ]);
        let columns = vec![column("city", "text", Kind::Partition, true), column("id", "uuid", Kind::Clustering, true)];
        assert_eq!(
            view_ddl("shop", "by_city", &definition, &columns),
            "CREATE MATERIALIZED VIEW shop.by_city AS\n    SELECT city, id\n    FROM shop.orders\n    WHERE city IS NOT NULL AND id IS NOT NULL\n    PRIMARY KEY (city, id) WITH CLUSTERING ORDER BY (id ASC)\n    AND comment = '';"
        );
    }

    #[test]
    fn indexes_types_functions_and_aggregates_are_rebuilt() {
        let indexes = Rows::of(
            vec!["index_name".into(), "kind".into(), "options".into()],
            vec![
                Row { columns: vec![Some(CqlValue::Text("orders_note".into())), Some(CqlValue::Text("COMPOSITES".into())), map(&[("target", "values(\"Note\")")])] },
                Row { columns: vec![Some(CqlValue::Text("orders_sai".into())), Some(CqlValue::Text("CUSTOM".into())), map(&[("class_name", "org.apache.cassandra.index.sai.StorageAttachedIndex"), ("target", "total"), ("case_sensitive", "false")])] },
            ],
        );
        assert_eq!(
            index_ddl("shop", "orders", &indexes, &indexes.rows[0]),
            "CREATE INDEX orders_note ON shop.orders (values(\"Note\"));"
        );
        assert_eq!(
            index_ddl("shop", "orders", &indexes, &indexes.rows[1]),
            "CREATE CUSTOM INDEX orders_sai ON shop.orders (total) USING 'org.apache.cassandra.index.sai.StorageAttachedIndex' WITH OPTIONS = {'case_sensitive': 'false'};"
        );
        assert_eq!(target_column("values(\"Note\")"), "Note");
        assert_eq!(target_column("keys(m)"), "m");
        assert_eq!(target_column("plain"), "plain");

        let types = Rows::of(
            vec!["type_name".into(), "field_names".into(), "field_types".into()],
            vec![Row { columns: vec![
                Some(CqlValue::Text("address".into())),
                Some(CqlValue::List(vec![CqlValue::Text("street".into()), CqlValue::Text("zip".into())])),
                Some(CqlValue::List(vec![CqlValue::Text("text".into()), CqlValue::Text("int".into())])),
            ] }],
        );
        assert_eq!(type_ddl("shop", &types, &types.rows[0]), "CREATE TYPE shop.address (\n    street text,\n    zip int\n);");

        let functions = Rows::of(
            vec!["function_name".into(), "argument_names".into(), "argument_types".into(), "body".into(), "called_on_null_input".into(), "language".into(), "return_type".into()],
            vec![Row { columns: vec![
                Some(CqlValue::Text("plus".into())),
                Some(CqlValue::List(vec![CqlValue::Text("a".into()), CqlValue::Text("b".into())])),
                Some(CqlValue::List(vec![CqlValue::Text("int".into()), CqlValue::Text("int".into())])),
                text("return a + b;"),
                Some(CqlValue::Boolean(false)),
                text("java"),
                text("int"),
            ] }],
        );
        assert_eq!(
            function_ddl("shop", &functions, &functions.rows[0]),
            "CREATE OR REPLACE FUNCTION shop.plus (a int, b int)\n    RETURNS NULL ON NULL INPUT\n    RETURNS int\n    LANGUAGE java\n    AS $$return a + b;$$;"
        );
        assert_eq!(body_literal("a $$ b"), "'a $$ b'");

        let aggregates = Rows::of(
            vec!["aggregate_name".into(), "argument_types".into(), "state_func".into(), "state_type".into(), "final_func".into(), "initcond".into()],
            vec![Row { columns: vec![
                Some(CqlValue::Text("total".into())),
                Some(CqlValue::List(vec![CqlValue::Text("int".into())])),
                text("plus"),
                text("int"),
                None,
                text("0"),
            ] }],
        );
        assert_eq!(
            aggregate_ddl("shop", &aggregates, &aggregates.rows[0]),
            "CREATE OR REPLACE AGGREGATE shop.total (int)\n    SFUNC plus\n    STYPE int\n    INITCOND 0;"
        );
    }
}
