//! What leaves the DynamoDB driver when an agent asks about a table, seen by a fake server that answers as DynamoDB does:
//! below access `read` no tool reads an item, and at `read` only the calls that sample do. No server or account needed.

mod common;

use common::{load_driver, DriverProvider};
use engine_agent::testing::{connection, FakeCatalog, ScriptedApprover};
use engine_agent::{AgentAccess, ApprovalDecision, ConnectionKind, Limits, ToolLayer, ToolOutcome};
use serde_json::{json, Value};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ID: &str = "fake";

/// The operations asked of the fake server, in order.
type Seen = Arc<Mutex<Vec<String>>>;

fn answer(operation: &str, body: &str) -> Value {
    let table = body.split("\"TableName\":\"").nth(1).and_then(|rest| rest.split('"').next()).unwrap_or("orders");
    match operation {
        "ListTables" => json!({"TableNames": (0..12).map(|n| format!("t{n:02}")).collect::<Vec<_>>()}),
        "DescribeTable" => json!({"Table": {
            "TableName": table,
            "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}, {"AttributeName": "city", "AttributeType": "S"}],
            "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}],
            "GlobalSecondaryIndexes": [{"IndexName": "by_city", "KeySchema": [{"AttributeName": "city", "KeyType": "HASH"}], "Projection": {"ProjectionType": "ALL"}}]
        }}),
        "DescribeTimeToLive" => json!({"TimeToLiveDescription": {"TimeToLiveStatus": "DISABLED"}}),
        "Scan" => json!({"Items": [{"pk": {"S": "a"}, "sampledfield": {"S": "x"}}], "Count": 1, "ScannedCount": 1}),
        _ => json!({"Items": []}),
    }
}

/// One connection of the driver: requests one after another until it closes.
fn serve(stream: TcpStream, seen: Seen) {
    let mut reader = BufReader::new(stream.try_clone().expect("a stream"));
    let mut writer = stream;
    loop {
        let (mut operation, mut length) = (String::new(), 0);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            let Some((name, value)) = line.split_once(':') else { continue };
            match name.to_ascii_lowercase().as_str() {
                "x-amz-target" => operation = value.trim().rsplit('.').next().unwrap_or_default().to_owned(),
                "content-length" => length = value.trim().parse().expect("a length"),
                _ => {}
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let body = String::from_utf8_lossy(&body).into_owned();
        seen.lock().expect("seen").push(operation.clone());
        // A write of the `slow` table is answered after the call has stopped waiting for it.
        if operation == "ExecuteStatement" && body.contains("slow") {
            std::thread::sleep(Duration::from_secs(3));
        }
        let reply = answer(&operation, &body).to_string();
        let head = format!("HTTP/1.1 200 OK\r\ncontent-type: application/x-amz-json-1.0\r\ncontent-length: {}\r\n\r\n", reply.len());
        if writer.write_all(head.as_bytes()).and_then(|()| writer.write_all(reply.as_bytes())).is_err() {
            return;
        }
    }
}

fn server() -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = format!("http://{}", listener.local_addr().expect("an address"));
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log = Arc::clone(&log);
            std::thread::spawn(move || serve(stream, log));
        }
    });
    (address, seen)
}

fn layer(access: AgentAccess, limits: Limits) -> (ToolLayer, Seen) {
    let (address, seen) = server();
    let uri = format!("dynamodb://local:localsecret@us-east-1?endpoint={address}");
    let provider = DriverProvider::new(load_driver("dbengine-dynamodb", ""), &[(ID, &uri)]);
    let catalog = FakeCatalog::new(vec![connection(ID, ConnectionKind::Dynamodb, Some(access))]);
    let layer = ToolLayer::new(catalog, provider, "test")
        .with_server_tools()
        .with_limits(limits)
        .with_approver(ScriptedApprover::new(ApprovalDecision::Approve, true));
    assert!(!layer.call("open_session", json!({"connection_id": ID})).is_error());
    (layer, seen)
}

/// The items read (`Scan` requests) by one call, and its answer as text.
fn scans(layer: &ToolLayer, seen: &Seen, tool: &str, mut arguments: Value) -> (usize, String) {
    seen.lock().expect("seen").clear();
    arguments["connection_id"] = json!(ID);
    let answer = match layer.call(tool, arguments.clone()) {
        ToolOutcome::Success(value) => value.to_string(),
        ToolOutcome::Failure(error) => panic!("{tool} {arguments}: {} {}", error.code, error.message),
    };
    let operations = seen.lock().expect("seen").clone();
    assert!(!operations.iter().any(|operation| operation == "Query" || operation == "GetItem"), "{tool}: {operations:?}");
    (operations.iter().filter(|operation| *operation == "Scan").count(), answer)
}

fn calls() -> Vec<(&'static str, Value)> {
    let twelve: Vec<String> = (0..12).map(|n| format!("t{n:02}")).collect();
    vec![
        ("describe_table", json!({"table": "t00"})),
        ("generate_code", json!({"table": "t00", "language": "rust"})),
        ("get_schema_context", json!({"tables": ["t00", "t01"]})),
        ("get_schema_context", json!({"tables": twelve})),
        ("get_schema_context", json!({})),
        ("search_schema", json!({"keyword": "sampledfield"})),
        ("search_schema", json!({"keyword": "city", "tables": ["t00"]})),
        ("get_ddl", json!({"name": "t00"})),
        ("get_ddl", json!({"name": "by_city", "kind": "index", "table": "t00"})),
        ("list_tables", json!({})),
        ("list_namespaces", json!({})),
    ]
}

#[test]
fn below_access_read_no_tool_reads_an_item() {
    let (layer, seen) = layer(AgentAccess::SchemaOnly, Limits::default());
    for (tool, arguments) in calls() {
        let (read, answer) = scans(&layer, &seen, tool, arguments.clone());
        assert_eq!(read, 0, "{tool} {arguments}");
        // (A search repeats its keyword only as a match, and none is found.)
        assert!(tool == "search_schema" || !answer.contains("sampledfield"), "{tool}: {answer}");
    }
}

#[test]
fn at_access_read_only_the_calls_that_sample_read_items() {
    let (layer, seen) = layer(AgentAccess::Read, Limits::default());
    // In the order of `calls`: two named tables, ten of twelve named ones, none of an unnamed namespace, none for a
    // search or a definition.
    let expected = [1, 1, 2, 10, 0, 0, 0, 0, 0, 0, 0];
    for ((tool, arguments), expected) in calls().into_iter().zip(expected) {
        let (read, answer) = scans(&layer, &seen, tool, arguments.clone());
        assert_eq!(read, expected, "{tool} {arguments}");
        if expected > 0 {
            assert!(answer.contains("sampledfield"), "{tool}: {answer}");
        }
    }
}

/// The driver stops waiting when the statement's time is up; whether the write was applied nobody knows.
#[test]
fn a_write_that_times_out_says_its_outcome_is_unknown() {
    let limits = Limits { statement_timeout: Duration::from_secs(1), ..Limits::default() };
    let (layer, seen) = layer(AgentAccess::ReadWrite, limits);
    for (tool, arguments) in [
        ("execute_query", json!({"statement": "INSERT INTO \"slow\" VALUE {'pk':'a'}"})),
        ("execute_batch", json!({"script": "INSERT INTO \"slow\" VALUE {'pk':'b'}"})),
    ] {
        seen.lock().expect("seen").clear();
        let mut arguments = arguments;
        arguments["connection_id"] = json!(ID);
        let text = match layer.call(tool, arguments) {
            ToolOutcome::Success(value) => value.to_string(),
            ToolOutcome::Failure(error) => {
                assert!(!error.retryable, "{}", error.message);
                format!("{} {}", error.code, error.message)
            }
        };
        assert!(text.contains("agent.limit") && text.contains("may have been applied") && text.contains("Read the item"), "{tool}: {text}");
        assert!(!text.contains("timeout_secs") && !text.contains("longer"), "{tool}: {text}");
        assert_eq!(seen.lock().expect("seen").iter().filter(|operation| *operation == "ExecuteStatement").count(), 1, "sent once");
    }
}
