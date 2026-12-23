// Live verification of the DynamoDB integration of the app, through the REAL driver and the real UI, against DynamoDB Local.
// `#[ignore]`d: it needs a server of its own that may create and delete tables (never an AWS account):
//
//   docker run -d -p 127.0.0.1:18000:8000 amazon/dynamodb-local
//   TABLEX_TEST_DYNAMODB_URI='dynamodb://test:test@us-east-1?endpoint=http%3A%2F%2F127.0.0.1%3A18000' \
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_dynamodb
//
// Every table the tests make is named `cf_ddb_<random>`, and is deleted again, pass or fail.

const DYNAMODB_DRIVER: (&str, &str) = ("dbengine-dynamodb", "");

/// One request of DynamoDB's JSON API, for what the driver has no statement for (a table and typed items): DynamoDB Local takes
/// any signature, so the request only names its key and region. The reply's JSON.
fn ddb_call(uri: &str, target: &str, body: &serde_json::Value) -> serde_json::Value {
    use std::io::{Read as _, Write as _};
    let endpoint = url::Url::parse(uri).unwrap().query_pairs().find(|(key, _)| key == "endpoint").map(|(_, value)| value.into_owned()).expect("an endpoint: a DynamoDB Local, never AWS");
    let address = endpoint.strip_prefix("http://").expect("a plain local endpoint").trim_end_matches('/').to_owned();
    assert!(address.starts_with("127.0.0.1:") || address.starts_with("localhost:"), "a local server only: {address}");
    let body = body.to_string();
    let mut stream = std::net::TcpStream::connect(&address).expect("DynamoDB Local answers");
    write!(
        stream,
        "POST / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Type: application/x-amz-json-1.0\r\nX-Amz-Target: DynamoDB_20120810.{target}\r\nX-Amz-Date: 20260101T000000Z\r\nAuthorization: AWS4-HMAC-SHA256 Credential=test/20260101/us-east-1/dynamodb/aws4_request, SignedHeaders=host, Signature=0\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let (head, body) = reply.split_once("\r\n\r\n").expect("an HTTP reply");
    assert!(head.starts_with("HTTP/1.1 200"), "{target}: {head}\n{body}");
    // The body may come chunked: the JSON is what lies between the first and the last brace.
    let (from, to) = (body.find('{').expect("a JSON reply"), body.rfind('}').expect("a JSON reply"));
    serde_json::from_str(&body[from..=to]).unwrap_or_else(|error| panic!("{target}: {error}: {body}"))
}

/// Deletes the table the test made, on success and on a panic alike.
struct DynamoCleanup(String, String);

impl Drop for DynamoCleanup {
    fn drop(&mut self) {
        let (uri, table) = (self.0.clone(), self.1.clone());
        let _ = std::panic::catch_unwind(move || ddb_call(&uri, "DeleteTable", &serde_json::json!({ "TableName": table })));
    }
}

/// `pk` (string) + `sk` (number), an index on `city`. Partition `a` holds the typed values (row `a/2` has no `note`, row
/// `a/1` a NULL one), partition `p` rows to page through.
fn ddb_make(uri: &str, table: &str) {
    use serde_json::json;
    ddb_call(
        uri,
        "CreateTable",
        &json!({
            "TableName": table,
            "BillingMode": "PAY_PER_REQUEST",
            "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}, {"AttributeName": "sk", "AttributeType": "N"}, {"AttributeName": "city", "AttributeType": "S"}],
            "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}, {"AttributeName": "sk", "KeyType": "RANGE"}],
            "GlobalSecondaryIndexes": [{"IndexName": "by_city", "KeySchema": [{"AttributeName": "city", "KeyType": "HASH"}], "Projection": {"ProjectionType": "ALL"}}]
        }),
    );
    let put = |item: serde_json::Value| ddb_call(uri, "PutItem", &json!({ "TableName": table, "Item": item }));
    put(json!({"pk": {"S": "a"}, "sk": {"N": "1"}, "name": {"S": "alpha"}, "note": {"NULL": true}, "n": {"N": "10"}, "tags": {"SS": ["x", "y"]},
        "meta": {"M": {"k": {"S": "v"}}}, "raw": {"B": "Cv8="}, "flag": {"BOOL": true}, "city": {"S": "hue"}}));
    put(json!({"pk": {"S": "a"}, "sk": {"N": "2"}, "name": {"S": "beta"}, "n": {"N": "20"}}));
    put(json!({"pk": {"S": "a"}, "sk": {"N": "3"}, "name": {"S": "gamma"}, "n": {"N": "30"}, "deep": {"M": {"s": {"SS": ["q"]}}}}));
    for n in 1..=7 {
        put(json!({"pk": {"S": "p"}, "sk": {"N": n.to_string()}, "name": {"S": format!("page{n}")}}));
    }
}

/// The item of `pk` / `sk` as the server holds it, with its types.
fn ddb_item(uri: &str, table: &str, pk: &str, sk: u32) -> serde_json::Value {
    let request = serde_json::json!({"TableName": table, "ConsistentRead": true, "Key": {"pk": {"S": pk}, "sk": {"N": sk.to_string()}}});
    ddb_call(uri, "GetItem", &request)["Item"].take()
}

/// Turns the rig's tab into the table tab of `table` the way the sidebar does.
fn ddb_open(rig: &mut SqlRig<'_>, region: &str, table: &str) {
    let tab = rig.tab;
    let (region, table) = (region.to_owned(), table.to_owned());
    rig.app.update(rig.visual, |this, cx| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.database = region.clone();
        target.schema = Some(region);
        target.collection = table;
        target.query_mode = Some(QueryMode::SqlTable);
        target.applied_where.clear();
        target.applied_order_by.clear();
        this.workspace.runtime_mut(tab).unwrap().structure_columns.clear();
        this.workspace.runtime_mut(tab).unwrap().pagination.reset();
        this.run_active_tab_query(cx);
    });
    ddb_wait(rig, "the table tab");
    rig.wait_structure();
}

fn ddb_wait(rig: &mut SqlRig<'_>, what: &'static str) {
    rig.wait_status(what, |status| matches!(status, crate::query::QueryStatus::Ready { .. } | crate::query::QueryStatus::Failed(_)));
    vl_ok(rig, what);
}

/// The grid row whose `pk` and `sk` read so.
fn ddb_row(rig: &SqlRig<'_>, pk: &str, sk: &str) -> usize {
    let (pks, sks) = (search_cells(rig, "pk"), search_cells(rig, "sk"));
    (0..pks.len()).find(|row| pks[*row] == pk && sks[*row] == sk).unwrap_or_else(|| panic!("no row {pk}/{sk}: {pks:?} {sks:?}"))
}

fn ddb_state(rig: &SqlRig<'_>, row: usize, column: usize) -> crate::grid::CellState {
    rig.app.read_with(rig.visual, |this, _| this.active_grid().cell_state(CellPosition { row, column }))
}

fn ddb_note(rig: &SqlRig<'_>) -> Option<String> {
    let tab = rig.tab;
    rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().read_note.clone())
}

/// Next or Previous, waited for.
fn ddb_page(rig: &mut SqlRig<'_>, forward: bool) {
    let tab = rig.tab;
    let before = rig.paging().0;
    rig.app.update(rig.visual, |this, cx| this.page_tab_query(tab, forward, cx));
    let (app, expected) = (rig.app.clone(), if forward { before + 1 } else { before - 1 });
    wait_until(rig.visual, "the other page", |visual| app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().pagination.page() == expected));
    settle(rig.visual);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_verify_dynamodb_browses_pages_edits_by_key_and_drops_a_table(cx: &mut TestAppContext) {
    use crate::grid::CellState;
    use serde_json::json;
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_make(&uri, &table);
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &uri);
    let key = rig.key.clone();
    let tab = rig.tab;

    // 1. The navigator: one database, the region; its tables; a table's columns and indexes.
    rig.expand(&connection_node(&key));
    let regions = rig.tree_children(&connection_node(&key));
    assert_eq!(regions, ["us-east-1"]);
    let region = regions[0].clone();
    rig.expand(&database_node(&key, &region));
    let schema = schema_node(&key, &region, &region);
    rig.expand(&schema);
    assert_eq!(rig.tree_children(&schema), ["Tables"]);
    let tables = group_node(&key, &region, &region, ObjectGroup::Tables);
    rig.expand(&tables);
    assert!(rig.tree_children(&tables).contains(&table), "{:?}", rig.tree_children(&tables));
    let node = object_node(&key, &region, &region, &table);
    rig.expand(&node);
    assert_eq!(rig.tree_children(&node), ["Columns", "Indexes"]);
    let actions = rig.app.read_with(rig.visual, |this, _| this.search_menu_actions(&node));
    assert_eq!(actions, [crate::app::object_actions::search::SearchAction::DropTable]);
    let menu = rig.app.read_with(rig.visual, |this, _| (this.object_menu_items(&node), this.find_data_supported(&key), this.transfer_connections().len()));
    assert!(menu.0.is_empty() && !menu.1 && menu.2 == 0, "no DDL, search, import or transfer: {menu:?}");

    // 2. A table tab: no schema in its statement, the keys first, a missing attribute told from a NULL one.
    ddb_open(&mut rig, &region, &table);
    let statement = rig.app.read_with(rig.visual, |this, _| this.sql_table_statement(this.workspace.tab(tab).unwrap())).unwrap();
    assert_eq!(statement, format!("SELECT * FROM \"{table}\""));
    assert_eq!(rig.rows(), 10);
    let (pk, sk, note, name, n, tags, raw, deep) = (
        ca_column(&mut rig, "pk"),
        ca_column(&mut rig, "sk"),
        ca_column(&mut rig, "note"),
        ca_column(&mut rig, "name"),
        ca_column(&mut rig, "n"),
        ca_column(&mut rig, "tags"),
        ca_column(&mut rig, "raw"),
        ca_column(&mut rig, "deep"),
    );
    assert_eq!((pk, sk), (0, 1));
    let (null_row, missing_row) = (ddb_row(&rig, "a", "1"), ddb_row(&rig, "a", "2"));
    assert_eq!(ddb_state(&rig, null_row, note), CellState::Null);
    assert_eq!(ddb_state(&rig, missing_row, note), CellState::Missing);
    let keys: Vec<String> = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().structure_columns.iter().filter(|column| column.primary_key).map(|column| column.name.clone()).collect());
    assert_eq!(keys, ["pk", "sk"]);
    // Only the one item with a NULL `note` counts; the nine without one do not.
    let nulls = rig.app.read_with(rig.visual, |this, _| this.active_grid().source().null_counts()[note]);
    assert_eq!(nulls, 1);
    assert_eq!(ddb_note(&rig), None, "an unfiltered scan reads what it shows");
    assert!(rig.app.read_with(rig.visual, |this, _| this.partiql_sort_column(tab)).is_none(), "a scan has no order");

    // 3. Properties: keys, the index, billing and the CreateTable request.
    let properties = engine_driver_api::sql::SqlObjectRef { database: Some(region.clone()), schema: None, object: table.clone() };
    let described = rig.session.lock().unwrap().describe_object(&serde_json::to_value(&properties).unwrap()).expect("the table is described");
    let described = serde_json::to_string(&described).unwrap();
    for text in ["by_city", "partition key", "billing", "PAY_PER_REQUEST"] {
        assert!(described.contains(text), "{text}: {described}");
    }

    // 4. A Query once the partition key is fixed, ordered by the sort key; a filter that has to scan says so.
    rig.rerun_table("\"pk\" = 'a'", "\"sk\" DESC");
    vl_ok(&mut rig, "the query");
    assert_eq!(search_cells(&rig, "sk"), ["3", "2", "1"]);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.partiql_sort_column(tab)), Some(ca_column(&mut rig, "sk")));
    assert_eq!(ddb_note(&rig), None);
    rig.rerun_table("\"n\" >= 20", "");
    assert_eq!(rig.rows(), 2);
    assert!(ddb_note(&rig).is_some_and(|note| note.contains("10")), "{:?}", ddb_note(&rig));

    // 5. The filter builder's conditions, run by the server or the driver.
    {
        use crate::sql_filter::{SqlFilterColumnKind as Kind, SqlFilterConjunction as Join, SqlFilterMode as Mode, SqlFilterRule, TextCast};
        let dialect = crate::sql_table::SqlDialect::DYNAMODB;
        let rule = |column: &str, mode: Mode, value: &str, end: &str, conjunction: Join| SqlFilterRule {
            column: column.into(),
            mode,
            value: value.into(),
            end_value: end.into(),
            conjunction,
            ..SqlFilterRule::default()
        };
        let kind_of = |column: &str| match column {
            "sk" | "n" => Kind::Number,
            "raw" => Kind::Other,
            _ => Kind::Text,
        };
        let cases: [(Vec<SqlFilterRule>, &[&str]); 9] = [
            (vec![rule("name", Mode::Like, "lph", "", Join::And)], &["a/1"]),
            (vec![rule("name", Mode::BeginsWith, "bet", "", Join::And)], &["a/2"]),
            (vec![rule("note", Mode::IsNull, "", "", Join::And)], &["a/1"]),
            (vec![rule("pk", Mode::Equals, "a", "", Join::And), rule("note", Mode::IsMissing, "", "", Join::And)], &["a/2", "a/3"]),
            (vec![rule("note", Mode::IsNotMissing, "", "", Join::And)], &["a/1"]),
            (vec![rule("n", Mode::In, "10, 30", "", Join::And)], &["a/1", "a/3"]),
            (vec![rule("pk", Mode::Equals, "a", "", Join::And), rule("n", Mode::NotIn, "10, 30", "", Join::And)], &["a/2"]),
            (vec![rule("pk", Mode::Equals, "a", "", Join::And), rule("n", Mode::NotBetween, "15", "25", Join::And)], &["a/1", "a/3"]),
            (vec![rule("name", Mode::Equals, "alpha", "", Join::And), rule("name", Mode::Equals, "beta", "", Join::Or)], &["a/1", "a/2"]),
        ];
        for (rules, expected) in cases {
            let condition = crate::sql_filter::build_where_with(dialect, TextCast::PartiQl, &rules, kind_of).unwrap();
            rig.rerun_table(&condition, "");
            vl_ok(&mut rig, "the filter");
            let mut found: Vec<String> = search_cells(&rig, "pk").into_iter().zip(search_cells(&rig, "sk")).map(|(pk, sk)| format!("{pk}/{sk}")).collect();
            found.sort();
            assert_eq!(found, expected, "{condition}");
        }
    }

    // 6. Pages go on by token: 7 rows of partition `p`, 3 at a time, forward and back.
    rig.set_page_size(3);
    rig.rerun_table("\"pk\" = 'p'", "");
    assert_eq!((search_cells(&rig, "sk"), rig.paging()), (vec!["1".to_owned(), "2".into(), "3".into()], (0, true)));
    let token = rig.app.read_with(rig.visual, |this, _| {
        let runtime = this.workspace.runtime(tab).unwrap();
        runtime.page_token(runtime.last_executed_query.as_deref().unwrap(), 3).map(str::to_owned)
    });
    assert!(token.is_some(), "the second page has its token");
    ddb_page(&mut rig, true);
    assert_eq!(search_cells(&rig, "sk"), ["4", "5", "6"]);
    ddb_page(&mut rig, true);
    assert_eq!((search_cells(&rig, "sk"), rig.paging()), (vec!["7".to_owned()], (2, false)));
    ddb_page(&mut rig, false);
    assert_eq!(search_cells(&rig, "sk"), ["4", "5", "6"]);
    rig.set_page_size(100);

    // 7. Editing by key: each attribute keeps its type, a missing one is made, an insert's empty fields are left out, and a
    // row both edited and deleted is deleted.
    rig.rerun_table("\"pk\" = 'a'", "");
    let (first, second, third) = (ddb_row(&rig, "a", "1"), ddb_row(&rig, "a", "2"), ddb_row(&rig, "a", "3"));
    let (note, n, tags, raw, name) = (ca_column(&mut rig, "note"), ca_column(&mut rig, "n"), ca_column(&mut rig, "tags"), ca_column(&mut rig, "raw"), ca_column(&mut rig, "name"));
    rig.edit_cell(second, note, "");
    assert_eq!(rig.staged(), (0, 0), "nothing typed into a missing attribute stages nothing");
    rig.edit_cell(first, n, "11.5");
    rig.edit_cell(first, tags, "[\"z\"]");
    rig.edit_cell(first, raw, "0x01ff");
    rig.edit_cell(second, note, "made");
    rig.edit_cell(third, name, "doomed");
    rig.delete_row(third);
    rig.stage_insert(r#"{"pk":"b","sk":9,"name":"new"}"#);
    assert_eq!(rig.staged(), (5, 2), "{:?}", rig.detail_error());
    let request = rig.batch_request();
    let changes = request.payload["changes"].as_array().unwrap().clone();
    let on_third: Vec<&str> = changes.iter().filter(|change| change["key"]["sk"] == json!("3")).map(|change| change["op"].as_str().unwrap()).collect();
    assert_eq!(on_third, ["delete"], "the delete wins: {changes:?}");
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(rig.staged(), (0, 0));
    let item = ddb_item(&uri, &table, "a", 1);
    assert_eq!((&item["n"], &item["tags"], &item["raw"]), (&json!({"N": "11.5"}), &json!({"SS": ["z"]}), &json!({"B": "Af8="})), "{item}");
    assert_eq!(ddb_item(&uri, &table, "a", 2)["note"], json!({"S": "made"}));
    assert!(ddb_item(&uri, &table, "a", 3).is_null(), "deleted");
    let inserted = ddb_item(&uri, &table, "b", 9);
    assert_eq!(inserted.as_object().map(|item| item.len()), Some(3), "no attribute for an empty field: {inserted}");

    // 8. A map that holds a set cannot be written from its text: refused with the reason, and still staged.
    ddb_open(&mut rig, &region, &table);
    ddb_make_deep_edit(&mut rig, &uri, &table, deep);
    let _ = (name, n, tags);

    // 9. The console: the table commands, and Drop table asks first and removes it from the tree.
    ddb_wait(&mut rig, "the reload");
    rig.app.update(rig.visual, |this, _| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.query_mode = None;
        target.collection.clear();
    });
    run_confirmed(&mut rig, "SHOW TABLES");
    vl_ok(&mut rig, "SHOW TABLES");
    assert!(search_cells(&rig, "table_name").contains(&table));
    run_confirmed(&mut rig, &format!("DESCRIBE \"{table}\""));
    vl_ok(&mut rig, "DESCRIBE");
    assert!(search_cells(&rig, "property").contains(&"partition key".to_owned()));
    let drop = crate::app::object_actions::search::SearchAction::DropTable.template(Some(&table)).text;
    run_confirmed(&mut rig, &drop);
    vl_ok(&mut rig, "DROP TABLE");
    let app = rig.app.clone();
    let (gone, tables_id) = (table.clone(), tables.clone());
    wait_until(rig.visual, "the dropped table leaves the tree", |visual| {
        app.read_with(visual, |this, _| {
            this.navigator.loaded_children(&tables_id).is_some_and(|children| !children.iter().any(|child| matches!(child, NavigatorNodeId::Object { object, .. } if *object == gone)))
        })
    });
}

/// An edit of `deep` (a map holding a set) on row `a/1`'s partition: refused at Apply.
fn ddb_make_deep_edit(rig: &mut SqlRig<'_>, uri: &str, table: &str, _column: usize) {
    use serde_json::json;
    ddb_call(uri, "PutItem", &json!({"TableName": table, "Item": {"pk": {"S": "d"}, "sk": {"N": "1"}, "deep": {"M": {"s": {"SS": ["q"]}}}}}));
    rig.rerun_table("\"pk\" = 'd'", "");
    let deep = ca_column(rig, "deep");
    rig.edit_cell(0, deep, "{\"s\":[\"r\"]}");
    assert_eq!(rig.staged().0, 1, "{:?}", rig.detail_error());
    rig.apply();
    rig.wait_apply_finished();
    let error = rig.detail_error().unwrap_or_default();
    assert!(error.contains("sets"), "the reason is said: {error}; {:?}", rig.log_text());
    assert_eq!(rig.staged().0, 1, "still staged");
    assert_eq!(ddb_item(uri, table, "d", 1)["deep"], json!({"M": {"s": {"SS": ["q"]}}}));
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| {
        let runtime = this.workspace.runtime_mut(tab).unwrap();
        runtime.pending_edits.clear();
        runtime.clear_pending_cell_texts();
        cx.notify();
    });
    rig.rerun_table("", "");
}
