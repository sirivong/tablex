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
        "meta": {"M": {"k": {"S": "v"}}}, "raw": {"B": "Cv8="}, "flag": {"BOOL": true}, "city": {"S": "hue"}, "any": {"S": "x"}}));
    put(json!({"pk": {"S": "a"}, "sk": {"N": "2"}, "name": {"S": "beta"}, "n": {"N": "20"}, "any": {"N": "1"}}));
    put(json!({"pk": {"S": "a"}, "sk": {"N": "3"}, "name": {"S": "gamma"}, "n": {"N": "30"}, "deep": {"M": {"s": {"SS": ["q"]}}}, "any": {"NULL": true}}));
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

    // 0. What Test Connection dials: the form's region, keys (temporary ones too, which DynamoDB Local takes) and endpoint make
    // an address the driver connects with; a wrong endpoint fails it.
    let endpoint = url::Url::parse(&uri).unwrap().query_pairs().find(|(name, _)| name == "endpoint").unwrap().1.into_owned();
    for (endpoint, connects) in [(endpoint.as_str(), true), ("http://127.0.0.1:9", false)] {
        let mut form = ConnectionFormState::new(ConnectionKind::Dynamodb);
        (form.host, form.username, form.password) = ("us-east-1".into(), "test".into(), "a/secret+key".into());
        (form.aws_temporary, form.aws_session_token, form.aws_endpoint) = (true, "to+ken/=".into(), endpoint.to_owned());
        let dialled = runtime_uri_for_form(&form, None, &Default::default()).expect("the form spells an address");
        let reply = rig.handle.connect(&serde_json::json!({ "uri": dialled.expose_for_test() }).to_string());
        assert_eq!(reply.is_ok(), connects, "{endpoint}: {:?}", reply.err());
    }

    // 1. The navigator: one database, the region; its tables; a table's columns and indexes.
    rig.expand(&connection_node(&key));
    let regions = rig.tree_children(&connection_node(&key));
    assert_eq!(regions, ["us-east-1"]);
    let region = regions[0].clone();
    rig.expand(&database_node(&key, &region));
    let schema = schema_node(&key, &region, &region);
    rig.expand(&schema);
    // Tables are all there is to list, so no group stands between the region and them.
    assert!(rig.tree_children(&schema).contains(&table), "{:?}", rig.tree_children(&schema));
    let tables = group_node(&key, &region, &region, ObjectGroup::Tables);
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
    let (pk, sk, note) = (ca_column(&mut rig, "pk"), ca_column(&mut rig, "sk"), ca_column(&mut rig, "note"));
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

    // The detail panel tells the two apart, and the row as JSON leaves the missing attribute out, as of a document.
    let (detail_null, detail_missing, row_json) = rig.app.read_with(rig.visual, |this, _| {
        let target = this.workspace.tab(tab).unwrap();
        let detail = |row| this.build_cell_detail(target, CellPosition { row, column: note }).expect("a detail");
        let row = this.build_cell_detail_row(target, missing_row).expect("the row");
        (detail(null_row), detail(missing_row), row.json.to_string())
    });
    assert!(detail_null.is_null, "{}", detail_null.type_name);
    assert_eq!((detail_missing.is_null, detail_missing.type_name.as_str(), detail_missing.value.as_ref()), (false, "missing", ""));
    assert!(!row_json.contains("\"note\"") && row_json.contains("\"name\""), "{row_json}");

    // The Properties panel, the quick preview of the row in the tree and the data dictionary describe the table.
    properties_open(rig.visual);
    let app = rig.app.clone();
    wait_until(rig.visual, "the properties", |visual| properties_snapshot(&app, visual).1 == crate::properties_model::LoadStatus::Loaded);
    let shown = properties_snapshot(&rig.app, rig.visual).3;
    assert!(shown.contains(&crate::columns_panel::PropertiesTab::Indexes) && shown.contains(&crate::columns_panel::PropertiesTab::Ddl), "{shown:?}");
    let previewed = rig.app.update(rig.visual, |this, cx| {
        this.navigator.select_visible(&node, false, false);
        this.toggle_quick_preview(cx)
    });
    assert!(previewed, "Space previews the table");
    let app = rig.app.clone();
    wait_until(rig.visual, "the preview's columns", |visual| {
        app.read_with(visual, |this, cx| {
            this.quick_preview_pinned().and_then(|card| card.read(cx).columns_for_test()).is_some_and(|columns| columns.iter().any(|column| column == "pk"))
        })
    });
    let connection = connection_node(&key);
    rig.app.update_in(rig.visual, |this, window, cx| {
        this.close_quick_preview(cx);
        let scope = this.data_dictionary_scope_of(&connection).expect("a data dictionary of the region");
        this.open_data_dictionary(scope, window, cx);
    });
    let dialog = crate::app::data_dictionary::last_dialog().expect("the dictionary's dialog");
    wait_until(rig.visual, "the tables to be listed", |visual| dialog.read_with(visual, |dialog, cx| !dialog.snapshot(cx).loading));
    let listed = dialog.read_with(rig.visual, |dialog, cx| dialog.snapshot(cx));
    assert!(listed.error.is_none() && listed.names.iter().any(|(name, _)| *name == table), "{listed:?}");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);

    // A user dashboard's widget reads it on a session of its own, read-only; a statement that writes is refused before it is sent.
    {
        use crate::app::user_dashboard::run;
        let job = rig.app.update(rig.visual, |this, _| {
            let saved = this.saved_connections.iter().find(|saved| saved.matches_id(&key)).cloned().unwrap();
            let mut widget = engine_connect::dashboard::Widget::new("Rows");
            widget.connection = key.clone();
            run::Job {
                widget,
                connection: key.clone(),
                kind: ConnectionKind::Dynamodb,
                database: region.clone(),
                statement: format!("SELECT \"sk\" FROM \"{table}\" WHERE \"pk\" = 'p'"),
                spec: this.secondary_session_spec_needing(&saved, &key, engine_driver_api::Capability::QuerySql, "too old"),
                read_only: true,
                max_points: 1000,
                cancelled: Default::default(),
                cancel: Default::default(),
                releases: 0,
            }
        });
        assert_eq!(run::run_on_driver(&run::Pool::default(), job).map(|data| data.rows), Ok(7));
        let language = run::Language::of(ConnectionKind::Dynamodb, engine_driver_kit::sql::SqlLexOptions::postgres());
        assert!(run::refusal(&language, &format!("DELETE FROM \"{table}\" WHERE \"pk\" = 'p' AND \"sk\" = 1")).is_some());
        assert!(run::refusal(&language, &format!("DROP TABLE \"{table}\"")).is_some());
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
    // The delete took the edit of its row with it: DynamoDB takes one change of an item in a transaction.
    assert_eq!(rig.staged(), (4, 2), "{:?}", rig.detail_error());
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

    // 8. A second edit of one cell is checked against the loaded value, not the first edit's text; the next edit is checked
    // against the page read again (the service writes `1.50` its own way, as `1.5`; DynamoDB Local keeps it); a NULL takes its
    // column's type.
    ddb_open(&mut rig, &region, &table);
    rig.rerun_table("\"pk\" = 'a'", "");
    let first = ddb_row(&rig, "a", "1");
    let (note, n) = (ca_column(&mut rig, "note"), ca_column(&mut rig, "n"));
    rig.edit_cell(first, n, "7");
    rig.edit_cell(first, n, "1.50");
    rig.edit_cell(first, note, "no longer null");
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    let item = ddb_item(&uri, &table, "a", 1);
    assert_eq!(item["n"]["N"].as_str().and_then(|n| n.parse::<f64>().ok()), Some(1.5), "{item}");
    assert_eq!(item["note"], json!({"S": "no longer null"}), "{item}");
    rig.rerun_table("\"pk\" = 'a'", "");
    let first = ddb_row(&rig, "a", "1");
    let n = ca_column(&mut rig, "n");
    rig.edit_cell(first, n, "2");
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(ddb_item(&uri, &table, "a", 1)["n"], json!({"N": "2"}));

    // A text for a NULL of a column of several types (`any`), when it could be a number, is not guessed: the attribute is
    // named, the edit stays staged.
    ddb_call(&uri, "PutItem", &json!({"TableName": table, "Item": {"pk": {"S": "a"}, "sk": {"N": "4"}, "any": {"NULL": true}}}));
    ddb_call(&uri, "PutItem", &json!({"TableName": table, "Item": {"pk": {"S": "a"}, "sk": {"N": "5"}, "any": {"N": "2"}}}));
    rig.rerun_table("\"pk\" = 'a'", "");
    let (fourth, any) = (ddb_row(&rig, "a", "4"), ca_column(&mut rig, "any"));
    rig.edit_cell(fourth, any, "5");
    assert_eq!(rig.staged().0, 1, "{:?}", rig.detail_error());
    ddb_apply(&mut rig);
    let error = rig.detail_error().unwrap_or_default();
    assert!(error.contains("`any`") && error.contains("PartiQL"), "{error}; {:?}", rig.log_text());
    assert_eq!(rig.staged().0, 1, "still staged");
    assert_eq!(ddb_item(&uri, &table, "a", 4)["any"], json!({"NULL": true}));
    ddb_discard(&mut rig);

    // 9. A map that holds a set cannot be written from its text: refused with the reason, and still staged.
    ddb_call(&uri, "PutItem", &json!({"TableName": table, "Item": {"pk": {"S": "d"}, "sk": {"N": "1"}, "deep": {"M": {"s": {"SS": ["q"]}}}}}));
    rig.rerun_table("\"pk\" = 'd'", "");
    let deep = ca_column(&mut rig, "deep");
    rig.edit_cell(0, deep, "{\"s\":[\"r\"]}");
    assert_eq!(rig.staged().0, 1, "{:?}", rig.detail_error());
    ddb_apply(&mut rig);
    let error = rig.detail_error().unwrap_or_default();
    assert!(error.contains("sets"), "the reason is said: {error}; {:?}", rig.log_text());
    assert_eq!(rig.staged().0, 1, "still staged");
    assert_eq!(ddb_item(&uri, &table, "d", 1)["deep"], json!({"M": {"s": {"SS": ["q"]}}}));
    ddb_discard(&mut rig);
    rig.rerun_table("", "");

    // 10. The console: the table commands, and Drop table asks first and removes it from the tree.
    ddb_wait(&mut rig, "the reload");
    rig.app.update(rig.visual, |this, _| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.query_mode = None;
        target.collection.clear();
    });
    // The editor completes the region's tables and a table's attributes, neither qualified by the region.
    settle(rig.visual);
    let (_, editor) = query_editor(&rig.app, rig.visual);
    for (typed, expected) in [("select * from cf_ddb".to_owned(), table.clone()), (format!("select * from {table} where na"), "name".to_owned())] {
        type_in_editor(rig.visual, &typed);
        let (editor, wanted) = (editor.clone(), expected.clone());
        wait_until(rig.visual, "the completion menu", |visual| {
            let (open, labels, _) = menu_state(&editor, visual);
            open && labels.contains(&wanted)
        });
        rig.visual.simulate_keystrokes("escape");
        settle(rig.visual);
    }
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

/// Apply, confirmed, and waited for until it answered (applied or refused).
fn ddb_apply(rig: &mut SqlRig<'_>) {
    rig.apply();
    rig.wait_apply_finished();
}

fn ddb_discard(rig: &mut SqlRig<'_>) {
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| {
        let runtime = this.workspace.runtime_mut(tab).unwrap();
        runtime.pending_edits.clear();
        runtime.pending_sql_rows.clear();
        runtime.pending_deleted_rows.clear();
        runtime.clear_pending_cell_texts();
        this.view_mut(tab).detail_ui.error = None;
        cx.notify();
    });
}

/// Makes `tab` the one on screen and the rig's own.
fn ddb_use(rig: &mut SqlRig<'_>, tab: u64) {
    rig.tab = tab;
    rig.app.update(rig.visual, |this, cx| {
        this.activate_tab_ui(tab, cx);
        cx.notify();
    });
    settle(rig.visual);
}

/// Two tabs show one item; what one changes, the other refuses to overwrite: an edit, a delete and a new attribute.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_verify_dynamodb_refuses_an_edit_from_a_stale_tab(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_make(&uri, &table);
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &uri);
    let (key, region, stale) = (rig.key.clone(), "us-east-1".to_owned(), rig.tab);
    let other = rig.app.update(rig.visual, |this, _| {
        this.workspace.open_query_tab_with_metadata("other", TabMetadata { connection_id: key.clone(), ..Default::default() })
    });
    for tab in [stale, other] {
        ddb_use(&mut rig, tab);
        ddb_open(&mut rig, &region, &table);
        rig.rerun_table("\"pk\" = 'a'", "");
    }
    // The other tab changes `name` of a/1, gives a/2 the `note` it did not have, and deletes a/3.
    ddb_use(&mut rig, other);
    let (name, note) = (ca_column(&mut rig, "name"), ca_column(&mut rig, "note"));
    let (first, second, third) = (ddb_row(&rig, "a", "1"), ddb_row(&rig, "a", "2"), ddb_row(&rig, "a", "3"));
    rig.edit_cell(first, name, "theirs");
    rig.edit_cell(second, note, "theirs too");
    rig.delete_row(third);
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());

    // The stale tab still shows what it loaded: each edit of it is refused with what happened, and nothing is written.
    ddb_use(&mut rig, stale);
    for (sk, column, said) in [("1", "name", "changed since it was loaded"), ("2", "note", "changed since it was loaded"), ("3", "name", "deleted since it was loaded")] {
        let column = ca_column(&mut rig, column);
        let row = ddb_row(&rig, "a", sk);
        rig.edit_cell(row, column, "mine");
        assert_eq!(rig.staged(), (1, 0), "{:?}", rig.detail_error());
        ddb_apply(&mut rig);
        let error = rig.detail_error().unwrap_or_default();
        assert!(error.contains(said), "a/{sk}: {error}; {:?}", rig.log_text());
        assert_eq!(rig.staged(), (1, 0), "still staged");
        ddb_discard(&mut rig);
    }
    assert_eq!(ddb_item(&uri, &table, "a", 1)["name"], serde_json::json!({"S": "theirs"}));
    assert_eq!(ddb_item(&uri, &table, "a", 2)["note"], serde_json::json!({"S": "theirs too"}));
    assert!(ddb_item(&uri, &table, "a", 3).is_null());

    // Read again, the same edit goes through.
    rig.rerun_table("\"pk\" = 'a'", "");
    let (column, row) = (ca_column(&mut rig, "name"), ddb_row(&rig, "a", "1"));
    rig.edit_cell(row, column, "mine");
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(ddb_item(&uri, &table, "a", 1)["name"], serde_json::json!({"S": "mine"}));
}

/// A filter that matches little stops after its share of the table and says so: the page is short or empty, and Next goes on
/// from where it stopped.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_verify_dynamodb_pages_a_filter_that_stops_early(cx: &mut TestAppContext) {
    use serde_json::json;
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_call(
        &uri,
        "CreateTable",
        &json!({"TableName": table, "BillingMode": "PAY_PER_REQUEST", "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}, {"AttributeName": "sk", "AttributeType": "N"}],
            "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}, {"AttributeName": "sk", "KeyType": "RANGE"}]}),
    );
    // 45 items of 390 KB: ten requests of 1 MB (three such items each) do not reach the last one.
    let filler = "x".repeat(390_000);
    for sk in 1..=45 {
        let name = if sk == 2 || sk == 45 { "hit" } else { "miss" };
        ddb_call(&uri, "PutItem", &json!({"TableName": table, "Item": {"pk": {"S": "big"}, "sk": {"N": sk.to_string()}, "name": {"S": name}, "filler": {"S": filler}}}));
    }
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &uri);
    ddb_open(&mut rig, "us-east-1", &table);
    rig.rerun_table("\"name\" = 'hit'", "");
    assert_eq!(search_cells(&rig, "sk"), ["2"]);
    assert_eq!(rig.paging(), (0, true));
    assert!(ddb_note(&rig).is_some_and(|note| note.contains("stopped")), "{:?}", ddb_note(&rig));
    // Next reads on from the token, to the end.
    let mut found = Vec::new();
    for _ in 0..3 {
        if !rig.paging().1 {
            break;
        }
        ddb_page(&mut rig, true);
        vl_ok(&mut rig, "the next page");
        found.extend(search_cells(&rig, "sk"));
    }
    assert_eq!((found, rig.paging().1), (vec!["45".to_owned()], false));
    while rig.paging().0 > 0 {
        ddb_page(&mut rig, false);
        vl_ok(&mut rig, "the page before");
    }
    assert_eq!(search_cells(&rig, "sk"), ["2"]);
}
