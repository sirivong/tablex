//! The agent tools on DynamoDB, through the tool layer and the real driver, against a DynamoDB Local of your own (never a
//! real account: the tests create and delete tables and use made-up keys). Ignored by default:
//!
//! ```text
//! docker run -d --name tablex-live-dynamodb-agent -p 127.0.0.1:38437:8000 amazon/dynamodb-local \
//!   -jar DynamoDBLocal.jar -sharedDb -inMemory
//! TABLEX_DYNAMODB_ENDPOINT=http://127.0.0.1:38437 \
//!   cargo nextest run -p engine-agent --test live_dynamodb --run-ignored only
//! ```

mod common;

use common::{load_driver, DriverProvider};
use engine_agent::testing::{connection, FakeCatalog, ScriptedApprover};
use engine_agent::{
    AgentAccess, ApprovalDecision, ApprovalLevel, AuditConfig, AuditLog, ConnectionKind, Limits, SecretText, ToolLayer,
    ToolOutcome,
};
use serde_json::{json, Value};
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::Arc;

const ID: &str = "live";
/// Made up; DynamoDB Local takes any key.
const SECRET: &str = "live-secret-needle";

fn endpoint() -> String {
    std::env::var("TABLEX_DYNAMODB_ENDPOINT").expect("set TABLEX_DYNAMODB_ENDPOINT (see the top of this file)")
}

/// The API itself, past the driver, to set a test up (with `curl`). DynamoDB Local does not check a signature.
fn api(operation: &str, body: Value) -> Result<Value, String> {
    let mut child = Command::new("curl")
        .args(["--silent", "--show-error", "--fail-with-body", "--data-binary", "@-"])
        .args(["-H", &format!("x-amz-target: DynamoDB_20120810.{operation}")])
        .args(["-H", "content-type: application/x-amz-json-1.0"])
        .args(["-H", "authorization: AWS4-HMAC-SHA256 Credential=local/20260101/us-east-1/dynamodb/aws4_request, SignedHeaders=host, Signature=0"])
        .arg(endpoint())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    child.stdin.take().expect("piped").write_all(body.to_string().as_bytes()).map_err(|error| error.to_string())?;
    let output = child.wait_with_output().map_err(|error| error.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        return Err(text);
    }
    serde_json::from_str(&text).map_err(|error| error.to_string())
}

/// A table of one test (`pk` text, `sk` number, an index `by_city`), deleted when it goes.
struct Table(String);

impl Table {
    fn new(name: &str) -> Self {
        let name = format!("tx-agt-{name}-{}", std::process::id());
        let _ = api("DeleteTable", json!({ "TableName": name }));
        api(
            "CreateTable",
            json!({
                "TableName": name,
                "BillingMode": "PAY_PER_REQUEST",
                "AttributeDefinitions": [
                    {"AttributeName": "pk", "AttributeType": "S"},
                    {"AttributeName": "sk", "AttributeType": "N"},
                    {"AttributeName": "city", "AttributeType": "S"}
                ],
                "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}, {"AttributeName": "sk", "KeyType": "RANGE"}],
                "GlobalSecondaryIndexes": [{
                    "IndexName": "by_city",
                    "KeySchema": [{"AttributeName": "city", "KeyType": "HASH"}],
                    "Projection": {"ProjectionType": "ALL"}
                }]
            }),
        )
        .unwrap_or_else(|error| panic!("create {name}: {error}"));
        Self(name)
    }

    fn put(&self, item: Value) {
        api("PutItem", json!({"TableName": self.0, "Item": item})).unwrap_or_else(|error| panic!("put: {error}"));
    }

    fn count(&self) -> u64 {
        api("Scan", json!({"TableName": self.0, "Select": "COUNT", "ConsistentRead": true})).expect("count")["Count"].as_u64().expect("a count")
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        let _ = api("DeleteTable", json!({ "TableName": self.0 }));
    }
}

struct Rig {
    layer: ToolLayer,
    approver: Arc<ScriptedApprover>,
}

fn rig(access: AgentAccess, limits: Limits, audit: Option<Arc<AuditLog>>) -> Rig {
    let uri = format!("dynamodb://local:{SECRET}@us-east-1?endpoint={}", endpoint());
    let mut provider = DriverProvider::new(load_driver("dbengine-dynamodb", ""), &[(ID, &uri)]);
    Arc::get_mut(&mut provider).expect("not shared yet").secrets = vec![SecretText::new(SECRET)];
    let mut info = connection(ID, ConnectionKind::Dynamodb, Some(access));
    info.approval = ApprovalLevel::Dangerous;
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, true);
    let mut layer = ToolLayer::new(FakeCatalog::new(vec![info]), provider, "live-test")
        .with_server_tools()
        .with_limits(limits)
        .with_approver(approver.clone());
    if let Some(audit) = audit {
        layer = layer.with_audit(audit);
    }
    assert!(!layer.call("open_session", json!({"connection_id": ID})).is_error());
    Rig { layer, approver }
}

impl Rig {
    fn call(&self, tool: &str, mut arguments: Value) -> ToolOutcome {
        arguments["connection_id"] = json!(ID);
        self.layer.call(tool, arguments)
    }

    fn ok(&self, tool: &str, arguments: Value) -> Value {
        match self.call(tool, arguments.clone()) {
            ToolOutcome::Success(value) => value,
            ToolOutcome::Failure(error) => panic!("{tool} {arguments}: {} {}", error.code, error.message),
        }
    }

    fn code(&self, tool: &str, arguments: Value) -> String {
        self.call(tool, arguments).code().unwrap_or("ok").to_owned()
    }

    fn query(&self, statement: &str, extra: Value) -> Value {
        let mut arguments = json!({"statement": statement});
        if let Some(extra) = extra.as_object() {
            arguments.as_object_mut().expect("an object").extend(extra.clone());
        }
        self.ok("execute_query", arguments)
    }

    /// Every row of `statement`, page by page with `next_token`; the column `name` of each.
    fn read_all(&self, statement: &str, row_limit: u64, name: &str) -> (Vec<String>, usize) {
        let (mut found, mut token, mut pages) = (Vec::new(), None::<String>, 0);
        loop {
            let mut extra = json!({"row_limit": row_limit});
            if let Some(token) = &token {
                extra["next_token"] = json!(token);
            }
            let page = self.query(statement, extra);
            pages += 1;
            assert!(pages < 200, "{statement}: the pages do not end");
            if let Some(at) = column(&page, name) {
                found.extend(page["rows"].as_array().expect("rows").iter().map(|row| row[at].as_str().expect("text").to_owned()));
            }
            token = page["next_token"].as_str().map(str::to_owned);
            if token.is_none() {
                return (found, pages);
            }
        }
    }
}

fn column(result: &Value, name: &str) -> Option<usize> {
    result["columns"].as_array().expect("columns").iter().position(|column| column["name"] == name)
}

fn cell<'a>(result: &'a Value, row: usize, name: &str) -> &'a str {
    let at = column(result, name).unwrap_or_else(|| panic!("no column {name} in {result}"));
    result["rows"][row][at].as_str().expect("a cell")
}

fn notes(result: &Value) -> String {
    result["notes"].to_string()
}

#[test]
#[ignore = "needs a DynamoDB Local of your own (see the top of the file)"]
fn an_agent_reads_a_real_table() {
    let table = Table::new("read");
    let name = &table.0;
    for n in 0..9 {
        let mut item = json!({"pk": {"S": "a"}, "sk": {"N": n.to_string()}, "city": {"S": if n % 2 == 0 { "Hue" } else { "Hanoi" }}});
        match n {
            0 => item["note"] = json!({"NULL": true}),
            1 => item["note"] = json!({"S": "NULL"}),
            2 => item["tags"] = json!({"SS": ["x", "y"]}),
            _ => {}
        }
        table.put(item);
    }
    let rig = rig(AgentAccess::Read, Limits::default(), None);

    assert_eq!(rig.ok("list_namespaces", json!({}))["namespaces"][0]["name"], "us-east-1");
    let tables = rig.ok("list_tables", json!({"filter": name}));
    assert_eq!(tables["tables"][0]["name"], *name, "{tables}");

    let described = rig.ok("describe_table", json!({"table": name}));
    assert_eq!(described["primary_key"], json!(["pk", "sk"]), "{described}");
    assert_eq!(described["indexes"][0]["name"], "by_city", "{described}");
    let comment = |column: &str| {
        described["columns"].as_array().expect("columns").iter().find(|found| found["name"] == column).unwrap_or_else(|| panic!("{column}: {described}"))["comment"].clone()
    };
    assert!(comment("note").as_str().is_some_and(|text| text.starts_with("sampled")), "{described}");
    assert!(comment("pk").is_null() && comment("city").is_null(), "{described}");
    // The declared description is the keys of the table and of its indexes, from the real driver too.
    let found = rig.ok("search_schema", json!({"keyword": "tags", "tables": [name]}));
    assert_eq!(found["total_matches"], 0, "{found}");

    let context = rig.ok("get_schema_context", json!({"tables": [name]}));
    let text = context["text"].as_str().expect("a digest");
    assert!(text.starts_with("-- DynamoDB") && text.contains("tags"), "{text}");
    let ddl = rig.ok("get_ddl", json!({"name": name}));
    let request: Value = serde_json::from_str(ddl["ddl"].as_str().expect("a text")).unwrap_or_else(|error| panic!("{error}: {ddl}"));
    assert!(ddl["format"] == "json" && request["KeySchema"].is_array() && ddl["note"].as_str().is_some_and(|note| note.contains("billing")), "{ddl}");
    let index = rig.ok("get_ddl", json!({"name": "by_city", "kind": "index", "table": name}));
    assert!(index["format"] == "text" && index["ddl"].as_str().is_some_and(|text| text.contains("partition key city")), "{index}");
    let code = rig.ok("generate_code", json!({"table": name, "language": "rust"}));
    assert!(code["code"].as_str().is_some_and(|text| text.contains("pub sk:")), "{code}");

    // A missing attribute is MISSING, a NULL one NULL, the text "NULL" itself.
    let all = rig.query(&format!("SELECT * FROM \"{name}\""), json!({}));
    assert_eq!((cell(&all, 0, "note"), cell(&all, 1, "note"), cell(&all, 3, "note")), ("NULL", "NULL", "MISSING"), "{all}");
    assert_eq!((cell(&all, 2, "tags"), cell(&all, 3, "tags")), (r#"["x","y"]"#, "MISSING"), "{all}");
    assert_eq!((all["read"]["operation"].clone(), all["truncated"].clone(), all["read_only_enforced"].clone()), (json!("scan"), json!(false), json!(true)), "{all}");
    assert!(all.get("next_token").is_none() && notes(&all).contains("MISSING"), "{all}");

    // Paging by the token: every item once, in every way of reading.
    let every: Vec<String> = (0..9).map(|n| n.to_string()).collect();
    for statement in [
        format!("SELECT * FROM \"{name}\""),
        format!("SELECT * FROM \"{name}\" WHERE pk = 'a'"),
        format!("SELECT sk FROM \"{name}\""),
    ] {
        let (found, pages) = rig.read_all(&statement, 2, "sk");
        assert_eq!(found, every, "{statement}");
        assert!(pages >= 5, "{statement}: {pages}");
    }
    let odd = vec!["1".to_owned(), "3".to_owned(), "5".to_owned(), "7".to_owned()];
    for statement in [
        format!("SELECT * FROM \"{name}\" WHERE city = 'Hanoi' AND sk > 0"),
        format!("SELECT sk FROM \"{name}\" WHERE sk = 1 OR sk = 3 OR sk = 5 OR sk = 7"),
    ] {
        // The index `by_city` has no sort key: its items come in no order of `sk`.
        let mut found = rig.read_all(&statement, 3, "sk").0;
        found.sort();
        assert_eq!(found, odd, "{statement}");
    }

    let queried = rig.query(&format!("SELECT * FROM \"{name}\".\"by_city\" WHERE city = 'Hue'"), json!({}));
    assert_eq!((queried["read"]["operation"].clone(), queried["read"]["index"].clone(), queried["row_count"].clone()), (json!("query"), json!("by_city"), json!(5)), "{queried}");
    assert!(!notes(&queried).contains("Scan"), "{queried}");
    let filtered = rig.query(&format!("SELECT * FROM \"{name}\" WHERE note = 'NULL'"), json!({}));
    assert!(filtered["read"]["operation"] == "scan" && filtered["read"]["scanned"] == 9 && notes(&filtered).contains("Scan"), "{filtered}");
    let passed = rig.query(&format!("SELECT sk FROM \"{name}\" WHERE sk = 1 OR sk = 3"), json!({}));
    assert!(notes(&passed).contains("ExecuteStatement") && passed.get("read").is_none(), "{passed}");

    let shown = rig.query(&format!("DESCRIBE \"{name}\""), json!({}));
    assert!(shown.to_string().contains("partition key"), "{shown}");
    assert!(rig.query("SHOW TABLES", json!({})).to_string().contains(name.as_str()));

    // Nothing changes on access `read`, whatever the text.
    for statement in [
        format!("INSERT INTO \"{name}\" VALUE {{'pk':'z','sk':1}}"),
        format!("update \"{name}\" SET note='x' WHERE pk='a' AND sk=1"),
        format!("/* SELECT */ DELETE FROM \"{name}\" WHERE pk='a' AND sk=1"),
        format!("DROP TABLE \"{name}\""),
    ] {
        assert_eq!(rig.code("execute_query", json!({"statement": statement, "dangerous": true})), "agent.write_refused", "{statement}");
    }
    assert_eq!(table.count(), 9);
}

/// A filter that matches nothing stops at the driver's bound, and the model is told to go on.
#[test]
#[ignore = "needs a DynamoDB Local of your own (see the top of the file)"]
fn a_bounded_read_says_where_it_stopped() {
    let table = Table::new("bounded");
    let name = &table.0;
    let filler = "x".repeat(380_000);
    for n in 0..36 {
        table.put(json!({"pk": {"S": "a"}, "sk": {"N": n.to_string()}, "fill": {"S": filler}}));
    }
    let rig = rig(AgentAccess::Read, Limits::default(), None);
    let none = rig.query(&format!("SELECT * FROM \"{name}\" WHERE fill = 'no'"), json!({}));
    assert_eq!((none["row_count"].clone(), none["read"]["stopped_early"].clone(), none["truncated"].clone()), (json!(0), json!(true), json!(true)), "{}", notes(&none));
    assert!(none["next_token"].is_string() && notes(&none).contains("stopped at its bound"), "{}", notes(&none));
    assert!(rig.read_all(&format!("SELECT * FROM \"{name}\" WHERE fill = 'no'"), 200, "sk").0.is_empty());
}

fn rig_with_bytes(max_result_bytes: usize) -> Rig {
    rig(AgentAccess::Read, Limits { max_result_bytes, ..Limits::default() }, None)
}

#[test]
#[ignore = "needs a DynamoDB Local of your own (see the top of the file)"]
fn an_approved_agent_write_reaches_the_real_driver() {
    let table = Table::new("write");
    let name = &table.0;
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("audit.jsonl");
    let audit = Arc::new(AuditLog::open(&path, AuditConfig::default()).expect("an audit log"));
    let rig = rig(AgentAccess::ReadWrite, Limits::default(), Some(audit));

    let inserted = rig.query(&format!("INSERT INTO \"{name}\" VALUE {{'pk':'a','sk':1,'city':'Hue'}}"), json!({}));
    assert_eq!(inserted["affected_rows"], 1, "{inserted}");
    let batch = rig.ok(
        "execute_batch",
        json!({"script": format!("INSERT INTO \"{name}\" VALUE {{'pk':'a','sk':2}}; UPDATE \"{name}\" SET note='semi;colon' WHERE pk='a' AND sk=2")}),
    );
    assert_eq!((batch["ok"].clone(), batch["changes"].clone(), batch["affected_rows"].clone()), (json!(true), json!(2), json!(2)), "{batch}");
    assert_eq!(table.count(), 2);

    let delete = format!("DELETE FROM \"{name}\" WHERE pk='a' AND sk=1");
    assert_eq!(rig.code("execute_query", json!({"statement": delete})), "agent.dangerous_refused");
    assert_eq!(rig.code("execute_batch", json!({"script": delete})), "agent.dangerous_refused");
    assert_eq!(rig.code("execute_query", json!({"statement": format!("DROP TABLE \"{name}\"")})), "agent.dangerous_refused");
    assert_eq!(rig.code("execute_query", json!({"statement": format!("EXISTS (SELECT * FROM \"{name}\" WHERE pk='a' AND sk=1)"), "dangerous": true})), "agent.unsupported");
    assert_eq!(table.count(), 2);
    // What was put to the approver so far: the plain changes, none of the refused ones.
    let dangers = |rig: &Rig| rig.approver.asked.lock().expect("asked").iter().filter(|(_, danger)| danger.is_some()).count();
    assert_eq!(dangers(&rig), 0);

    let deleted = rig.query(&delete, json!({"dangerous": true}));
    assert!(deleted.get("affected_rows").is_none() && notes(&deleted).contains("unknown"), "{deleted}");
    assert_eq!(table.count(), 1);
    assert_eq!(dangers(&rig), 1);
    rig.query(&format!("DROP TABLE \"{name}\""), json!({"dangerous": true}));
    assert!(api("DescribeTable", json!({ "TableName": name })).is_err(), "the table is still there");

    // A refusal of the server, and nothing of the secret anywhere.
    let failed = rig.call("execute_query", json!({"statement": "SELECT * FROM \"nothing-here\""}));
    let ToolOutcome::Failure(error) = failed else { panic!("a table that is not there was read") };
    assert!(!error.message.contains(SECRET), "{}", error.message);
    let written = std::fs::read_to_string(&path).expect("the audit log");
    assert!(written.contains("DROP TABLE") && !written.contains(SECRET), "{written}");
    for line in written.lines().filter(|line| line.contains("DELETE FROM") && line.contains("\"ok\"")) {
        let entry: Value = serde_json::from_str(line).expect("a line");
        assert!(entry["rows"].is_null(), "an unknown count is logged as a number: {line}");
    }
}

/// A projection none of a page's items has is a column of `MISSING` cells, which carries the token; a token goes with its
/// statement; a page the size limit cuts is read again from the same token.
#[test]
#[ignore = "needs a DynamoDB Local of your own (see the top of the file)"]
fn pages_lose_no_row_and_no_token() {
    let table = Table::new("pages");
    let name = &table.0;
    let filler = "y".repeat(1_500);
    for n in 0..30 {
        let mut item = json!({"pk": {"S": "a"}, "sk": {"N": n.to_string()}, "fill": {"S": filler}});
        if n >= 20 {
            item["rare"] = json!({"S": "here"});
        }
        table.put(item);
    }
    let rig = rig(AgentAccess::Read, Limits::default(), None);
    let statement = format!("SELECT rare FROM \"{name}\"");
    let first = rig.query(&statement, json!({"row_limit": 10}));
    assert_eq!((first["row_count"].clone(), cell(&first, 0, "rare"), first["columns"].as_array().map(Vec::len)), (json!(10), "MISSING", Some(1)), "{first}");
    assert!(first["next_token"].is_string() && notes(&first).contains("NULL type"), "{first}");
    let (found, pages) = rig.read_all(&statement, 10, "rare");
    assert_eq!((found.len(), found.iter().filter(|value| *value == "here").count(), pages), (30, 10, 3), "{found:?}");

    let token = first["next_token"].clone();
    let other = format!("SELECT sk FROM \"{name}\"");
    let failed = rig.call("execute_query", json!({"statement": other, "next_token": token}));
    let ToolOutcome::Failure(error) = failed else { panic!("a token of another statement was taken") };
    assert!(error.message.contains("statement and connection that gave it"), "{}", error.message);

    // The second page, cut by the size limit: the note says to keep the token, and doing so goes on without a gap.
    let small = rig_with_bytes(6_000);
    let whole = format!("SELECT sk, fill FROM \"{name}\"");
    let one = small.query(&whole, json!({"row_limit": 3}));
    let token = one["next_token"].as_str().unwrap_or_else(|| panic!("no token: {}", notes(&one))).to_owned();
    let cut = small.query(&whole, json!({"row_limit": 10, "next_token": token}));
    let rows = cut["row_count"].as_u64().expect("rows");
    assert!(rows < 10 && cut.get("next_token").is_none() && notes(&cut).contains("the next_token this call had"), "{rows} {}", notes(&cut));
    let again = small.query(&whole, json!({"row_limit": rows, "next_token": token}));
    assert_eq!((again["row_count"].clone(), cell(&again, 0, "sk")), (json!(rows), "3"), "{}", notes(&again));
    assert!(again["next_token"].is_string(), "{}", notes(&again));
    // In a script the note names the tool that takes the token.
    let batch = rig.ok("execute_batch", json!({"script": format!("SELECT sk FROM \"{name}\""), "row_limit": 2}));
    let result = &batch["statements"][0]["result"];
    assert!(result["next_token"].is_string() && notes(result).contains("to execute_query with next_token"), "{batch}");
}

/// Large items: a page stops at a few times the result limit instead of reading on to its rows, and the token goes on.
#[test]
#[ignore = "needs a DynamoDB Local of your own (see the top of the file)"]
fn a_page_of_large_items_is_bounded_in_bytes() {
    let table = Table::new("large");
    let name = &table.0;
    let filler = "z".repeat(380_000);
    for n in 0..12 {
        table.put(json!({"pk": {"S": "a"}, "sk": {"N": n.to_string()}, "fill": {"S": filler}}));
    }
    let rig = rig(AgentAccess::Read, Limits::default(), None);
    let every: Vec<String> = (0..12).map(|n| n.to_string()).collect();
    for statement in [format!("SELECT * FROM \"{name}\""), format!("SELECT sk, fill FROM \"{name}\"")] {
        let first = rig.query(&statement, json!({}));
        // 1 MiB of items of 380 KB: two.
        assert_eq!((first["row_count"].clone(), first["truncated"].clone()), (json!(2), json!(true)), "{statement}: {}", notes(&first));
        assert_eq!(first["truncation"], "byte_limit", "{statement}: {first_notes}", first_notes = notes(&first));
        assert_eq!(rig.query(&statement, json!({"row_limit": 1}))["truncation"], "row_limit", "{statement}");
        assert!(first["next_token"].is_string() && notes(&first).contains("stopped at its bound"), "{}", notes(&first));
        assert_eq!(rig.read_all(&statement, 200, "sk").0, every, "{statement}");
    }
}

/// `RETURNING` gives back the item changed: counted, alone and in a script.
#[test]
#[ignore = "needs a DynamoDB Local of your own (see the top of the file)"]
fn a_returning_write_counts_what_it_returns() {
    let table = Table::new("returning");
    let name = &table.0;
    for n in 0..3 {
        table.put(json!({"pk": {"S": "a"}, "sk": {"N": n.to_string()}}));
    }
    let rig = rig(AgentAccess::ReadWrite, Limits::default(), None);
    let updated = rig.query(&format!("UPDATE \"{name}\" SET note='x' WHERE pk='a' AND sk=0 RETURNING ALL NEW *"), json!({}));
    assert_eq!((updated["affected_rows"].clone(), updated["row_count"].clone()), (json!(1), json!(1)), "{updated}");
    let batch = rig.ok(
        "execute_batch",
        json!({"script": format!("UPDATE \"{name}\" SET note='y' WHERE pk='a' AND sk=1 RETURNING ALL NEW *; UPDATE \"{name}\" SET note='z' WHERE pk='a' AND sk=2 RETURNING ALL OLD *")}),
    );
    assert_eq!((batch["changes"].clone(), batch["affected_rows"].clone()), (json!(2), json!(2)), "{batch}");
    let deleted = rig.query(&format!("DELETE FROM \"{name}\" WHERE pk='a' AND sk=0 RETURNING ALL OLD *"), json!({"dangerous": true}));
    assert_eq!(deleted["affected_rows"], 1, "{deleted}");
    assert_eq!(table.count(), 2);
    // No item was there: none came back, so none was removed, alone and in a script.
    let nothing = format!("DELETE FROM \"{name}\" WHERE pk='a' AND sk=0 RETURNING ALL OLD *");
    let none = rig.query(&nothing, json!({"dangerous": true}));
    assert_eq!((none["affected_rows"].clone(), none["row_count"].clone()), (json!(0), json!(0)), "{none}");
    assert!(!notes(&none).contains("unknown"), "{none}");
    // (A DELETE is dangerous, which a script never runs: an UPDATE that returns shows the script's total.)
    let plain = rig.query(&format!("DELETE FROM \"{name}\" WHERE pk='a' AND sk=0"), json!({"dangerous": true}));
    assert!(plain.get("affected_rows").is_none() && notes(&plain).contains("unknown"), "{plain}");
}
