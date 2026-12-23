//! Live tests against a DynamoDB Local of your own (never a real account: the tests create and delete
//! tables and use made-up keys). Ignored by default:
//!
//! ```text
//! docker run -d --name tablex-live-dynamodb -p 127.0.0.1:38111:8000 amazon/dynamodb-local \
//!   -jar DynamoDBLocal.jar -sharedDb -inMemory
//! TABLEX_DYNAMODB_ENDPOINT=http://127.0.0.1:38111 \
//!   cargo test -p dbengine-dynamodb --test live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The SQL contract is covered by the conformance suite (`conformance`); the other tests cover what
//! is DynamoDB's own: types, paging by key, filters, indexes, conditional writes and transactions.

use engine_driver_api::sql::TableProperties;
use engine_driver_api::{
    MutationRequest, MutationResult, NavigatorPage, QueryPage, MISSING_CELLS_METADATA, NEXT_TOKEN_METADATA,
    READ_ONLY_CELLS_METADATA, READ_SUMMARY_METADATA,
};
use engine_driver_conformance::fixtures::DynamoDbFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::{build_release_dylib, run_scenarios};
use engine_driver_host::LoaderError;
use serde_json::{json, Value};
use std::path::Path;

fn endpoint() -> String {
    std::env::var("TABLEX_DYNAMODB_ENDPOINT").expect("set TABLEX_DYNAMODB_ENDPOINT (see the top of this file)")
}

fn uri() -> String {
    format!("dynamodb://local:local@us-east-1?endpoint={}", endpoint())
}

fn load() -> Ctx<'static> {
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_dynamodb", &[])
        .expect("build the driver");
    Ctx::load_bare(&dylib, &uri(), &DynamoDbFixture).expect("load the driver")
}

/// The API itself, past the driver, to set a test up. DynamoDB Local does not check a signature.
fn api(operation: &str, body: Value) -> Result<Value, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    let mut reply = agent
        .post(endpoint())
        .header("x-amz-target", format!("DynamoDB_20120810.{operation}"))
        .header("content-type", "application/x-amz-json-1.0")
        .header("authorization", "AWS4-HMAC-SHA256 Credential=local/20260101/us-east-1/dynamodb/aws4_request, SignedHeaders=host, Signature=0")
        .send(body.to_string())
        .map_err(|error| error.to_string())?;
    let status = reply.status().as_u16();
    let text = reply.body_mut().read_to_string().map_err(|error| error.to_string())?;
    if status != 200 {
        return Err(text);
    }
    serde_json::from_str(&text).map_err(|error| error.to_string())
}

fn drop_table(name: &str) {
    let _ = api("DeleteTable", json!({ "TableName": name }));
}

/// A table of `keys` (`(name, type)`, partition key first), with `extra` members of `CreateTable`.
fn create_table(name: &str, keys: &[(&str, &str)], extra: Value) {
    drop_table(name);
    let mut attributes: Vec<Value> = keys.iter().map(|(name, kind)| json!({"AttributeName": name, "AttributeType": kind})).collect();
    let schema: Vec<Value> = keys
        .iter()
        .zip(["HASH", "RANGE"])
        .map(|((name, _), role)| json!({"AttributeName": name, "KeyType": role}))
        .collect();
    let mut request = json!({"TableName": name, "KeySchema": schema, "BillingMode": "PAY_PER_REQUEST"});
    if let Some(extra) = extra.as_object() {
        for (member, value) in extra {
            if member == "AttributeDefinitions" {
                attributes.extend(value.as_array().unwrap().iter().cloned());
            } else {
                request[member] = value.clone();
            }
        }
    }
    request["AttributeDefinitions"] = Value::Array(attributes);
    api("CreateTable", request).unwrap_or_else(|error| panic!("create {name}: {error}"));
}

/// A table of one test, deleted when it goes.
struct Table(String);

impl Table {
    fn new(name: &str, keys: &[(&str, &str)], extra: Value) -> Self {
        let name = format!("tx-{name}-{}", std::process::id());
        create_table(&name, keys, extra);
        Self(name)
    }

    fn put(&self, item: Value) {
        api("PutItem", json!({"TableName": self.0, "Item": item})).unwrap();
    }

    fn get(&self, key: Value) -> Value {
        api("GetItem", json!({"TableName": self.0, "Key": key, "ConsistentRead": true})).unwrap()["Item"].take()
    }

    fn count(&self) -> u64 {
        api("Scan", json!({"TableName": self.0, "Select": "COUNT", "ConsistentRead": true})).unwrap()["Count"].as_u64().unwrap()
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        drop_table(&self.0);
    }
}

fn ok<T>(result: Result<T, Failure>) -> T {
    match result {
        Ok(value) => value,
        Err(Failure::Fail(message) | Failure::Skip(message)) => panic!("{message}"),
    }
}

/// `(code, retryable, message)` of a rejected call.
fn rejected<T: std::fmt::Debug>(result: Result<T, LoaderError>) -> (String, bool, String) {
    match result {
        Err(LoaderError::DriverRejected { code, message, retryable }) => (code, retryable, message),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

struct Rows {
    /// `(name, type)`.
    columns: Vec<(String, String)>,
    cells: Vec<Vec<String>>,
    truncated: bool,
    /// The rows each column has no value for.
    missing: Vec<Vec<usize>>,
    read: Option<Value>,
    token: Option<String>,
    page: QueryPage,
}

impl Rows {
    fn names(&self) -> Vec<&str> {
        self.columns.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// Column `name` of every row.
    fn column(&self, name: &str) -> Vec<String> {
        let at = self.columns.iter().position(|(column, _)| column == name).unwrap_or_else(|| panic!("no column {name}"));
        self.cells.iter().map(|row| row[at].clone()).collect()
    }
}

fn read_with(conn: &mut Conn<'_>, sql: &str, offset: u64, limit: u64, extra: Value) -> Rows {
    let page = conn.open_page_with(sql, offset, limit, extra).unwrap_or_else(|error| panic!("`{sql}`: {error}"));
    let columns: Vec<_> = page.columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect();
    let mut cells = vec![vec![String::new(); columns.len()]; page.row_count as usize];
    if page.row_count > 0 && !columns.is_empty() {
        let batch = conn.session.render_cell_batch(page.page_id, 0, page.row_count, 0, columns.len() as u64).expect("render");
        for index in 0..batch.cell_count() {
            if let Some(cell) = batch.cell(index) {
                cells[cell.row as usize][cell.column as usize] = cell.text;
            }
        }
    }
    let lease = conn.session.acquire_arrow_page(page.page_id, 0, page.row_count).expect("lease");
    // SAFETY: the lease was just returned by the driver's Arrow export.
    let imported = unsafe { lease.into_record_batch() }.expect("import");
    let schema = imported.batch.schema();
    let missing = schema
        .fields()
        .iter()
        .map(|field| {
            let Some(hex) = field.metadata().get(MISSING_CELLS_METADATA) else {
                return Vec::new();
            };
            (0..page.row_count as usize)
                .filter(|row| u8::from_str_radix(&hex[row / 8 * 2..row / 8 * 2 + 2], 16).unwrap() & (1 << (row % 8)) != 0)
                .collect()
        })
        .collect();
    let first = schema.fields().first().map(|field| field.metadata().clone()).unwrap_or_default();
    Rows {
        columns,
        cells,
        truncated: page.flags.truncated,
        missing,
        read: first.get(READ_SUMMARY_METADATA).map(|text| serde_json::from_str(text).unwrap()),
        token: first.get(NEXT_TOKEN_METADATA).cloned(),
        page,
    }
}

fn read(conn: &mut Conn<'_>, sql: &str, offset: u64, limit: u64) -> Rows {
    read_with(conn, sql, offset, limit, json!({}))
}

fn mutate(conn: &mut Conn<'_>, table: &str, kind: &str, payload: Value) -> Result<MutationResult, LoaderError> {
    let operation = conn.session.begin_operation().expect("operation");
    conn.session.mutate(&MutationRequest {
        operation_id: operation.id(),
        kind: kind.into(),
        database: Some("us-east-1".into()),
        object: Some(table.into()),
        identity: json!({}),
        payload,
    })
}

fn nav(conn: &mut Conn<'_>, payload: Value, cursor: Option<&str>, limit: u64) -> NavigatorPage {
    conn.nav(&json!({"parent": null, "database": payload.get("database"), "payload": payload, "cursor": cursor, "limit": limit}))
        .unwrap_or_else(|error| panic!("navigator: {error}"))
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn conformance() {
    // The fixed tables of the fixture (see `DynamoDbFixture`): no statement can create them.
    create_table("items", &[("tenant", "N"), ("id", "N")], json!({}));
    create_table("refs", &[("id", "N")], json!({}));
    create_table("notes", &[("owner", "S")], json!({}));
    create_table("dups", &[("k", "N")], json!({}));
    create_table("cfone", &[("k", "N")], json!({}));
    create_table("cfnumbers", &[("p", "N"), ("n", "N")], json!({}));
    api("PutItem", json!({"TableName": "cfone", "Item": {"k": {"N": "1"}, "a": {"N": "1"}, "b": {"S": "x"}, "region": {"S": "us-east-1"}}}))
        .unwrap();
    for chunk in (1..=100_005_u32).collect::<Vec<_>>().chunks(25) {
        let writes: Vec<Value> = chunk.iter().map(|n| json!({"PutRequest": {"Item": {"p": {"N": "0"}, "n": {"N": n.to_string()}}}})).collect();
        let reply = api("BatchWriteItem", json!({"RequestItems": {"cfnumbers": writes}})).unwrap();
        assert!(reply["UnprocessedItems"].as_object().is_none_or(|left| left.is_empty()), "{reply}");
    }
    let report = run_scenarios(&load(), &[]);
    for table in ["items", "refs", "notes", "dups", "cfone", "cfnumbers"] {
        drop_table(table);
    }
    eprintln!("{}", report.summary());
    assert!(report.is_ok(), "{}", report.summary());
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn connect_navigator_and_properties() {
    let ctx = load();
    let (code, _, message) = match ctx.connect_to("dynamodb://local:local@us-east-1?endpoint=http://127.0.0.1:9") {
        Err(Failure::Fail(message)) => ("connect.failed".to_owned(), false, message),
        _ => panic!("nothing listens there"),
    };
    assert!(message.contains(&code) && message.contains("cannot reach"), "{message}");

    let table = Table::new(
        "nav",
        &[("pk", "S"), ("sk", "N")],
        json!({
            "AttributeDefinitions": [{"AttributeName": "city", "AttributeType": "S"}],
            "GlobalSecondaryIndexes": [{"IndexName": "by_city", "KeySchema": [{"AttributeName": "city", "KeyType": "HASH"}], "Projection": {"ProjectionType": "ALL"}}],
            "LocalSecondaryIndexes": [{"IndexName": "by_city_local", "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}, {"AttributeName": "city", "KeyType": "RANGE"}], "Projection": {"ProjectionType": "KEYS_ONLY"}}],
            "StreamSpecification": {"StreamEnabled": true, "StreamViewType": "NEW_AND_OLD_IMAGES"}
        }),
    );
    api("UpdateTimeToLive", json!({"TableName": table.0, "TimeToLiveSpecification": {"Enabled": true, "AttributeName": "expires"}})).unwrap();
    table.put(json!({"pk": {"S": "a"}, "sk": {"N": "1"}, "city": {"S": "Hue"}, "qty": {"N": "2"}}));
    let others: Vec<Table> = (0..3).map(|n| Table::new(&format!("navpage{n}"), &[("id", "S")], json!({}))).collect();

    let mut conn = ok(ctx.connect());
    let root = nav(&mut conn, json!({}), None, 0);
    assert_eq!((root.nodes[0].kind.as_str(), root.nodes[0].label.as_str()), ("database", "us-east-1"));
    let database = root.nodes[0].payload.clone();
    let filtered = nav(&mut conn, json!({"database": "us-east-1", "filter": "NAVPAGE"}), None, 2);
    let labels: Vec<_> = filtered.nodes.iter().map(|node| node.label.clone()).collect();
    assert_eq!(labels, [others[0].0.clone(), others[1].0.clone()]);
    let rest = nav(&mut conn, json!({"database": "us-east-1", "filter": "navpage"}), filtered.next_cursor.as_deref(), 2);
    assert_eq!((rest.nodes.len(), rest.nodes[0].label.clone(), rest.next_cursor), (1, others[2].0.clone(), None));
    assert!(nav(&mut conn, database, None, 0).nodes.iter().any(|node| node.label == table.0));

    let columns = nav(&mut conn, json!({"database": "us-east-1", "object": table.0}), None, 0);
    let shown: Vec<_> = columns.nodes.iter().map(|node| (node.label.as_str(), node.subtitle.as_deref().unwrap())).collect();
    assert_eq!(
        shown,
        [("pk", "string, partition key"), ("sk", "decimal, sort key"), ("city", "string, key of index by_city"), ("qty", "decimal")]
    );

    let value = conn.describe(&json!({"database": "us-east-1", "object": table.0})).unwrap();
    let properties: TableProperties = serde_json::from_value(value).unwrap();
    assert_eq!(properties.keys.unwrap()[0].columns, ["pk", "sk"]);
    let indexes: Vec<_> = properties.indexes.unwrap().into_iter().map(|index| (index.name, index.method.unwrap())).collect();
    assert_eq!(indexes, [("by_city".to_owned(), "global".to_owned()), ("by_city_local".to_owned(), "local".to_owned())]);
    let ddl = properties.ddl.unwrap();
    eprintln!("{ddl}");
    for line in ["-- items (approximate): ", "-- billing: PAY_PER_REQUEST", "-- stream: NEW_AND_OLD_IMAGES", "-- time to live: attribute expires", "\"TableName\""] {
        assert!(ddl.contains(line), "{line}");
    }
    assert_eq!(rejected(conn.describe(&json!({"object": "no-such-table"}))).0, "describe.not_found");
    // Without a sample: the keys and indexes only, the same description of the table otherwise.
    let declared = conn.describe(&json!({"database": "us-east-1", "object": table.0, "sample": false})).unwrap();
    let declared: TableProperties = serde_json::from_value(declared).unwrap();
    let names: Vec<_> = declared.columns.iter().map(|column| column.name.as_str()).collect();
    assert_eq!(names, ["pk", "sk", "city"]);
    assert!(declared.ddl.is_some_and(|ddl| ddl.contains("-- time to live: attribute expires")));

    let shown = read(&mut conn, "SHOW TABLES", 0, 1000);
    assert_eq!(shown.names(), ["table_name"]);
    assert!(shown.column("table_name").contains(&table.0));
    let described = read(&mut conn, &format!("DESCRIBE {}", table.0), 0, 100);
    assert_eq!(described.names(), ["property", "value"]);
    assert!(described.column("property").contains(&"index by_city".to_owned()));
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn every_type_and_a_missing_attribute() {
    let ctx = load();
    let table = Table::new("types", &[("pk", "S")], json!({}));
    let big = "-1234567890123456789.0123456789012345678";
    table.put(json!({
        "pk": {"S": "a"}, "s": {"S": ""}, "n": {"N": big}, "b": {"B": "AP8="}, "t": {"BOOL": true}, "z": {"NULL": true},
        "m": {"M": {"a": {"N": "12345678901234567890123"}, "b": {"L": [{"BOOL": false}, {"NULL": true}]}}},
        "l": {"L": [{"S": "x"}, {"N": "1.5"}]}, "ss": {"SS": ["q"]}, "ns": {"NS": ["2"]}, "bs": {"BS": ["AQ=="]},
        "nested": {"M": {"set": {"SS": ["x"]}}}
    }));
    table.put(json!({"pk": {"S": "b"}}));
    let mut conn = ok(ctx.connect());
    let rows = read(&mut conn, &format!("SELECT * FROM \"{}\"", table.0), 0, 10);
    let at = |pk: &str| rows.column("pk").iter().position(|key| key == pk).unwrap();
    let (a, b) = (at("a"), at("b"));
    let labels: Vec<_> = rows.columns.iter().map(|(name, label)| format!("{name}:{label}")).collect();
    assert_eq!(
        labels,
        ["pk:string", "b:binary", "bs:set<binary>", "l:list", "m:map", "n:decimal", "nested:map", "ns:set<decimal>", "s:string", "ss:set<string>", "t:boolean", "z:null"]
    );
    let cell = |name: &str| rows.column(name)[a].clone();
    assert_eq!(cell("n"), big);
    assert_eq!(cell("b"), "X'00FF'");
    assert_eq!(cell("t"), "true");
    assert_eq!(cell("z"), "NULL");
    assert_eq!(cell("m"), r#"{"a":12345678901234567890123,"b":[false,null]}"#);
    assert_eq!(cell("l"), r#"["x",1.5]"#);
    assert_eq!((cell("ss"), cell("ns"), cell("bs")), (r#"["q"]"#.to_owned(), "[2]".to_owned(), r#"["0x01"]"#.to_owned()));
    // Every column of `b` but its key is missing there; in `a` none is, the NULL one neither.
    for (index, (name, _)) in rows.columns.iter().enumerate() {
        let expected: Vec<usize> = if name == "pk" { Vec::new() } else { vec![b] };
        assert_eq!(rows.missing[index], expected, "{name}");
    }
    let inspected = conn.session.inspect_row(rows.page.page_id, a as u64).unwrap();
    assert_eq!(inspected.mutation_identity, json!({"pk": "a"}));
    let field = |name: &str| inspected.fields.iter().find(|field| field.name == name).unwrap();
    assert!(!field("pk").editable && !field("nested").editable);
    assert!(field("n").editable && field("m").editable && field("ss").editable && field("b").editable);
    assert_eq!(field("b").value, json!("0x00ff"));
    let other = conn.session.inspect_row(rows.page.page_id, b as u64).unwrap();
    let missing = other.fields.iter().find(|field| field.name == "n").unwrap();
    assert!(missing.editable && missing.value.is_null() && missing.display_text.is_empty());

    // Every value writes back as it is, each in its own type.
    let values = json!({
        "s": "text", "n": "99999999999999999999999999999999999999", "b": "0x0102", "t": "false",
        "m": "{\"a\": 0.12345678901234567890123}", "l": "[2]", "ss": "[\"r\",\"s\"]", "ns": "[3.5]", "bs": "[\"0xff\"]"
    });
    // As the page showed them: the cells' text, NULL as null, a boolean as one.
    let loaded = json!({
        "s": "", "n": big, "b": "0x00ff", "t": true, "m": cell("m"), "l": cell("l"), "ss": cell("ss"), "ns": cell("ns"), "bs": cell("bs")
    });
    mutate(&mut conn, &table.0, "update", edit("a", values, loaded, &[], json!({}))).unwrap();
    let item = table.get(json!({"pk": {"S": "a"}}));
    assert_eq!(item["n"], json!({"N": "99999999999999999999999999999999999999"}));
    assert_eq!(item["b"], json!({"B": "AQI="}));
    assert_eq!(item["t"], json!({"BOOL": false}));
    assert_eq!(item["m"], json!({"M": {"a": {"N": "0.12345678901234567890123"}}}));
    assert_eq!(item["l"], json!({"L": [{"N": "2"}]}));
    assert_eq!(item["ns"], json!({"NS": ["3.5"]}));
    assert_eq!(item["bs"], json!({"BS": ["/w=="]}));
    assert!(item["ss"]["SS"].as_array().is_some_and(|set| set.len() == 2));
    let nested = edit("a", json!({"nested": "{}"}), json!({"nested": cell("nested")}), &[], json!({}));
    let (code, ..) = rejected(mutate(&mut conn, &table.0, "update", nested));
    assert_eq!(code, "mutation.value_not_editable");
    // A missing attribute takes the type of its column.
    let types = json!({"n": "decimal", "ss": "set<string>"});
    mutate(&mut conn, &table.0, "update", edit("b", json!({"n": "7", "ss": "[\"v\"]"}), json!({}), &["n", "ss"], types)).unwrap();
    let item = table.get(json!({"pk": {"S": "b"}}));
    assert_eq!((&item["n"], &item["ss"]), (&json!({"N": "7"}), &json!({"SS": ["v"]})));
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn pages_filters_and_indexes() {
    let ctx = load();
    let table = Table::new(
        "pages",
        &[("pk", "S"), ("sk", "N")],
        json!({
            "AttributeDefinitions": [{"AttributeName": "city", "AttributeType": "S"}],
            "GlobalSecondaryIndexes": [{"IndexName": "by_city", "KeySchema": [{"AttributeName": "city", "KeyType": "HASH"}, {"AttributeName": "sk", "KeyType": "RANGE"}], "Projection": {"ProjectionType": "ALL"}}]
        }),
    );
    for n in 0..57 {
        let pk = if n < 40 { "a" } else { "b" };
        let city = if n % 2 == 0 { "Hue" } else { "Vinh" };
        table.put(json!({"pk": {"S": pk}, "sk": {"N": n.to_string()}, "city": {"S": city}}));
    }
    let name = &table.0;
    let mut conn = ok(ctx.connect());
    let numbers = |rows: &Rows| -> Vec<u32> { rows.column("sk").iter().map(|n| n.parse().unwrap()).collect() };

    // A scan, a query and a PartiQL statement: every row once, page after page, and `truncated` exact.
    for (sql, expected) in [
        (format!("SELECT * FROM \"{name}\""), 57),
        (format!("SELECT * FROM \"{name}\" WHERE pk = 'a'"), 40),
        (format!("SELECT sk, pk FROM \"{name}\""), 57),
        (format!("SELECT * FROM \"{name}\" WHERE city = 'Hue' OR city = 'Vinh'"), 57),
    ] {
        let mut seen = Vec::new();
        for page in 0.. {
            let rows = read(&mut conn, &sql, page * 10, 10);
            seen.extend(numbers(&rows));
            assert_eq!(rows.truncated, seen.len() < expected, "{sql} page {page}: {} rows", seen.len());
            if !rows.truncated {
                break;
            }
        }
        seen.sort_unstable();
        assert_eq!(seen, (0..expected as u32).collect::<Vec<_>>(), "{sql}");
        // Back to a page read before, and a jump past what was read.
        assert_eq!(read(&mut conn, &sql, 10, 10).cells, read(&mut conn, &sql, 10, 10).cells, "{sql}");
        let jumped = read(&mut conn, &sql, 25, 5).cells;
        let mut fresh = ok(ctx.connect());
        if sql.contains(" OR ") {
            // A filtered read this connection has not started: the position is not guessed.
            let (code, _, message) = rejected(fresh.open_page(&sql, 25, 5, false));
            assert_eq!(code, "query.failed", "{message}");
            assert!(message.contains("no longer known"), "{message}");
        } else {
            assert_eq!(read(&mut fresh, &sql, 25, 5).cells, jumped, "{sql}");
        }
    }
    let descending = read(&mut conn, &format!("SELECT * FROM \"{name}\" WHERE pk = 'a' AND sk BETWEEN 10 AND 20 ORDER BY sk DESC"), 0, 5);
    assert_eq!(numbers(&descending), [20, 19, 18, 17, 16]);
    assert_eq!(descending.read.as_ref().unwrap()["operation"], "query");
    let rest = read_with(&mut conn, &format!("SELECT * FROM \"{name}\" WHERE pk = 'a' AND sk BETWEEN 10 AND 20 ORDER BY sk DESC"), 0, 100, json!({"next_token": descending.token}));
    assert_eq!(numbers(&rest), [15, 14, 13, 12, 11, 10]);
    // Rows reached by a token do not move the pages counted by offset.
    let sql = format!("SELECT * FROM \"{name}\" WHERE pk = 'a' AND sk BETWEEN 10 AND 20 ORDER BY sk DESC");
    read_with(&mut conn, &sql, 0, 2, json!({"next_token": descending.token}));
    assert_eq!(numbers(&read(&mut conn, &sql, 2, 5)), [18, 17, 16, 15, 14]);

    let indexed = read(&mut conn, &format!("SELECT * FROM \"{name}\" WHERE city = 'Hue' AND sk < 10"), 0, 100);
    assert_eq!(numbers(&indexed), [0, 2, 4, 6, 8]);
    let summary = indexed.read.unwrap();
    assert_eq!((&summary["operation"], &summary["index"], &summary["filtered"]), (&json!("query"), &json!("by_city"), &json!(false)));
    let scanned = read(&mut conn, &format!("SELECT * FROM \"{name}\" WHERE city = 'Hue' AND pk <> 'a'"), 0, 100);
    let summary = scanned.read.clone().unwrap();
    assert_eq!((&summary["operation"], &summary["filtered"], &summary["scanned"]), (&json!("scan"), &json!(true), &json!(57)));
    assert_eq!(scanned.cells.len(), 9);
    // Every operator the expressions are built from, as the server reads them.
    for (filter, count) in [
        ("sk >= 50 AND begins_with(city, 'H')", 4),
        ("contains(city, 'in') AND sk IN (1, 3, 4)", 2),
        ("attribute_exists(city) AND sk < 3", 3),
        ("attribute_not_exists(city)", 0),
        ("city IS NOT NULL AND sk <= 1", 2),
        ("city IS NULL", 0),
        ("city IS MISSING", 0),
        ("sk BETWEEN 1 AND 3 AND city <> 'Hue'", 2),
    ] {
        let rows = read(&mut conn, &format!("SELECT * FROM \"{name}\" WHERE {filter}"), 0, 100);
        assert_eq!(rows.cells.len(), count, "{filter}");
    }
    let (code, _, message) = rejected(conn.open_page(&format!("SELECT * FROM \"{name}\" ORDER BY sk"), 0, 10, false));
    assert_eq!(code, "query.bad_request", "{message}");
    assert_eq!(rejected(conn.open_page("SELECT * FROM \"no-such-table\"", 0, 10, false)).0, "query.failed");
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn a_filter_that_matches_nothing_does_not_read_the_whole_table() {
    let ctx = load();
    let table = Table::new("bounded", &[("pk", "N")], json!({}));
    // 60 items of 300 KB: a request evaluates about three.
    let fill = "x".repeat(300 * 1024);
    for n in 0..60 {
        table.put(json!({"pk": {"N": n.to_string()}, "fill": {"S": fill}}));
    }
    let mut conn = ok(ctx.connect());
    for sql in [
        format!("SELECT * FROM \"{}\" WHERE fill = 'none'", table.0),
        format!("SELECT pk FROM \"{}\" WHERE fill = 'none'", table.0),
    ] {
        let first = read(&mut conn, &sql, 0, 10);
        assert!(first.cells.is_empty() && first.truncated, "{sql}: {} rows, truncated {}", first.cells.len(), first.truncated);
        if let Some(summary) = &first.read {
            assert_eq!(summary["stopped_early"], true, "{summary}");
            assert!(summary["scanned"].as_u64().unwrap() < 60, "{summary}");
        }
        // Going on from the token reaches the end.
        let mut token = first.token.expect("a token");
        for _ in 0..10 {
            let next = read_with(&mut conn, &sql, 0, 10, json!({ "next_token": token }));
            match next.token {
                Some(following) => token = following,
                None => {
                    assert!(!next.truncated);
                    token = String::new();
                    break;
                }
            }
        }
        assert!(token.is_empty(), "{sql}: the read never ended");
    }

    // A short page of matches: the next page goes on from it, and no other offset is guessed.
    for sql in [
        format!("SELECT * FROM \"{}\" WHERE attribute_exists(fill)", table.0),
        format!("SELECT pk FROM \"{}\" WHERE fill IS NOT MISSING", table.0),
    ] {
        let first = read(&mut conn, &sql, 0, 50);
        let got = first.cells.len();
        assert!(first.truncated && got > 0 && got < 50, "{sql}: {got} rows");
        let second = read(&mut conn, &sql, 50, 50);
        let mut seen: Vec<String> = first.column("pk");
        seen.extend(second.column("pk"));
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), got + second.cells.len(), "{sql}: no row twice");
        if !second.truncated {
            assert_eq!(seen.len(), 60, "{sql}: no row skipped");
        }
        let (code, _, message) = rejected(conn.open_page(&sql, 7, 5, false));
        assert_eq!(code, "query.failed", "{message}");
        assert!(message.contains("no longer known"), "{message}");

        // A jump the call cannot reach in its share says so, and goes on when asked again.
        let mut other = ok(ctx.connect());
        assert_eq!(read(&mut other, &sql, 0, 2).cells.len(), 2);
        let (code, retryable, message) = rejected(other.open_page(&sql, 50, 2, false));
        assert_eq!((code.as_str(), retryable), ("query.failed", true), "{message}");
        assert!(message.contains("did not reach row 51"), "{message}");
        let reached = read(&mut other, &sql, 50, 2);
        assert_eq!(reached.cells.len(), 2, "{sql}");
    }
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn writes_are_conditional_and_a_batch_is_all_or_nothing() {
    let ctx = load();
    let table = Table::new("writes", &[("pk", "S"), ("sk", "N")], json!({}));
    let name = &table.0;
    let key = |sk: u32| json!({"pk": {"S": "a"}, "sk": {"N": sk.to_string()}});
    let insert = |sk: u32| json!({"op": "insert", "values": {"pk": "a", "sk": sk, "qty": "1"}, "types": {"qty": "decimal"}});
    let update = |sk: u32, qty: &str, loaded: &str| {
        json!({"op": "update", "key": {"pk": "a", "sk": sk}, "values": {"qty": qty}, "original": {"qty": loaded}})
    };
    let delete = |sk: u32| json!({"op": "delete", "key": {"pk": "a", "sk": sk}});
    let mut conn = ok(ctx.connect());

    assert_eq!(mutate(&mut conn, name, "insert", insert(1)).unwrap().affected_rows, 1);
    let (code, _, message) = rejected(mutate(&mut conn, name, "insert", insert(1)));
    assert_eq!(code, "mutation.failed", "{message}");
    let select = format!("SELECT * FROM \"{name}\"");
    assert_eq!(read(&mut conn, &select, 0, 10).column("qty"), ["1"]);
    assert_eq!(mutate(&mut conn, name, "update", update(1, "2", "1")).unwrap().affected_rows, 1);
    assert_eq!(table.get(key(1))["qty"], json!({"N": "2"}));

    // Another writer changes the item behind the rows on screen: the edit must not overwrite it.
    table.put(json!({"pk": {"S": "a"}, "sk": {"N": "1"}, "qty": {"N": "50"}}));
    let (code, _, message) = rejected(mutate(&mut conn, name, "update", update(1, "3", "2")));
    assert_eq!(code, "mutation.no_rows_affected");
    assert!(message.contains("changed since it was loaded"), "{message}");
    assert_eq!(table.get(key(1))["qty"], json!({"N": "50"}));
    // An attribute that appeared since it was loaded as missing is not overwritten either.
    table.put(json!({"pk": {"S": "a"}, "sk": {"N": "1"}, "qty": {"N": "50"}, "note": {"S": "theirs"}}));
    let appeared = json!({"op": "update", "key": {"pk": "a", "sk": 1}, "values": {"note": "mine"}, "original_missing": ["note"]});
    assert_eq!(rejected(mutate(&mut conn, name, "update", appeared)).0, "mutation.no_rows_affected");
    // Loaded again, the edit applies.
    let fresh = json!({"op": "update", "key": {"pk": "a", "sk": 1}, "values": {"note": "mine"}, "original": {"note": "theirs"}});
    mutate(&mut conn, name, "update", fresh).unwrap();
    assert_eq!(table.get(key(1))["note"], json!({"S": "mine"}));
    // An edit that does not say what it replaces is never written.
    let blind = json!({"op": "update", "key": {"pk": "a", "sk": 1}, "values": {"qty": "0"}});
    assert_eq!(rejected(mutate(&mut conn, name, "update", blind)).0, "mutation.bad_request");

    let (code, _, message) = rejected(mutate(&mut conn, name, "update", update(9, "1", "1")));
    assert_eq!(code, "mutation.no_rows_affected");
    assert!(message.contains("was deleted"), "{message}");
    let (code, _, message) = rejected(mutate(&mut conn, name, "delete", delete(9)));
    assert_eq!(code, "mutation.no_rows_affected", "{message}");
    assert_eq!(table.count(), 1, "an update never creates an item");

    let batch = |changes: Vec<Value>| json!({ "changes": changes });
    let applied = mutate(&mut conn, name, "batch", batch(vec![insert(2), insert(3), update(1, "7", "50")])).unwrap();
    assert_eq!((applied.affected_rows, table.count()), (3, 3));
    // One row is refused when it is read: nothing is sent.
    let (code, _, message) = rejected(mutate(&mut conn, name, "batch", batch(vec![insert(4), update(2, "8", "1"), update(3, "9", "5")])));
    assert_eq!(code, "mutation.no_rows_affected", "{message}");
    assert!(message.starts_with("change 2:") && message.ends_with("nothing was sent"), "{message}");
    assert_eq!((table.count(), &table.get(key(2))["qty"]), (3, &json!({"N": "1"})));
    // One write fails in the transaction: none is applied.
    let (code, _, message) = rejected(mutate(&mut conn, name, "batch", batch(vec![insert(4), delete(9), delete(2)])));
    assert_eq!(code, "mutation.no_rows_affected", "{message}");
    assert!(message.starts_with("change 1:") && message.ends_with("nothing was applied"), "{message}");
    assert_eq!(table.count(), 3);
    assert_eq!(rejected(mutate(&mut conn, name, "batch", batch(vec![update(1, "8", "7"), delete(1)]))).0, "mutation.bad_request");
    assert_eq!(rejected(mutate(&mut conn, name, "batch", batch((10..111).map(insert).collect()))).0, "mutation.bad_request");
    assert_eq!(table.count(), 3, "101 changes are refused before anything is sent");
    let applied = mutate(&mut conn, name, "batch", batch((10..110).map(insert).collect())).unwrap();
    assert_eq!((applied.affected_rows, table.count()), (100, 103));
    // A hundred updates are read in one lot and written in one transaction.
    let updates = mutate(&mut conn, name, "batch", batch((10..110).map(|sk| update(sk, "2", "1")).collect())).unwrap();
    assert_eq!((updates.affected_rows, &table.get(key(109))["qty"]), (100, &json!({"N": "2"})));
    mutate(&mut conn, name, "delete", delete(10)).unwrap();
    assert_eq!(table.count(), 102);
    let large = "x".repeat(400 * 1024);
    let (code, _, message) = rejected(mutate(&mut conn, name, "insert", json!({"op": "insert", "values": {"pk": "big", "sk": 1, "fill": large}})));
    assert_eq!(code, "mutation.failed");
    eprintln!("an item over 400 KB: {message}");

    // PartiQL: writes run once, DELETE and DROP TABLE need confirmation, a read-only run takes reads only.
    let insert = format!("INSERT INTO \"{name}\" VALUE {{'pk': 'p', 'sk': 1}}");
    assert_eq!(rejected(conn.open_page_with(&insert, 0, 10, json!({"read_only": true}))).0, "query.read_only_violation");
    let page = conn.open_page(&insert, 0, 10, false).unwrap();
    assert_eq!((page.columns.len(), page.total_count), (0, Some(1)));
    assert_eq!(rejected(conn.open_page(&insert, 0, 10, false)).0, "query.failed");
    conn.open_page(&format!("UPDATE \"{name}\" SET qty = 4 WHERE pk = 'p' AND sk = 1"), 0, 10, false).unwrap();
    assert_eq!(table.get(json!({"pk": {"S": "p"}, "sk": {"N": "1"}}))["qty"], json!({"N": "4"}));
    let delete = format!("DELETE FROM \"{name}\" WHERE pk = 'p' AND sk = 1");
    assert_eq!(rejected(conn.open_page(&delete, 0, 10, false)).0, "query.confirmation_required");
    // How many a DELETE removed is not said by the server.
    let page = conn.open_page(&delete, 0, 10, true).unwrap();
    assert_eq!((page.columns.len(), page.total_count, page.total_is_exact), (0, None, false));
    assert!(table.get(json!({"pk": {"S": "p"}, "sk": {"N": "1"}})).is_null());

    let dropped = Table::new("dropped", &[("id", "S")], json!({}));
    let drop = format!("DROP TABLE {}", dropped.0);
    assert_eq!(rejected(conn.open_page(&drop, 0, 10, false)).0, "query.confirmation_required");
    conn.open_page(&drop, 0, 10, true).unwrap();
    assert!(api("DescribeTable", json!({"TableName": dropped.0})).is_err());
}

/// An `update` of item `pk` of a table keyed by `pk`, with what the host loaded.
fn edit(pk: &str, values: Value, original: Value, original_missing: &[&str], types: Value) -> Value {
    json!({"op": "update", "key": {"pk": pk}, "values": values, "original": original,
           "original_missing": original_missing, "types": types})
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn an_edit_of_a_row_the_connection_never_read_is_checked_and_keeps_its_type() {
    let ctx = load();
    let table = Table::new("unread", &[("pk", "S")], json!({}));
    table.put(json!({"pk": {"S": "a"}, "qty": {"N": "50"}}));
    let mut conn = ok(ctx.connect());
    // Loaded as 1, changed elsewhere since: not overwritten.
    let stale = edit("a", json!({"qty": "7"}), json!({"qty": "1"}), &[], json!({"qty": "decimal"}));
    let (code, _, message) = rejected(mutate(&mut conn, &table.0, "update", stale));
    assert_eq!(code, "mutation.no_rows_affected", "{message}");
    assert!(message.contains("changed since it was loaded"), "{message}");
    assert_eq!(table.get(json!({"pk": {"S": "a"}}))["qty"], json!({"N": "50"}));
    // As loaded: the number stays a number.
    let current = edit("a", json!({"qty": "7"}), json!({"qty": "50"}), &[], json!({"qty": "decimal"}));
    mutate(&mut conn, &table.0, "update", current).unwrap();
    assert_eq!(table.get(json!({"pk": {"S": "a"}}))["qty"], json!({"N": "7"}));
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn a_newer_read_does_not_replace_what_the_edit_saw() {
    let ctx = load();
    let table = Table::new("twotabs", &[("pk", "S")], json!({}));
    table.put(json!({"pk": {"S": "a"}, "qty": {"N": "7"}}));
    let mut conn = ok(ctx.connect());
    let select = format!("SELECT * FROM \"{}\"", table.0);
    assert_eq!(read(&mut conn, &select, 0, 10).column("qty"), ["7"]);
    table.put(json!({"pk": {"S": "a"}, "qty": {"N": "8"}}));
    // Another tab of the same connection reads the newer value; the first still shows 7.
    assert_eq!(read(&mut conn, &select, 0, 10).column("qty"), ["8"]);
    let stale = edit("a", json!({"qty": "9"}), json!({"qty": "7"}), &[], json!({"qty": "decimal"}));
    let (code, _, message) = rejected(mutate(&mut conn, &table.0, "update", stale));
    assert_eq!(code, "mutation.no_rows_affected", "{message}");
    assert_eq!(table.get(json!({"pk": {"S": "a"}}))["qty"], json!({"N": "8"}));
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn a_null_or_missing_cell_takes_the_type_of_its_column() {
    let ctx = load();
    let table = Table::new("nulls", &[("pk", "S")], json!({}));
    table.put(json!({"pk": {"S": "a"}, "qty": {"NULL": true}}));
    let mut conn = ok(ctx.connect());
    let change = edit("a", json!({"qty": "3", "extra": "4"}), json!({"qty": null}), &["extra"], json!({"qty": "decimal", "extra": "decimal"}));
    mutate(&mut conn, &table.0, "update", change).unwrap();
    let item = table.get(json!({"pk": {"S": "a"}}));
    assert_eq!((&item["qty"], &item["extra"]), (&json!({"N": "3"}), &json!({"N": "4"})));
    let insert = json!({"op": "insert", "values": {"pk": "b", "qty": "5"}, "types": {"qty": "decimal"}});
    mutate(&mut conn, &table.0, "insert", insert).unwrap();
    assert_eq!(table.get(json!({"pk": {"S": "b"}}))["qty"], json!({"N": "5"}));
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn every_kind_of_loaded_value_is_told_from_the_one_there_now() {
    let ctx = load();
    let table = Table::new("loaded", &[("pk", "S")], json!({}));
    let item = json!({
        "pk": {"S": "a"}, "z": {"NULL": true}, "e": {"S": ""}, "m": {"M": {}}, "l": {"L": []},
        "set": {"SS": ["b", "a"]}, "flag": {"BOOL": false}
    });
    table.put(item);
    let mut conn = ok(ctx.connect());
    // NULL, the empty string and empty containers as loaded: each is the condition of its own write.
    let change = edit(
        "a",
        json!({"z": "1", "e": "x", "m": "{\"k\": 1}", "l": "[1]", "set": "[\"c\"]", "flag": "true"}),
        json!({"z": null, "e": "", "m": "{}", "l": "[]", "set": "[\"a\",\"b\"]", "flag": false}),
        &[],
        json!({"z": "decimal"}),
    );
    mutate(&mut conn, &table.0, "update", change).unwrap();
    let written = table.get(json!({"pk": {"S": "a"}}));
    assert_eq!(written["z"], json!({"N": "1"}));
    assert_eq!(written["m"], json!({"M": {"k": {"N": "1"}}}));
    assert_eq!((&written["set"], &written["flag"]), (&json!({"SS": ["c"]}), &json!({"BOOL": true})));
    // NULL where a value was loaded, and a value where NULL was.
    for (values, loaded) in [(json!({"e": "y"}), json!({"e": null})), (json!({"z": "2"}), json!({"z": null}))] {
        let (code, ..) = rejected(mutate(&mut conn, &table.0, "update", edit("a", values, loaded, &[], json!({"z": "decimal"}))));
        assert_eq!(code, "mutation.no_rows_affected");
    }
}

/// A table whose `total` is a number where it is there, and whose `kind` has two types.
fn untyped(name: &str) -> Table {
    let table = Table::new(name, &[("pk", "S")], json!({}));
    table.put(json!({"pk": {"S": "a"}, "total": {"N": "10"}, "kind": {"N": "1"}}));
    table.put(json!({"pk": {"S": "b"}, "total": {"NULL": true}, "kind": {"S": "x"}}));
    table.put(json!({"pk": {"S": "c"}}));
    table
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn an_edit_in_a_column_of_no_type_takes_the_type_the_table_has() {
    let ctx = load();
    let table = untyped("untyped");
    let mut conn = ok(ctx.connect());
    // The grid of the NULLs: the column has no type to give.
    let rows = read(&mut conn, &format!("SELECT * FROM \"{}\" WHERE total IS NULL", table.0), 0, 10);
    let label = rows.columns.iter().find(|(name, _)| name == "total").unwrap().1.clone();
    assert_eq!(label, "null");
    let change = edit("b", json!({"total": "5"}), json!({"total": null}), &[], json!({"total": label}));
    mutate(&mut conn, &table.0, "update", change).unwrap();
    assert_eq!(table.get(json!({"pk": {"S": "b"}}))["total"], json!({"N": "5"}));
    // A text the type cannot hold is refused.
    let change = edit("c", json!({"total": "many"}), json!({}), &["total"], json!({"total": "null"}));
    assert_eq!(rejected(mutate(&mut conn, &table.0, "update", change)).0, "mutation.invalid_value");
    // Two types in the table: only a text that can be nothing else is written.
    for text in ["5", "true", "0x01", "{\"a\":1}", "[1]"] {
        let change = edit("c", json!({"kind": text}), json!({}), &["kind"], json!({"kind": "mixed"}));
        let (code, _, message) = rejected(mutate(&mut conn, &table.0, "update", change));
        assert_eq!(code, "mutation.invalid_value", "{text}: {message}");
        assert!(message.contains("`kind`") && message.contains("PartiQL"), "{message}");
    }
    let change = edit("c", json!({"kind": "plain"}), json!({}), &["kind"], json!({"kind": "mixed"}));
    mutate(&mut conn, &table.0, "update", change).unwrap();
    assert_eq!(table.get(json!({"pk": {"S": "c"}}))["kind"], json!({"S": "plain"}));
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn an_insert_without_a_type_takes_the_type_the_table_has() {
    let ctx = load();
    let table = untyped("untypedinsert");
    let mut conn = ok(ctx.connect());
    let insert = |pk: &str, name: &str, value: &str| json!({"op": "insert", "values": {"pk": pk, name: value}});
    mutate(&mut conn, &table.0, "insert", insert("d", "total", "7")).unwrap();
    assert_eq!(table.get(json!({"pk": {"S": "d"}}))["total"], json!({"N": "7"}));
    for (name, value) in [("kind", "5"), ("fresh", "true")] {
        let (code, _, message) = rejected(mutate(&mut conn, &table.0, "insert", insert("e", name, value)));
        assert_eq!(code, "mutation.invalid_value", "{message}");
    }
    assert!(table.get(json!({"pk": {"S": "e"}})).is_null());
    mutate(&mut conn, &table.0, "insert", insert("e", "fresh", "yes")).unwrap();
    assert_eq!(table.get(json!({"pk": {"S": "e"}}))["fresh"], json!({"S": "yes"}));
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn number_keys_are_compared_by_value() {
    let ctx = load();
    let table = Table::new("numberkeys", &[("pk", "N")], json!({}));
    table.put(json!({"pk": {"N": "1"}, "s": {"S": "a"}}));
    let mut conn = ok(ctx.connect());
    let change = json!({"op": "update", "key": {"pk": "1.0"}, "values": {"s": "b"}, "original": {"s": "a"}});
    mutate(&mut conn, &table.0, "update", change).unwrap();
    assert_eq!(table.get(json!({"pk": {"N": "1"}}))["s"], json!({"S": "b"}));
    let twice = json!({"changes": [{"op": "delete", "key": {"pk": "1"}}, {"op": "delete", "key": {"pk": "10e-1"}}]});
    let (code, _, message) = rejected(mutate(&mut conn, &table.0, "batch", twice));
    assert_eq!(code, "mutation.bad_request", "{message}");
}

#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn maps_and_lists_that_hold_a_set_or_binary_are_marked_read_only() {
    let ctx = load();
    let table = Table::new("marks", &[("pk", "S"), ("sk", "N")], json!({}));
    table.put(json!({"pk": {"S": "a"}, "sk": {"N": "1"}, "m": {"M": {"x": {"N": "1"}}}, "l": {"L": [{"S": "a"}]}}));
    table.put(json!({"pk": {"S": "a"}, "sk": {"N": "2"}, "m": {"M": {"deep": {"L": [{"M": {"tags": {"SS": ["a"]}}}]}}}, "l": {"L": [{"B": "Cv8="}]}}));
    table.put(json!({"pk": {"S": "a"}, "sk": {"N": "3"}}));
    let mut conn = ok(ctx.connect());
    let page = read(&mut conn, &format!("SELECT * FROM \"{}\"", table.0), 0, 100).page;
    let lease = conn.session.acquire_arrow_page(page.page_id, 0, page.row_count).expect("lease");
    // SAFETY: the lease was just returned by the driver's Arrow export.
    let imported = unsafe { lease.into_record_batch() }.expect("import");
    let marked: Vec<_> = imported
        .batch
        .schema()
        .fields()
        .iter()
        .map(|field| (field.name().clone(), field.metadata().get(READ_ONLY_CELLS_METADATA).cloned()))
        .collect();
    let expected = [("pk", None), ("sk", None), ("l", Some("02")), ("m", Some("02"))];
    assert_eq!(marked, expected.map(|(name, bits)| (name.to_owned(), bits.map(str::to_owned))));
}

/// The columns a projection has when no item of the page holds what it names are those it has when one does.
#[test]
#[ignore = "needs TABLEX_DYNAMODB_ENDPOINT (a DynamoDB Local of your own)"]
fn a_projection_names_its_columns_the_same_with_and_without_a_value() {
    let ctx = load();
    let table = Table::new("names", &[("pk", "S")], json!({}));
    let text = json!({"S": "v"});
    let leaf = json!({"M": {"e": text, "f": {"L": [text, text]}}});
    table.put(json!({
        "pk": {"S": "full"},
        "d": {"L": [leaf, leaf]},
        "l": {"L": [{"L": [leaf, leaf]}]},
        "a": {"M": {"b": text, "c": {"L": [leaf, leaf]}}}
    }));
    table.put(json!({"pk": {"S": "none"}}));
    let mut conn = ok(ctx.connect());
    for path in [
        "d[0]", "d[1].e", "d[1].f[1]", "d[0].e", "a.b", "a['b']", "a.c[0]", "a.c[1].e", "a.c[0].e", "a.c[0].f[1]",
        "a['c'][1]['e']", "l[0][0]", "l[0][1].e",
    ] {
        let mut names = |pk: &str| {
            let sql = format!("SELECT {path} FROM \"{}\" WHERE pk = '{pk}'", table.0);
            read(&mut conn, &sql, 0, 10).names().into_iter().map(str::to_owned).collect::<Vec<_>>()
        };
        assert_eq!(names("none"), names("full"), "{path}");
    }
}
