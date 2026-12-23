//! `search_schema`: tables and columns by keyword, through one catalog statement or by listing and
//! describing, with what was not searched said in the answer.

use engine_agent::schema::{spec, validate};
use engine_agent::testing::{connection, Behavior, FakeCatalog, FakeProvider, FakeSession};
use engine_agent::{
    AgentAccess, AgentError, ConnectionKind, ToolLayer, ToolName, ToolOutcome,
};
use engine_agent::result::{QueryResult, ResultColumn, Truncation};
use engine_agent::table::{ColumnDescription, TableDescription};
use bson::{doc, Bson};
use serde_json::{json, Value};
use std::sync::Arc;

const ID: &str = "c1";

struct Rig {
    layer: ToolLayer,
    session: Arc<FakeSession>,
}

fn rig_with(kind: ConnectionKind, access: AgentAccess, set: impl FnOnce(&mut FakeSession)) -> Rig {
    let mut session = FakeSession::new(kind);
    set(&mut session);
    let session = session.arc();
    let provider = FakeProvider::new();
    provider.with_session(ID, Arc::clone(&session));
    let catalog = FakeCatalog::new(vec![connection(ID, kind, Some(access))]);
    let layer = ToolLayer::new(catalog, provider, "test");
    if access > AgentAccess::Off {
        let opened = layer.call("open_session", json!({"connection_id": ID}));
        assert!(matches!(opened, ToolOutcome::Success(_)), "{opened:?}");
    }
    Rig { layer, session }
}

fn rig(kind: ConnectionKind) -> Rig {
    rig_with(kind, AgentAccess::SchemaOnly, |_| {})
}

impl Rig {
    fn search(&self, mut args: Value) -> ToolOutcome {
        args["connection_id"] = json!(ID);
        let outcome = self.layer.call("search_schema", args);
        if let ToolOutcome::Success(value) = &outcome {
            validate(&spec(ToolName::SearchSchema).output_schema, value).unwrap_or_else(|error| panic!("{error}\n{value}"));
        }
        outcome
    }

    fn found(&self, args: Value) -> Value {
        match self.search(args) {
            ToolOutcome::Success(value) => value,
            ToolOutcome::Failure(error) => panic!("{error:?}"),
        }
    }
}

/// `table.column` (or `table`) of every match, in order.
fn names(result: &Value) -> Vec<String> {
    result["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| match one["column"].as_str() {
            Some(column) => format!("{}.{column}", one["table"].as_str().unwrap()),
            None => one["table"].as_str().unwrap().to_owned(),
        })
        .collect()
}

fn notes(result: &Value) -> String {
    result["notes"].to_string()
}

fn table(schema: Option<&str>, name: &str, columns: &[(&str, &str, Option<&str>)]) -> TableDescription {
    TableDescription {
        name: name.into(),
        database: Some("main".into()),
        schema: schema.map(str::to_owned),
        columns: columns
            .iter()
            .map(|(name, data_type, comment)| ColumnDescription {
                name: (*name).into(),
                data_type: (*data_type).into(),
                nullable: true,
                primary_key: false,
                default: None,
                comment: comment.map(str::to_owned),
            })
            .collect(),
        primary_key: Vec::new(),
        unique_columns: Vec::new(),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        ddl: None,
        ddl_truncated: false,
    }
}

#[test]
fn listing_and_describing_finds_names_and_comments_in_every_schema() {
    let rig = rig_with(ConnectionKind::Trino, AgentAccess::SchemaOnly, |session| {
        session.info.supports_schemas = true;
        session.schemas = vec!["sales".into(), "hr".into(), "information_schema".into()];
    });
    *rig.session.tables.lock().unwrap() = vec![
        table(Some("sales"), "orders", &[("id", "bigint", None), ("buyer_email", "varchar", None)]),
        table(Some("hr"), "people", &[("mail", "varchar", Some("Work E-Mail address"))]),
        table(Some("information_schema"), "email_catalog", &[]),
    ];
    rig.session.table_comments.lock().unwrap().insert("people".into(), "everyone with an email".into());
    let result = rig.found(json!({"keyword": "  EMAIL "}));
    assert_eq!(names(&result), ["orders.buyer_email", "people"]);
    assert_eq!(result["matches"][0], json!({"schema": "sales", "table": "orders", "column": "buyer_email", "type": "varchar", "matched": ["name"]}));
    assert_eq!(result["matches"][1]["matched"], json!(["comment"]));
    assert_eq!((result["tables_searched"].as_u64(), result["complete"].as_bool()), (Some(2), Some(true)));
    let by_comment = rig.found(json!({"keyword": "e-mail"}));
    assert_eq!(names(&by_comment), ["people.mail"]);
    // Narrowed to a schema, or to tables by name.
    assert_eq!(names(&rig.found(json!({"keyword": "mail", "schema": "hr"}))), ["people.mail", "people"]);
    let narrowed = rig.found(json!({"keyword": "mail", "tables": ["orders", "gone"]}));
    assert_eq!(names(&narrowed), ["orders.buyer_email"]);
    assert!(!narrowed["complete"].as_bool().unwrap() && notes(&narrowed).contains("not found: gone"), "{narrowed}");
}

#[test]
fn an_unreadable_table_is_reported_and_does_not_sink_the_search() {
    let rig = rig(ConnectionKind::Cassandra);
    *rig.session.tables.lock().unwrap() =
        vec![table(None, "locked", &[("code", "text", None)]), table(None, "open", &[("code", "text", None)])];
    rig.session.unreadable.lock().unwrap().push("locked".into());
    let result = rig.found(json!({"keyword": "code"}));
    assert_eq!(names(&result), ["open.code"]);
    assert_eq!((result["tables_searched"].as_u64(), result["complete"].as_bool()), (Some(1), Some(false)));
    assert!(notes(&result).contains("could not be read: locked"), "{result}");
}

#[test]
fn no_more_than_250_tables_are_described_and_the_answer_says_so() {
    let rig = rig(ConnectionKind::Cassandra);
    *rig.session.tables.lock().unwrap() =
        (0..260).map(|at| table(None, &format!("t{at:03}"), &[("code", "text", None)])).collect();
    let result = rig.found(json!({"keyword": "code", "limit": 1000}));
    // The limit is clamped to 100, and says what it cut.
    assert_eq!(result["matches"].as_array().unwrap().len(), 100);
    assert_eq!((result["total_matches"].as_u64(), result["tables_searched"].as_u64()), (Some(250), Some(250)));
    let text = notes(&result);
    assert!(text.contains("10 more table(s)") && text.contains("250 matches, the first 100"), "{text}");
    assert_eq!(result["complete"], false);
    // Names beyond the cap are still matched.
    assert_eq!(names(&rig.found(json!({"keyword": "t259"}))), ["t259"]);
}

fn catalog_rows(rows: &[[&str; 6]], truncated: bool) -> QueryResult {
    let columns = ["a", "b", "c", "d", "e", "f"].map(|name| ResultColumn { name: name.into(), data_type: "text".into() });
    QueryResult {
        columns: columns.to_vec(),
        row_count: rows.len(),
        rows: rows.iter().map(|row| row.map(str::to_owned).to_vec()).collect(),
        truncated,
        truncation: truncated.then_some(Truncation::RowLimit),
        cells_truncated: 0,
        affected_rows: None,
        row_limit: rows.len(),
        read_only_enforced: true,
        elapsed_ms: 1,
        paging: Default::default(),
    }
}

#[test]
fn a_catalog_statement_answers_and_never_holds_the_keyword() {
    let rig = rig_with(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly, |session| session.info.supports_schemas = true);
    rig.session.set_behavior(Behavior::Script(Box::new(|request, _| {
        assert!(!request.text.contains("o'r%"), "{}", request.text);
        assert!(request.text.contains("pg_catalog.pg_class") && request.read_only, "{}", request.text);
        Ok(catalog_rows(
            &[
                ["public", "O'R%_log", "", "id", "integer", ""],
                ["public", "O'R%_log", "", "note", "text", "about o'r% things"],
                ["public", "other", "", "", "", ""],
            ],
            false,
        ))
    })));
    let result = rig.found(json!({"keyword": "o'r%"}));
    assert_eq!(names(&result), ["O'R%_log", "O'R%_log.note"]);
    assert_eq!((result["tables_searched"].as_u64(), result["complete"].as_bool()), (Some(2), Some(true)));
    assert_eq!(result["matches"][0]["schema"], "public");
    assert_eq!(rig.session.run_count(), 1);
}

#[test]
fn a_cut_catalog_read_is_not_called_complete_and_a_refused_one_falls_back() {
    let rig = rig(ConnectionKind::Sqlite);
    rig.session.set_behavior(Behavior::Script(Box::new(|_, _| {
        Ok(catalog_rows(&[["", "orders", "", "id", "INTEGER", ""]], true))
    })));
    let result = rig.found(json!({"keyword": "zzz"}));
    assert!(result["matches"].as_array().unwrap().is_empty());
    assert!(!result["complete"].as_bool().unwrap() && notes(&result).contains("larger than one search reads"), "{result}");

    let rig = self::rig(ConnectionKind::Sqlite);
    *rig.session.tables.lock().unwrap() = vec![table(None, "orders", &[("total", "REAL", None)])];
    rig.session.set_behavior(Behavior::Fail(AgentError::driver("query.failed", "no such table-valued function", false)));
    let result = rig.found(json!({"keyword": "total"}));
    assert_eq!(names(&result), ["orders.total"]);
    assert_eq!(result["complete"], true);
}

#[test]
fn bad_arguments_redis_and_access_off_are_refused() {
    let sql = rig(ConnectionKind::Sqlite);
    for args in [json!({"keyword": "   "}), json!({"keyword": "x".repeat(129)}), json!({}), json!({"keyword": "x", "tables": vec!["t"; 51]})] {
        assert_eq!(sql.search(args.clone()).code(), Some("agent.invalid_arguments"), "{args}");
    }
    assert_eq!(sql.session.run_count(), 0);
    let redis = rig(ConnectionKind::Redis);
    let refused = redis.search(json!({"keyword": "user"}));
    assert_eq!(refused.code(), Some("agent.unsupported"));
    let text = refused.to_text();
    assert!(text.contains("SCAN") && text.contains("MATCH") && text.contains("execute_redis_command"), "{text}");
    let off = rig_with(ConnectionKind::Sqlite, AgentAccess::Off, |_| {});
    assert_eq!(off.search(json!({"keyword": "user"})).code(), Some("agent.access_denied"));
}

fn mongo(access: AgentAccess) -> Rig {
    let rig = rig_with(ConnectionKind::MongoDb, access, |session| {
        session.databases = vec!["shop".into()];
    });
    *rig.session.tables.lock().unwrap() = vec![table(None, "orders", &[]), table(None, "emails", &[])];
    rig.session.set_mongo(|_, command, _| {
        let documents = match command["find"].as_str() {
            Some("orders") => vec![Bson::Document(doc! {"_id": 1, "buyer": {"email": "a@example.com"}})],
            _ => Vec::new(),
        };
        Ok(Bson::Document(doc! {"cursor": {"firstBatch": documents, "id": 0_i64, "ns": "shop.orders"}, "ok": 1.0}).into_canonical_extjson())
    });
    rig
}

#[test]
fn mongodb_field_names_need_read() {
    let schema_only = mongo(AgentAccess::SchemaOnly);
    let result = schema_only.found(json!({"keyword": "email"}));
    assert_eq!(names(&result), ["emails"]);
    assert!(schema_only.session.mongo_calls().is_empty(), "no document is read");
    assert!(!result["complete"].as_bool().unwrap() && notes(&result).contains("needs access `read`"), "{result}");

    let read = mongo(AgentAccess::Read);
    let result = read.found(json!({"keyword": "email"}));
    assert_eq!(names(&result), ["emails", "orders.buyer.email"]);
    assert_eq!((result["tables_searched"].as_u64(), result["complete"].as_bool()), (Some(2), Some(true)));
    assert_eq!(read.session.mongo_calls().len(), 2);
}

#[test]
fn nats_names_of_streams_buckets_and_stores_are_searched() {
    let rig = rig(ConnectionKind::Nats);
    // The fake answers each list with one row: the driver's query kind.
    let result = rig.found(json!({"keyword": "streams"}));
    assert_eq!(names(&result), ["nats.streams"; 3]);
    let groups: Vec<_> = result["matches"].as_array().unwrap().iter().map(|one| one["schema"].as_str().unwrap()).collect();
    assert_eq!(groups, ["streams", "kv", "objects"]);
    assert_eq!(rig.found(json!({"keyword": "streams", "schema": "kv"}))["total_matches"], 1);
}

#[test]
fn kafka_topics_are_matched_by_name_and_never_described() {
    let rig = rig_with(ConnectionKind::Kafka, AgentAccess::SchemaOnly, |session| {
        session.info.supports_schemas = true;
        session.schemas = vec!["topics".into()];
    });
    *rig.session.tables.lock().unwrap() = vec![table(Some("topics"), "orders.created", &[])];
    // Describing it would fail: a topic is only listed.
    rig.session.unreadable.lock().unwrap().push("orders.created".into());
    let result = rig.found(json!({"keyword": "orders."}));
    assert_eq!(names(&result), ["orders.created"]);
    assert_eq!((result["tables_searched"].as_u64(), result["complete"].as_bool()), (Some(1), Some(true)));
    assert!(notes(&result).contains("no declared columns"), "{result}");
}

#[test]
fn an_unknown_database_or_schema_is_not_called_complete() {
    let rig = rig_with(ConnectionKind::Cassandra, AgentAccess::SchemaOnly, |session| session.databases = vec!["shop".into()]);
    let result = rig.found(json!({"keyword": "email", "database": "shpo"}));
    assert_eq!(result["complete"], false, "{result}");
    assert!(notes(&result).contains("found in database `shpo`: check the names with list_namespaces"), "{result}");

    let rig = rig_with(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly, |session| session.info.supports_schemas = true);
    rig.session.set_behavior(Behavior::Script(Box::new(|_, _| Ok(catalog_rows(&[], false)))));
    let result = rig.found(json!({"keyword": "email", "schema": "pubic"}));
    assert_eq!(result["complete"], false, "{result}");
    assert!(notes(&result).contains("in schema `pubic` of database `main`"), "{result}");
}

#[test]
fn schema_on_a_connection_without_schemas_is_ignored_and_said() {
    let rig = rig(ConnectionKind::Cassandra);
    *rig.session.tables.lock().unwrap() = vec![table(None, "orders", &[("email", "text", None)])];
    let result = rig.found(json!({"keyword": "email", "schema": "other"}));
    assert_eq!(names(&result), ["orders.email"]);
    assert!(result["matches"][0].get("schema").is_none(), "{result}");
    assert!(notes(&result).contains("`schema` was ignored"), "{result}");
}

#[test]
fn a_passing_failure_of_the_catalog_read_is_an_error_and_a_refusal_is_said() {
    let rig = rig(ConnectionKind::Sqlite);
    *rig.session.tables.lock().unwrap() = vec![table(None, "orders", &[("total", "REAL", None)])];
    rig.session.set_behavior(Behavior::Fail(AgentError::driver("query.failed", "database is locked", true)));
    let failed = rig.search(json!({"keyword": "total"}));
    assert_eq!(failed.code(), Some("query.failed"), "{}", failed.to_text());
    rig.session.set_behavior(Behavior::Fail(AgentError::driver("query.failed", "permission denied for sqlite_master", false)));
    let result = rig.found(json!({"keyword": "total"}));
    assert_eq!(names(&result), ["orders.total"]);
    assert!(notes(&result).contains("listed and described one by one") && notes(&result).contains("permission denied"), "{result}");
}

#[test]
fn partitions_matched_by_name_only_are_counted_in_a_note() {
    let rig = rig_with(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly, |session| session.info.supports_schemas = true);
    rig.session.set_behavior(Behavior::Script(Box::new(|_, _| {
        Ok(catalog_rows(
            &[
                ["public", "events", "", "happened", "date", ""],
                ["public", "events_p1", "", "", "partition", ""],
                ["public", "events_p2", "", "", "partition", ""],
                ["public", "empty", "", "", "", ""],
            ],
            false,
        ))
    })));
    let result = rig.found(json!({"keyword": "events_p"}));
    assert_eq!(names(&result), ["events_p1", "events_p2"]);
    assert_eq!(result["complete"], true);
    assert!(notes(&result).contains("2 partition(s) were matched by name only"), "{result}");
}
