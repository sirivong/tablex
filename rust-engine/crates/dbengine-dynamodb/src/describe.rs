//! `describe_object`, and `DESCRIBE <table>` of the console.
//!
//! Request: a `SqlObjectRef` (`object` is the table), and `"sample": false` to read no item. Response: `TableProperties`:
//!
//! * `columns`: the keys, then the attributes of a sample of the table (see `schema`); without a sample, the keys of the
//!   table and of its indexes, which is all DynamoDB declares.
//! * `keys`: the primary key, partition key then sort key.
//! * `indexes`: the global and local secondary indexes.
//! * `ddl`: what the table is (status, approximate item count and size, billing, stream, TTL) as
//!   comment lines, then its `CreateTable` request as JSON.

use crate::http::{Area, Client, Retry};
use crate::schema::{self, Column, Index, Keys, Table};
use crate::Connection;
use engine_driver_kit::api::sql::{
    codes, ConstraintKind, SchemaObjectRef, SqlObjectRef, TableColumn, TableConstraint, TableIndex, TableProperties,
};
use engine_driver_kit::BackendError;
use serde_json::{json, Map, Value};

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("describe.bad_request", message)
}

/// The TTL attribute of the table when TTL is on; `None` also when the account may not ask.
pub(crate) fn time_to_live(client: &Client, table: &str, cancelled: &dyn Fn() -> bool) -> Option<String> {
    let reply = client
        .call("DescribeTimeToLive", &json!({ "TableName": table }), Retry::Read, cancelled)
        .ok()?;
    let ttl = &reply.value["TimeToLiveDescription"];
    matches!(ttl["TimeToLiveStatus"].as_str(), Some("ENABLED" | "ENABLING"))
        .then(|| ttl["AttributeName"].as_str().map(str::to_owned))
        .flatten()
}

fn key_text(keys: &Keys) -> String {
    let role = ["partition key", "sort key"];
    keys.attrs()
        .zip(role)
        .map(|(attr, role)| format!("{role} {} ({})", attr.name, attr.tag.label()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn index_text(index: &Index) -> String {
    let kind = if index.global { "global" } else { "local" };
    let state = if index.active { "" } else { ", not active yet" };
    format!("{kind}, {}, projects {}{state}", key_text(&index.keys), index.projection)
}

/// The table as `(property, value)` rows.
pub(crate) fn summary(table: &Table, ttl: Option<&str>) -> Vec<(String, String)> {
    let description = &table.description;
    let mut rows = vec![("table".to_owned(), table.name.clone())];
    let mut row = |property: &str, value: String| rows.push((property.to_owned(), value));
    if let Some(status) = description["TableStatus"].as_str() {
        row("status", status.to_owned());
    }
    row("partition key", format!("{} ({})", table.keys.partition.name, table.keys.partition.tag.label()));
    if let Some(sort) = &table.keys.sort {
        row("sort key", format!("{} ({})", sort.name, sort.tag.label()));
    }
    if let Some(count) = description["ItemCount"].as_u64() {
        row("items (approximate)", format!("{count}, as DynamoDB last counted them (about every six hours)"));
    }
    if let Some(bytes) = description["TableSizeBytes"].as_u64() {
        row("size in bytes (approximate)", bytes.to_string());
    }
    // A table that never chose a billing mode is provisioned.
    let billing = description["BillingModeSummary"]["BillingMode"].as_str().unwrap_or("PROVISIONED");
    row("billing", billing.to_owned());
    let throughput = &description["ProvisionedThroughput"];
    if billing == "PROVISIONED" {
        if let (Some(read), Some(write)) = (throughput["ReadCapacityUnits"].as_u64(), throughput["WriteCapacityUnits"].as_u64()) {
            row("capacity", format!("{read} read, {write} write units"));
        }
    }
    let stream = &description["StreamSpecification"];
    row(
        "stream",
        match stream["StreamEnabled"].as_bool() {
            Some(true) => stream["StreamViewType"].as_str().unwrap_or("enabled").to_owned(),
            _ => "off".to_owned(),
        },
    );
    row("time to live", ttl.map_or_else(|| "off".to_owned(), |attribute| format!("attribute {attribute}")));
    for index in &table.indexes {
        row(&format!("index {}", index.name), index_text(index));
    }
    if let Some(arn) = description["TableArn"].as_str() {
        row("arn", arn.to_owned());
    }
    rows
}

/// The `CreateTable` request that makes a table like this one.
fn create_request(table: &Table) -> Value {
    let description = &table.description;
    let mut request = Map::new();
    for member in ["TableName", "AttributeDefinitions", "KeySchema"] {
        request.insert(member.into(), description[member].clone());
    }
    let billing = description["BillingModeSummary"]["BillingMode"].as_str().unwrap_or("PROVISIONED");
    request.insert("BillingMode".into(), json!(billing));
    let throughput = |value: &Value| {
        json!({
            "ReadCapacityUnits": value["ProvisionedThroughput"]["ReadCapacityUnits"],
            "WriteCapacityUnits": value["ProvisionedThroughput"]["WriteCapacityUnits"],
        })
    };
    if billing == "PROVISIONED" {
        request.insert("ProvisionedThroughput".into(), throughput(description));
    }
    for (member, global) in [("GlobalSecondaryIndexes", true), ("LocalSecondaryIndexes", false)] {
        let indexes: Vec<Value> = description[member]
            .as_array()
            .into_iter()
            .flatten()
            .map(|index| {
                let mut out = json!({
                    "IndexName": index["IndexName"],
                    "KeySchema": index["KeySchema"],
                    "Projection": index["Projection"],
                });
                if global && billing == "PROVISIONED" {
                    out["ProvisionedThroughput"] = throughput(index);
                }
                out
            })
            .collect();
        if !indexes.is_empty() {
            request.insert(member.into(), Value::Array(indexes));
        }
    }
    if description["StreamSpecification"]["StreamEnabled"] == true {
        request.insert("StreamSpecification".into(), description["StreamSpecification"].clone());
    }
    Value::Object(request)
}

fn properties(table: &Table, columns: Vec<Column>, ttl: Option<&str>) -> TableProperties {
    let mut ddl = String::new();
    for (property, value) in summary(table, ttl) {
        // A name may hold a line break nowhere, but a comment must stay a comment.
        ddl.push_str(&format!("-- {property}: {}\n", value.replace(['\r', '\n'], " ")));
    }
    ddl.push_str(&serde_json::to_string_pretty(&create_request(table)).unwrap_or_default());
    TableProperties {
        columns: columns
            .into_iter()
            .map(|column| TableColumn {
                name: column.name,
                data_type: column.label.to_owned(),
                nullable: !column.key,
                primary_key: column.key,
                is_generated: Some(false),
                auto_increment: Some(false),
                ..TableColumn::default()
            })
            .collect(),
        keys: Some(vec![TableConstraint {
            name: "PRIMARY".into(),
            kind: ConstraintKind::PrimaryKey,
            columns: table.keys.names(),
            definition: Some(key_text(&table.keys)),
        }]),
        foreign_keys: Some(Vec::new()),
        indexes: Some(
            table
                .indexes
                .iter()
                .map(|index| TableIndex {
                    name: index.name.clone(),
                    columns: index.keys.names(),
                    unique: false,
                    primary: false,
                    method: Some(if index.global { "global" } else { "local" }.into()),
                    definition: Some(index_text(index)),
                })
                .collect(),
        ),
        references: Some(Vec::new()),
        triggers: Some(Vec::new()),
        ddl: Some(ddl),
    }
}

pub(crate) fn describe_object(connection: &Connection, request: &Value) -> Result<Value, BackendError> {
    connection.check_open(Area::Describe)?;
    if request.get("kind").is_some() {
        let object: SchemaObjectRef = serde_json::from_value(request.clone())
            .map_err(|error| bad_request(format!("request is not a SchemaObjectRef: {error}")))?;
        return Err(bad_request(format!("DynamoDB has no `{}` objects", object.kind.as_str())));
    }
    let object: SqlObjectRef = serde_json::from_value(request.clone())
        .map_err(|error| bad_request(format!("request is not a SqlObjectRef: {error}")))?;
    if object.object.is_empty() {
        return Err(bad_request("missing object"));
    }
    let client = &connection.client;
    let closed = || connection.is_closed();
    let table = schema::load(client, &object.object, &closed).map_err(|error| {
        if error.code() == "ResourceNotFoundException" {
            BackendError::with_code(codes::DESCRIBE_NOT_FOUND, format!("`{}` does not exist", object.object))
        } else {
            error.into_backend(Area::Describe)
        }
    })?;
    // An account that may describe but not read still gets the keys.
    let sample = match request.get("sample").and_then(Value::as_bool) {
        Some(false) => Vec::new(),
        _ => schema::sample(client, &table.name, &closed).unwrap_or_default(),
    };
    let ttl = time_to_live(client, &table.name, &closed);
    serde_json::to_value(properties(&table, schema::columns(&table, &sample), ttl.as_deref()))
        .map_err(|error| BackendError::new(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{columns, test_table};

    #[test]
    fn a_description_without_a_sample_reads_no_item() {
        let described = json!({ "Table": test_table().description }).to_string();
        let ttl = json!({"TimeToLiveDescription": {"TimeToLiveStatus": "ENABLED", "AttributeName": "expires"}}).to_string();
        let items = json!({"Items": [{"pk": {"S": "a"}, "sk": {"N": "1"}, "note": {"S": "x"}}]}).to_string();
        let run = |sample: Option<bool>, replies: Vec<&String>| {
            let replies = replies.into_iter().map(|reply| (200, reply.clone())).collect();
            let (address, server) = crate::http::test_server::serve(replies);
            let connection = Connection::new(Client::new(crate::http::test_server::config(&address)));
            let mut request = json!({"object": "orders"});
            if let Some(sample) = sample {
                request["sample"] = json!(sample);
            }
            let found = describe_object(&connection, &request).expect("described");
            let found: TableProperties = serde_json::from_value(found).expect("properties");
            let asked: Vec<String> = server.join().expect("the server").iter().map(|asked| asked.operation().to_owned()).collect();
            (asked, found)
        };
        let (asked, found) = run(Some(false), vec![&described, &ttl]);
        assert_eq!(asked, ["DescribeTable", "DescribeTimeToLive"]);
        let names: Vec<_> = found.columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(names, ["pk", "sk", "city", "at", "mail"]);
        assert_eq!((found.indexes.expect("indexes").len(), found.ddl.expect("ddl").contains("-- time to live: attribute expires")), (3, true));
        // Left out, the sample is read as before.
        for sample in [None, Some(true)] {
            let (asked, found) = run(sample, vec![&described, &items, &ttl]);
            assert_eq!(asked, ["DescribeTable", "Scan", "DescribeTimeToLive"]);
            assert!(found.columns.iter().any(|column| column.name == "note"));
        }
    }

    #[test]
    fn the_properties_carry_keys_indexes_and_what_the_table_is() {
        let mut table = test_table();
        table.description["ItemCount"] = json!(12);
        table.description["BillingModeSummary"] = json!({"BillingMode": "PAY_PER_REQUEST"});
        table.description["StreamSpecification"] = json!({"StreamEnabled": true, "StreamViewType": "NEW_IMAGE"});
        let properties = properties(&table, columns(&table, &[]), Some("expires"));
        assert_eq!(properties.keys.as_ref().unwrap()[0].columns, ["pk", "sk"]);
        let indexes = properties.indexes.as_ref().unwrap();
        assert_eq!((indexes.len(), indexes[0].name.as_str(), indexes[0].columns.as_slice()), (3, "by_city", ["city".to_owned(), "at".to_owned()].as_slice()));
        assert_eq!(indexes[2].method.as_deref(), Some("local"));
        let ddl = properties.ddl.unwrap();
        for line in [
            "-- items (approximate): 12,",
            "-- billing: PAY_PER_REQUEST",
            "-- stream: NEW_IMAGE",
            "-- time to live: attribute expires",
            "-- index by_mail: global, partition key mail (string), projects KEYS_ONLY",
        ] {
            assert!(ddl.contains(line), "{line}\n{ddl}");
        }
        let request: Value = serde_json::from_str(&ddl[ddl.find('{').unwrap()..]).unwrap();
        assert_eq!(request["TableName"], "orders");
        assert_eq!(request["GlobalSecondaryIndexes"].as_array().unwrap().len(), 2);
        assert!(request.get("ProvisionedThroughput").is_none());
    }
}
