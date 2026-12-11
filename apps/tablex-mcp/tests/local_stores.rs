//! `query_history`, `list_snippets` and `get_snippet` through the real server over the real stores:
//! the app's query history in `tablex.db` and its `snippets.json`, in a temporary data dir. The
//! server only reads them, scrubs what comes back, and shows the history of the connections whose
//! access is `read`.

mod support;

use engine_storage::history::{self, Record};
use serde_json::{json, Value};
use support::*;

fn record(connection: &str, database: &str, statement: &str, error: Option<&str>) {
    history::record(&Record {
        conn_uuid: connection,
        database,
        collection: "",
        filter: statement,
        project: "",
        sort: "",
        skip: 0,
        limit: 0,
        max_time_ms: 0,
        result_count: 3,
        error,
        duration_ms: Some(7),
        kind: history::KIND_QUERY,
        conn_name: Some("a name"),
    })
    .unwrap();
}

#[tokio::test]
async fn the_history_of_the_connections_the_agent_may_read_comes_back_scrubbed() {
    let fixture = Fixture::new();
    let read = fixture.connection(Some("read"));
    let schema_only = fixture.connection(Some("schema_only"));
    record(&read.id, "main", "SELECT label FROM items WHERE label = 'alpha'", None);
    // An old row may hold what the app now hides before it writes.
    record(&read.id, "main", "SELECT 'postgres://app:s3cretpw@db.internal/shop'", Some("password=hunter2xyz rejected"));
    record(&schema_only.id, "main", "SELECT * FROM only_schema_access", None);
    let harness = Harness::start(fixture).await;

    let all = harness.call("query_history", json!({})).await;
    assert_eq!(code(&all), "ok", "{}", text(&all));
    let body = structured(&all);
    let statements: Vec<&str> = body["runs"].as_array().unwrap().iter().map(|run| run["statement"].as_str().unwrap()).collect();
    assert_eq!(statements.len(), 2, "only the connection that allows `read`: {body}");
    let shown = body.to_string();
    for secret in ["s3cretpw", "hunter2xyz", "only_schema_access"] {
        assert!(!shown.contains(secret), "{secret} in {shown}");
    }
    let failed = body["runs"].as_array().unwrap().iter().find(|run| run["status"] == "failed").unwrap();
    assert_eq!((failed["connection_id"].as_str(), failed["duration_ms"].as_u64(), failed["kind"].as_str()), (Some(read.id.as_str()), Some(7), Some("query")));
    assert!(failed["at"].as_str().unwrap().ends_with('Z'));

    let one = harness.call("query_history", json!({"connection_id": read.id, "text": "label", "status": "ok"})).await;
    assert_eq!(structured(&one)["count"], 1, "{}", text(&one));
    let denied = harness.call("query_history", json!({"connection_id": schema_only.id})).await;
    assert_eq!(code(&denied), "agent.access_denied", "{}", text(&denied));
    let bad = harness.call("query_history", json!({"since": "last week"})).await;
    assert_eq!(code(&bad), "agent.invalid_arguments", "{}", text(&bad));
}

#[tokio::test]
async fn the_snippets_file_of_the_app_is_listed_and_read_with_secrets_hidden() {
    let folder = shared().data_dir().join("tablex");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("snippets.json"),
        json!({"version": 1, "snippets": [
            {"id": "snip-1", "name": "Top rows", "prefix": "top", "body": "SELECT * FROM ${1:table} LIMIT 10;$0"},
            {"id": "snip-2", "name": "New user", "prefix": "nu", "body": "CREATE USER u IDENTIFIED BY 'hunter2xyz';"}
        ]})
        .to_string(),
    )
    .unwrap();
    let harness = Harness::start(Fixture::new()).await;
    let listed = structured(&harness.call("list_snippets", json!({"text": "top"})).await);
    assert_eq!((listed["count"].as_u64(), listed["snippets"][0]["id"].as_str()), (Some(1), Some("snip-1")));
    let top = structured(&harness.call("get_snippet", json!({"snippet": "top"})).await);
    assert_eq!(top["body"], "SELECT * FROM ${1:table} LIMIT 10;$0");
    let user = harness.call("get_snippet", json!({"snippet": "snip-2"})).await;
    let user: Value = structured(&user);
    assert!(!user.to_string().contains("hunter2xyz") && user["body"].as_str().unwrap().contains("'***'"), "{user}");
    // A newer file is refused with its own words, and left alone.
    std::fs::write(folder.join("snippets.json"), r#"{"version": 9, "snippets": []}"#).unwrap();
    let newer = harness.call("list_snippets", json!({})).await;
    assert_eq!(code(&newer), "snippets.unreadable", "{}", text(&newer));
    assert!(text(&newer).contains("newer version"));
    assert_eq!(std::fs::read_to_string(folder.join("snippets.json")).unwrap(), r#"{"version": 9, "snippets": []}"#);
    std::fs::remove_file(folder.join("snippets.json")).unwrap();
    assert_eq!(structured(&harness.call("list_snippets", json!({})).await)["count"], 0);
}

#[tokio::test]
async fn the_dashboards_of_the_app_are_listed_and_read_as_definitions_with_secrets_hidden() {
    let folder = shared().data_dir().join("tablex").join("Projects").join("General").join("Dashboards");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("sales.toml"),
        r#"format = 1
name = "Sales overview"
refresh = "5m"

[[filter]]
name = "region"
type = "choice"
default = "EU"
choices = ["EU", "US"]

[[widget]]
id = "w1"
title = "Orders"
connection = "c1"
database = "shop"
query = "SELECT day, count(*) AS n FROM orders WHERE region = :region AND token = 'password=hunter2xyz'"
view = "line"
[widget.columns]
x = "day"
y = ["n"]
[widget.layout]
x = 0
y = 0
w = 6
h = 4
"#,
    )
    .unwrap();
    std::fs::write(folder.join("broken.toml"), "[[widget").unwrap();
    let harness = Harness::start(Fixture::new()).await;
    let listed = structured(&harness.call("list_dashboards", json!({"text": "sales"})).await);
    assert_eq!((listed["count"].as_u64(), listed["dashboards"][0]["id"].as_str(), listed["dashboards"][0]["widgets"].as_u64(), listed["dashboards"][0]["refresh"].as_str()), (Some(1), Some("sales"), Some(1), Some("5m")), "{listed}");
    let one = harness.call("get_dashboard", json!({"dashboard": "Sales overview"})).await;
    assert_eq!(code(&one), "ok", "{}", text(&one));
    let body = structured(&one);
    assert_eq!((body["filters"][0]["name"].as_str(), body["widgets"][0]["view"].as_str(), body["widgets"][0]["y"][0].as_str(), body["widgets"][0]["width"].as_u64()), (Some("region"), Some("line"), Some("n"), Some(6)), "{body}");
    assert!(body["widgets"][0]["query"].as_str().unwrap().contains(":region"));
    assert!(!body.to_string().contains("hunter2xyz"), "{body}");
    let missing = harness.call("get_dashboard", json!({"dashboard": "nope"})).await;
    assert_eq!(code(&missing), "describe.not_found", "{}", text(&missing));
    // Reading never writes: the broken file is as it was.
    assert_eq!(std::fs::read_to_string(folder.join("broken.toml")).unwrap(), "[[widget");
}
