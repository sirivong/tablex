//! `describe_object`: the Properties/DDL data of one index, data stream or alias.
//!
//! Request: a `SqlObjectRef` (`object` required; `database` is the cluster and is not checked).
//! Response: a serialized `engine_driver_api::sql::TableProperties`:
//!
//! * `columns`: the fields of the mapping (see `mapping`), types as the mapping names them.
//! * `keys`: one primary key, `_id`: the identity of a document, which a `_search` request returns
//!   as its first column and which edits address. It is not a column of the table (SQL cannot
//!   select it on Elasticsearch).
//! * `foreign_keys`, `indexes`, `references`, `triggers`: empty.
//! * `ddl`: for an index, the `PUT` request (shards, replicas, analysis, mappings) that creates
//!   one like it, as a console request; absent for an alias or a data stream.
//!
//! A request that carries a `kind` is a `SchemaObjectRef`: the server has no such objects
//! (`describe.bad_request`).

use crate::http::{Area, HttpError};
use crate::mapping::{self, Field};
use crate::EsConnection;
use engine_driver_kit::api::sql::{
    ConstraintKind, SchemaObjectRef, SqlObjectRef, TableConstraint, TableProperties,
};
use engine_driver_kit::BackendError;
use serde_json::{json, Map, Value};

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("describe.bad_request", message)
}

fn failed(error: HttpError) -> BackendError {
    error.into_backend(Area::Describe, false)
}

pub(crate) fn describe_object(
    connection: &EsConnection,
    request: &Value,
) -> Result<Value, BackendError> {
    connection.check_open(Area::Describe)?;
    if request.get("kind").is_some() {
        let object: SchemaObjectRef = serde_json::from_value(request.clone())
            .map_err(|error| bad_request(format!("request is not a SchemaObjectRef: {error}")))?;
        return Err(bad_request(format!(
            "{} has no `{}` objects",
            connection.client.info.flavor.name(),
            object.kind.as_str()
        )));
    }
    let object: SqlObjectRef = serde_json::from_value(request.clone())
        .map_err(|error| bad_request(format!("request is not a SqlObjectRef: {error}")))?;
    if object.object.is_empty() {
        return Err(bad_request("missing object"));
    }
    mapping::segment(&object.object).map_err(bad_request)?;
    let client = &connection.client;
    let fields = mapping::load(client, &object.object).map_err(failed)?.ok_or_else(|| {
        BackendError::with_code(
            "describe.not_found",
            format!("`{}` does not exist", object.object),
        )
    })?;
    let ddl = ddl(connection, &object.object);
    serde_json::to_value(properties(&fields, ddl))
        .map_err(|error| BackendError::new(error.to_string()))
}

fn properties(fields: &[Field], ddl: Option<String>) -> TableProperties {
    TableProperties {
        columns: fields.iter().map(Field::column).collect(),
        keys: Some(vec![TableConstraint {
            name: "_id".into(),
            kind: ConstraintKind::PrimaryKey,
            columns: vec!["_id".into()],
            definition: Some("the document id: not a field, returned by a _search request".into()),
        }]),
        foreign_keys: Some(Vec::new()),
        indexes: Some(Vec::new()),
        references: Some(Vec::new()),
        triggers: Some(Vec::new()),
        ddl,
    }
}

/// `PUT /name` with the settings and mappings of the index, or `None` for anything that is not
/// one concrete index (an alias, a data stream) or that the server refuses to show.
fn ddl(connection: &EsConnection, name: &str) -> Option<String> {
    let path = format!("/{}", mapping::segment(name).ok()?);
    let reply = connection.client.meta("GET", &path, None).ok()?;
    ddl_of(name, &reply)
}

pub(crate) fn ddl_of(name: &str, reply: &Value) -> Option<String> {
    let index = reply.as_object().filter(|map| map.len() == 1)?.get(name)?;
    let settings = index.get("settings").and_then(|settings| settings.get("index"));
    let mut kept = Map::new();
    for key in ["number_of_shards", "number_of_replicas", "analysis"] {
        if let Some(value) = settings.and_then(|settings| settings.get(key)) {
            // Shard counts come as strings; the request takes numbers.
            let value = match value.as_str().and_then(|text| text.parse::<u64>().ok()) {
                Some(number) => json!(number),
                None => value.clone(),
            };
            kept.insert(key.to_owned(), value);
        }
    }
    let mut body = Map::new();
    if !kept.is_empty() {
        body.insert("settings".into(), Value::Object(kept));
    }
    body.insert(
        "mappings".into(),
        index.get("mappings").cloned().unwrap_or_else(|| json!({})),
    );
    let pretty = serde_json::to_string_pretty(&Value::Object(body)).ok()?;
    Some(format!("PUT /{name}\n{pretty}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_properties_name_the_document_id_as_the_key() {
        let fields = vec![
            Field { name: "name".into(), ty: "text".into(), multi: false },
            Field { name: "name.keyword".into(), ty: "keyword".into(), multi: true },
        ];
        let properties = properties(&fields, None);
        assert_eq!(properties.columns.len(), 2);
        assert!(properties.columns.iter().all(|column| !column.primary_key));
        let keys = properties.keys.unwrap();
        assert_eq!((keys[0].kind, keys[0].columns.as_slice()), (ConstraintKind::PrimaryKey, ["_id".to_owned()].as_slice()));
        assert_eq!(properties.indexes, Some(Vec::new()));
    }

    #[test]
    fn the_ddl_of_an_index_is_the_put_request_that_makes_one_like_it() {
        let reply = json!({"orders": {
            "aliases": {},
            "mappings": {"properties": {"qty": {"type": "integer"}}},
            "settings": {"index": {"number_of_shards": "1", "number_of_replicas": "2", "uuid": "x", "creation_date": "1"}}
        }});
        let ddl = ddl_of("orders", &reply).unwrap();
        assert!(ddl.starts_with("PUT /orders\n{"), "{ddl}");
        let body: Value = serde_json::from_str(ddl.split_once('\n').unwrap().1).unwrap();
        assert_eq!(body["settings"], json!({"number_of_shards": 1, "number_of_replicas": 2}));
        assert_eq!(body["mappings"]["properties"]["qty"]["type"], "integer");
        // An alias (the reply is keyed by the concrete index) has none.
        assert_eq!(ddl_of("recent", &reply), None);
        assert_eq!(ddl_of("a", &json!({"a": {}, "b": {}})), None);
    }
}
