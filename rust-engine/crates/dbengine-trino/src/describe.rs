//! `describe_object`: the Properties/DDL data of one table, view or materialized view.
//!
//! Request: a `SqlObjectRef` (`database` = catalog and `schema`, each defaulting to the URI's;
//! `object` required). Response: a serialized `engine_driver_api::sql::TableProperties`:
//!
//! * `columns`: `information_schema.columns` (type as Trino prints it, nullability, default,
//!   comment). Trino reports no primary key, so none is `primary_key`.
//! * `keys`, `foreign_keys`, `indexes`, `references`, `triggers`: empty (Trino has none).
//! * `ddl`: `SHOW CREATE TABLE`, `SHOW CREATE VIEW` or `SHOW CREATE MATERIALIZED VIEW`, whichever
//!   the object is; absent when the server refuses it (the rest is still there).
//!
//! A request that carries a `kind` is a `SchemaObjectRef`: only `materialized_view` is a kind
//! this server has, and the response is its `SHOW CREATE MATERIALIZED VIEW` as a
//! `SchemaObjectSource`.

use crate::http::{Area, HttpError};
use crate::navigator::column_of;
use crate::sql::{qualified, string_literal};
use crate::TrConnection;
use engine_driver_kit::api::sql::{
    SchemaObjectKind, SchemaObjectRef, SchemaObjectSource, SqlObjectRef, TableProperties,
};
use engine_driver_kit::BackendError;
use serde_json::Value;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("describe.bad_request", message)
}

fn not_found(catalog: &str, schema: &str, object: &str) -> BackendError {
    BackendError::with_code(
        "describe.not_found",
        format!("`{catalog}`.`{schema}`.`{object}` does not exist"),
    )
}

fn failed(error: HttpError) -> BackendError {
    error.into_backend(Area::Describe, false)
}

pub(crate) fn describe_object(
    connection: &TrConnection,
    request: &Value,
) -> Result<Value, BackendError> {
    connection.check_open(Area::Describe)?;
    let initial = &connection.client.initial;
    let place = |catalog: Option<String>, schema: Option<String>| {
        let catalog = catalog
            .filter(|catalog| !catalog.is_empty())
            .or_else(|| initial.catalog.clone());
        let schema = schema
            .filter(|schema| !schema.is_empty())
            .or_else(|| initial.schema.clone());
        match (catalog, schema) {
            (Some(catalog), Some(schema)) => Ok((catalog, schema)),
            _ => Err(bad_request("the object needs a catalog and a schema")),
        }
    };
    if request.get("kind").is_some() {
        let object: SchemaObjectRef = serde_json::from_value(request.clone())
            .map_err(|error| bad_request(format!("request is not a SchemaObjectRef: {error}")))?;
        if object.kind != SchemaObjectKind::MaterializedView {
            return Err(bad_request(format!(
                "Trino has no `{}` objects",
                object.kind.as_str()
            )));
        }
        let (catalog, schema) = place(object.database, object.schema)?;
        let source = show_create(connection, "MATERIALIZED VIEW", &catalog, &schema, &object.name)
            .map_err(|error| {
                if error.is_not_found() || error.error_name() == Some("MATERIALIZED_VIEW_NOT_FOUND") {
                    not_found(&catalog, &schema, &object.name)
                } else {
                    failed(error)
                }
            })?;
        return serde_json::to_value(SchemaObjectSource { source })
            .map_err(|error| BackendError::new(error.to_string()));
    }
    let object: SqlObjectRef = serde_json::from_value(request.clone())
        .map_err(|error| bad_request(format!("request is not a SqlObjectRef: {error}")))?;
    if object.object.is_empty() {
        return Err(bad_request("missing object"));
    }
    let (catalog, schema) = place(object.database, object.schema)?;
    let properties = load(connection, &catalog, &schema, &object.object)?;
    serde_json::to_value(properties).map_err(|error| BackendError::new(error.to_string()))
}

fn show_create(
    connection: &TrConnection,
    kind: &str,
    catalog: &str,
    schema: &str,
    object: &str,
) -> Result<String, HttpError> {
    let sql = format!("SHOW CREATE {kind} {}", qualified(Some(catalog), Some(schema), object));
    let rows = connection.client.rows(&sql, Some(catalog), Some(schema))?;
    Ok(rows
        .first()
        .and_then(|row| row.first())
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned())
}

fn load(
    connection: &TrConnection,
    catalog: &str,
    schema: &str,
    object: &str,
) -> Result<TableProperties, BackendError> {
    let client = &connection.client;
    let mut quoted_catalog = String::new();
    crate::sql::push_ident(&mut quoted_catalog, catalog);
    let (schema_text, object_text) = (string_literal(schema), string_literal(object));
    let types = client
        .rows(
            &format!(
                "SELECT table_type FROM {quoted_catalog}.information_schema.tables \
                 WHERE table_schema = {schema_text} AND table_name = {object_text}"
            ),
            Some(catalog),
            None,
        )
        // A catalog or schema that does not exist has no such object either.
        .or_else(|error| {
            if error.is_not_found() {
                Ok(Vec::new())
            } else {
                Err(error)
            }
        })
        .map_err(failed)?;
    let Some(table_type) = types
        .first()
        .and_then(|row| row.first())
        .and_then(Value::as_str)
    else {
        return Err(not_found(catalog, schema, object));
    };
    let columns = client
        .rows(
            &format!(
                "SELECT column_name, data_type, is_nullable, column_default, comment \
                 FROM {quoted_catalog}.information_schema.columns \
                 WHERE table_schema = {schema_text} AND table_name = {object_text} ORDER BY ordinal_position"
            ),
            Some(catalog),
            None,
        )
        .map_err(failed)?
        .iter()
        .map(|row| column_of(row))
        .collect();
    let is_materialized = table_type != "VIEW"
        && client
            .rows(
                &format!(
                    "SELECT 1 FROM system.metadata.materialized_views \
                     WHERE catalog_name = {} AND schema_name = {schema_text} AND name = {object_text}",
                    string_literal(catalog)
                ),
                Some(catalog),
                None,
            )
            .is_ok_and(|rows| !rows.is_empty());
    let kind = match (table_type == "VIEW", is_materialized) {
        (true, _) => "VIEW",
        (_, true) => "MATERIALIZED VIEW",
        _ => "TABLE",
    };
    let ddl = show_create(connection, kind, catalog, schema, object)
        .ok()
        .filter(|ddl| !ddl.is_empty());
    Ok(TableProperties {
        columns,
        keys: Some(Vec::new()),
        foreign_keys: Some(Vec::new()),
        indexes: Some(Vec::new()),
        references: Some(Vec::new()),
        triggers: Some(Vec::new()),
        ddl,
    })
}
