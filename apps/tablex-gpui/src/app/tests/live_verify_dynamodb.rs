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

/// Expands the region's one schema. It may open by itself under its database, and a click on its chevron then closes it: a
/// second click opens it again.
fn ddb_expand_schema(rig: &mut SqlRig<'_>, region: &str, table: &str) {
    let schema = schema_node(&rig.key.clone(), region, region);
    for _ in 0..3 {
        settle(rig.visual);
        if rig.labels().iter().any(|label| label == table) {
            break;
        }
        rig.expand(&schema);
    }
    assert!(rig.labels().iter().any(|label| label == table), "{:?}", rig.labels());
}

/// Turns the rig's tab into the table tab of `table` the way the sidebar does.
fn ddb_open(rig: &mut SqlRig<'_>, region: &str, table: &str) {
    let tab = rig.tab;
    let (region, table) = (region.to_owned(), table.to_owned());
    rig.app.update(rig.visual, |this, cx| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.database = region.clone();
        target.schema = Some(region);
        target.collection = table.clone();
        target.query_mode = Some(QueryMode::SqlTable);
        // What the sidebar's open gives the tab.
        target.sql = crate::sql_table::base_select(crate::sql_table::SqlDialect::DYNAMODB, Some(&target.database), &table).unwrap();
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
    ddb_expand_schema(&mut rig, &region, &table);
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
    // A number column of the driver's page is shown as a number: typed so in the header and right-aligned.
    let n = ca_column(&mut rig, "n");
    rig.wait_rendered("grid-header-sort-1-unavailable");
    let name = ca_column(&mut rig, "name");
    for (column, label, numeric) in [(sk, "decimal", true), (n, "decimal", true), (name, "string", false)] {
        let shown = rig.app.read_with(rig.visual, |this, _| (this.view(tab).header_column_type(column).to_string(), this.view(tab).column_is_numeric(column)));
        assert_eq!(shown, (label.to_owned(), numeric), "column {column}");
    }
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
    rig.wait_rendered("grid-header-sort-1-unavailable");
    // Once the query fixes the partition key, only the sort key looks sortable.
    rig.rerun_table("\"pk\" = 'a'", "");
    rig.wait_rendered("grid-header-sort-1-none");
    let shown = |rig: &mut SqlRig<'_>, column: usize| {
        ["none", "unavailable"].into_iter().filter(|state| rig.visual.debug_bounds(Box::leak(format!("grid-header-sort-{column}-{state}").into_boxed_str())).is_some()).collect::<Vec<_>>()
    };
    assert_eq!((shown(&mut rig, 0), shown(&mut rig, 2)), (vec!["unavailable"], vec!["unavailable"]));
    rig.rerun_table("", "");
    let hint = rig.app.read_with(rig.visual, |this, _| this.dynamodb_order_hint(tab).into_owned());
    assert!(hint.starts_with("\"sk\" DESC") && hint.contains("\"pk\""), "{hint}");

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
    assert!(rig.visual.debug_bounds("grid-header-sort-1-unavailable").is_none());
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

    rig.rerun_table("", "");

    // 9. The console: the table commands, and Drop table asks first and removes it from the tree.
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

/// Selects all in the insert editor's JSON, lets `rewrite` change its text (`None`: leave it as it opened) and confirms the
/// dialog. Whether it closed.
fn ddb_rewrite(rig: &mut SqlRig<'_>, rewrite: impl FnOnce(&str) -> Option<String>) -> bool {
    settle(rig.visual);
    let editor = rig.visual.debug_bounds("document-editor").expect("the insert editor is open");
    rig.visual.simulate_click(editor.center(), Default::default());
    rig.visual.simulate_keystrokes("secondary-a secondary-c");
    let text = rig.visual.read_from_clipboard().and_then(|item| item.text()).expect("the editor's text");
    if let Some(rewritten) = rewrite(&text) {
        rig.visual.write_to_clipboard(gpui::ClipboardItem::new_string(rewritten));
        rig.visual.simulate_keystrokes("secondary-a secondary-v");
    }
    settle(rig.visual);
    // Enter in the editor is a new line: the dialog's own button, under the editor's right end, confirms.
    let editor = rig.visual.debug_bounds("document-editor").expect("the insert editor is open");
    for below in [28.0, 36.0, 44.0] {
        if rig.visual.debug_bounds("document-editor").is_some() {
            rig.visual.simulate_click(gpui::point(editor.origin.x + editor.size.width - px(40.0), editor.origin.y + editor.size.height + px(below)), Default::default());
            settle(rig.visual);
        }
    }
    rig.visual.debug_bounds("document-editor").is_none()
}

/// [`ddb_rewrite`] by members. A rewrite through `serde_json` respells numbers, so a test that only adds members to a draft
/// uses [`ddb_type_first`].
fn ddb_retype(rig: &mut SqlRig<'_>, change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>)) -> bool {
    ddb_rewrite(rig, |text| {
        let mut object: serde_json::Map<String, serde_json::Value> = serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"));
        let shown = object.clone();
        change(&mut object);
        (object != shown).then(|| serde_json::to_string_pretty(&object).unwrap())
    })
}

/// Types `members` at the head of the draft's object, as the keys of a copy are.
fn ddb_type_first(rig: &mut SqlRig<'_>, members: &str) -> bool {
    ddb_rewrite(rig, |text| Some(text.replacen('{', &format!("{{\n  {members},"), 1)))
}

fn ddb_clone(rig: &mut SqlRig<'_>, row: usize) {
    let tab = rig.tab;
    let refused = rig.app.read_with(rig.visual, |this, _| this.prepare_sql_clone(tab, row).err());
    assert_eq!(refused, None, "Clone Row");
    rig.app.update_in(rig.visual, |this, window, cx| this.clone_context_sql_row(tab, row, window, cx));
    settle(rig.visual);
}

/// A new value takes the type the ITEM holds, never the one a sample of other items had: a clone, a new row, an edit and an
/// emptied cell. What the text of a cell cannot say is not written at all.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_verify_dynamodb_writes_the_items_own_types(cx: &mut TestAppContext) {
    use serde_json::json;
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_make(&uri, &table);
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &uri);
    let tab = rig.tab;
    // The structure, a sample of the table, is read now.
    ddb_open(&mut rig, "us-east-1", &table);
    let put = |pk: &str, sk: u32, mut item: serde_json::Value| {
        item["pk"] = json!({ "S": pk });
        item["sk"] = json!({ "N": sk.to_string() });
        ddb_call(&uri, "PutItem", &json!({ "TableName": table, "Item": item }));
    };
    // Written after it: the sample knows neither `later` and `count`, nor that `flag` (a boolean there) is a string here.
    put("c", 1, json!({"flag": {"S": "0"}, "later": {"S": "here"}, "count": {"N": "5"}, "gone": {"NULL": true}}));
    put("c", 2, json!({"deep": {"M": {"s": {"SS": ["q"]}}}}));
    put("c", 3, json!({"deep": {"L": [{"B": "AQ=="}]}}));
    put("m", 1, json!({"any": {"N": "10"}}));
    put("m", 2, json!({"any": {"S": "10"}}));

    // Clone: every attribute of the item with its own type, none it does not have, and no NULL (an insert leaves it out).
    rig.rerun_table("\"pk\" = 'c'", "");
    let row = ddb_row(&rig, "c", "1");
    ddb_clone(&mut rig, row);
    assert!(ddb_retype(&mut rig, |values| {
        assert!(!values.contains_key("gone") && values.contains_key("later"), "{values:?}");
        values.insert("pk".into(), json!("c"));
        values.insert("sk".into(), json!("9"));
    }));
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(ddb_item(&uri, &table, "c", 9), json!({"pk": {"S": "c"}, "sk": {"N": "9"}, "flag": {"S": "0"}, "later": {"S": "here"}, "count": {"N": "5"}}));

    // An edit and an emptied cell keep the string a string.
    rig.rerun_table("\"pk\" = 'c'", "");
    let flag = ca_column(&mut rig, "flag");
    for (typed, stored) in [("1", "1"), ("", "")] {
        rig.edit_cell(ddb_row(&rig, "c", "1"), flag, typed);
        ddb_apply(&mut rig);
        assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
        assert_eq!(ddb_item(&uri, &table, "c", 1)["flag"], json!({ "S": stored }));
        rig.rerun_table("\"pk\" = 'c'", "");
    }

    // A map or a list that holds a set or binary: its text does not say so. It is not cloned, and opens read-only.
    for sk in ["2", "3"] {
        let row = ddb_row(&rig, "c", sk);
        let refused = rig.app.read_with(rig.visual, |this, _| this.prepare_sql_clone(tab, row).map(|_| ()));
        assert!(refused.as_ref().is_err_and(|reason| reason.contains("deep") && reason.contains("binary")), "c/{sk}: {refused:?}");
        let deep = ca_column(&mut rig, "deep");
        rig.double_click_cell(row, deep);
        assert!(rig.editing().is_none(), "c/{sk}");
        assert!(rig.detail_error().is_some_and(|reason| reason.contains("binary")), "c/{sk}: {:?}", rig.detail_error());
        rig.app.update(rig.visual, |this, _| this.view_mut(tab).detail_ui.error = None);
    }

    // Compared, an attribute the item does not have is nothing, not the dash the grid draws for it.
    let (second, later) = (ddb_row(&rig, "c", "2"), ca_column(&mut rig, "later"));
    rig.edit_cell(second, later, "compared");
    rig.app.update(rig.visual, |this, cx| {
        this.view(tab).grid_ui.selection.borrow_mut().select(CellPosition { row: second, column: later });
        this.compare_grid_with_original(tab, cx);
    });
    settle(rig.visual);
    let compared = rig.app.read_with(rig.visual, |this, _| this.panel_compares.get(&tab).and_then(|panel| panel.state.values.as_ref()).map(|values| (values.left.shown().to_string(), values.right.shown().to_string())));
    assert_eq!(compared, Some((String::new(), "compared".to_owned())), "{:?}", rig.detail_error());
    ddb_discard(&mut rig);
    ddb_use(&mut rig, tab);

    // "Empty string" on an attribute the item does not have makes it, as on any cell of the column.
    let second = ddb_row(&rig, "c", "2");
    let (later, count) = (ca_column(&mut rig, "later"), ca_column(&mut rig, "count"));
    for column in [later, count] {
        let outcome = rig.app.update(rig.visual, |this, cx| {
            this.view(tab).grid_ui.selection.borrow_mut().select(CellPosition { row: second, column });
            this.generate_context_selection(tab, crate::app::results::context_menu::GenerateKind::EmptyString, cx)
        });
        assert_eq!(outcome, Ok((1, 0)));
    }
    assert_eq!(rig.staged(), (2, 0), "{:?}", rig.detail_error());
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    let item = ddb_item(&uri, &table, "c", 2);
    assert_eq!((&item["later"], &item["count"]), (&json!({"S": ""}), &json!({"NULL": true})), "{item}");

    // A new row: an attribute the sample does not have is filled in the grid, and Set NULL leaves it out again.
    rig.rerun_table("\"pk\" = 'c'", "");
    rig.app.update(rig.visual, |this, cx| this.stage_empty_sql_insert(tab, cx));
    settle(rig.visual);
    let staged = rig.app.read_with(rig.visual, |this, _| this.active_grid().staged_rows()[0]);
    let (pk, sk, later, count) = (ca_column(&mut rig, "pk"), ca_column(&mut rig, "sk"), ca_column(&mut rig, "later"), ca_column(&mut rig, "count"));
    for (column, text) in [(pk, "c"), (sk, "20"), (later, "typed"), (count, "7")] {
        rig.edit_cell(staged, column, text);
    }
    rig.app.update_in(rig.visual, |this, window, cx| {
        this.view(tab).grid_ui.selection.borrow_mut().select(CellPosition { row: staged, column: count });
        this.set_context_selection_null(tab, window, cx);
    });
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.staged_insert_source_text(tab, staged, count)), None, "a NULL a new item cannot have is not shown");
    // From JSON any name is taken, with its own type.
    rig.app.update_in(rig.visual, |this, window, cx| this.open_staged_sql_insert_editor(tab, 0, window, cx));
    assert!(ddb_retype(&mut rig, |values| {
        values.insert("brand_new".into(), json!(1.5));
        values.insert("its_map".into(), json!({"a": 1}));
        values.insert("its_text".into(), json!("123"));
        values.insert("nothing".into(), json!(null));
    }));
    // Opened and confirmed again, nothing changes its type.
    rig.app.update_in(rig.visual, |this, window, cx| this.open_staged_sql_insert_editor(tab, 0, window, cx));
    assert!(ddb_retype(&mut rig, |_| {}));
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(
        ddb_item(&uri, &table, "c", 20),
        json!({"pk": {"S": "c"}, "sk": {"N": "20"}, "later": {"S": "typed"}, "brand_new": {"N": "1.5"}, "its_map": {"M": {"a": {"N": "1"}}}, "its_text": {"S": "123"}})
    );

    // One attribute of several types: an edit keeps the item's own; a clone, which cannot know it, is refused.
    rig.rerun_table("\"pk\" = 'm'", "");
    let any = ca_column(&mut rig, "any");
    for sk in ["1", "2"] {
        let row = ddb_row(&rig, "m", sk);
        let refused = rig.app.read_with(rig.visual, |this, _| this.prepare_sql_clone(tab, row).map(|_| ()));
        assert!(refused.as_ref().is_err_and(|reason| reason.contains("any")), "m/{sk}: {refused:?}");
        rig.edit_cell(row, any, "11");
    }
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!((&ddb_item(&uri, &table, "m", 1)["any"], &ddb_item(&uri, &table, "m", 2)["any"]), (&json!({"N": "11"}), &json!({"S": "11"})));
}

/// Forwards to DynamoDB Local and keeps the operations asked, in order: the address to use instead, and the record.
fn ddb_recording(uri: &str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read as _, Write as _};
    let mut address = url::Url::parse(uri).unwrap();
    let endpoint = address.query_pairs().find(|(name, _)| name == "endpoint").unwrap().1.into_owned();
    let server = endpoint.strip_prefix("http://").unwrap().trim_end_matches('/').to_owned();
    assert!(server.starts_with("127.0.0.1:") || server.starts_with("localhost:"), "a local server only: {server}");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    address.query_pairs_mut().clear().append_pair("endpoint", &format!("http://127.0.0.1:{port}"));
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = asked.clone();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let Ok(backend) = std::net::TcpStream::connect(&server) else { return };
            let (mut from_client, mut to_client) = (client.try_clone().unwrap(), client);
            let (mut to_server, mut from_server) = (backend.try_clone().unwrap(), backend);
            let record = record.clone();
            std::thread::spawn(move || {
                let mut bytes = [0; 16 * 1024];
                while let Ok(read @ 1..) = from_client.read(&mut bytes) {
                    let text = String::from_utf8_lossy(&bytes[..read]);
                    for (_, after) in text.match_indices("DynamoDB_20120810.").map(|(at, found)| (at, &text[at + found.len()..])) {
                        record.lock().unwrap().push(after.chars().take_while(char::is_ascii_alphabetic).collect());
                    }
                    if to_server.write_all(&bytes[..read]).is_err() {
                        break;
                    }
                }
                let _ = to_server.shutdown(std::net::Shutdown::Write);
            });
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from_server, &mut to_client);
            });
        }
    });
    (address.into(), asked)
}

/// The quick preview (what a hover shows) and the data dictionary describe a table without reading a single item, which
/// DynamoDB would bill.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_verify_dynamodb_previews_and_documents_without_reading_items(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_make(&uri, &table);
    let (recorded, asked) = ddb_recording(&uri);
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &recorded);
    let key = rig.key.clone();
    let (region, connection) = ("us-east-1".to_owned(), connection_node(&key));
    rig.expand(&connection);
    rig.expand(&database_node(&key, &region));
    let node = object_node(&key, &region, &region, &table);
    ddb_expand_schema(&mut rig, &region, &table);
    settle(rig.visual);
    asked.lock().unwrap().clear();

    let previewed = rig.app.update(rig.visual, |this, cx| {
        this.navigator.select_visible(&node, false, false);
        this.toggle_quick_preview(cx)
    });
    assert!(previewed);
    let app = rig.app.clone();
    wait_until(rig.visual, "the preview's columns", |visual| {
        app.read_with(visual, |this, cx| this.quick_preview_pinned().and_then(|card| card.read(cx).columns_for_test()).is_some_and(|columns| columns.iter().any(|column| column == "city")))
    });
    rig.wait_rendered("quick-preview-keys-only");
    let preview = asked.lock().unwrap().clone();
    assert!(preview.iter().any(|operation| operation == "DescribeTable"), "{preview:?}");
    assert!(!preview.iter().any(|operation| operation == "Scan" || operation == "Query"), "{preview:?}");

    rig.app.update_in(rig.visual, |this, window, cx| {
        this.close_quick_preview(cx);
        let scope = this.data_dictionary_scope_of(&connection).expect("a data dictionary of the region");
        this.open_data_dictionary(scope, window, cx);
    });
    let dialog = crate::app::data_dictionary::last_dialog().expect("the dictionary's dialog");
    wait_until(rig.visual, "the tables to be listed", |visual| dialog.read_with(visual, |dialog, cx| !dialog.snapshot(cx).loading));
    asked.lock().unwrap().clear();
    let path = std::env::temp_dir().join(format!("{table}.md"));
    oa_click(rig.visual, "dd-export");
    let chosen = path.clone();
    rig.visual.simulate_new_path_selection(move |_| Some(chosen.clone()));
    settle(rig.visual);
    let run = rig.app.read_with(rig.visual, |this, _| this.data_dictionaries.values().next().cloned()).expect("the export runs in a tab");
    wait_until(rig.visual, "the file", |visual| run.read_with(visual, |run, _| run.snapshot().phase == "Done"));
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(text.contains(&table) && text.contains("city") && text.contains("Only the keys and index attributes are listed"), "{text}");
    assert!(!text.contains("`note`"), "{text}");
    let dictionary = asked.lock().unwrap().clone();
    assert!(!dictionary.iter().any(|operation| operation == "Scan" || operation == "Query"), "{dictionary:?}");
}

/// What the Value panel's editor does with `text` typed for the cell at `row`, `column`.
fn ddb_detail_edit(rig: &mut SqlRig<'_>, row: usize, column: usize, text: &str) {
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| {
        this.select_grid_cell(tab, CellPosition { row, column });
        this.open_cell_detail_tab(tab, crate::cell_detail::CellDetailTab::Details, cx);
    });
    settle(rig.visual);
    rig.app.update_in(rig.visual, |this, window, cx| this.open_cell_detail_editor(tab, window, cx));
    settle(rig.visual);
    let editor = rig.app.read_with(rig.visual, |this, _| this.view(tab).detail_ui.edit.as_ref().expect("the value editor opens").editor.clone());
    rig.app.update_in(rig.visual, |_, window, cx| editor.set_value(text, window, cx));
    rig.app.update(rig.visual, |this, cx| this.commit_cell_detail_editor(tab, cx));
    settle(rig.visual);
}

/// An editor left empty on an attribute the item does not have gives it none: typed, then cleared, nothing is written. Only
/// "Empty string" stages an empty string.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_verify_dynamodb_a_cleared_editor_adds_no_attribute(cx: &mut TestAppContext) {
    use serde_json::json;
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_make(&uri, &table);
    let put = |sk: u32, mut item: serde_json::Value| {
        item["pk"] = json!({"S": "c"});
        item["sk"] = json!({"N": sk.to_string()});
        ddb_call(&uri, "PutItem", &json!({"TableName": table, "Item": item}));
    };
    put(1, json!({"count": {"N": "5"}, "note": {"S": "x"}}));
    put(2, json!({}));
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &uri);
    let tab = rig.tab;
    ddb_open(&mut rig, "us-east-1", &table);
    rig.rerun_table("\"pk\" = 'c'", "");
    let (row, count, note) = (ddb_row(&rig, "c", "2"), ca_column(&mut rig, "count"), ca_column(&mut rig, "note"));
    for (column, typed) in [(count, "7"), (note, "typed")] {
        rig.edit_cell(row, column, typed);
        assert_eq!(rig.staged(), (1, 0), "{:?}", rig.detail_error());
        rig.edit_cell(row, column, "");
        assert_eq!(rig.staged(), (0, 0), "the cell's editor, cleared");
        ddb_detail_edit(&mut rig, row, column, typed);
        assert_eq!(rig.staged(), (1, 0), "{:?}", rig.detail_error());
        ddb_detail_edit(&mut rig, row, column, "");
        assert_eq!(rig.staged(), (0, 0), "the value panel's editor, cleared");
    }
    assert_eq!(ddb_item(&uri, &table, "c", 2), json!({"pk": {"S": "c"}, "sk": {"N": "2"}}));

    // "Empty string" over a selection of items with and without the attributes: every cell is staged.
    let other = ddb_row(&rig, "c", "1");
    let outcome = rig.app.update(rig.visual, |this, cx| {
        let selection = &this.view(tab).grid_ui.selection;
        selection.borrow_mut().select(CellPosition { row: other.min(row), column: count.min(note) });
        selection.borrow_mut().extend_to(CellPosition { row: other.max(row), column: count.max(note) });
        this.generate_context_selection(tab, crate::app::results::context_menu::GenerateKind::EmptyString, cx)
    });
    assert_eq!(outcome, Ok((4, 0)), "{:?}", rig.detail_error());
    let staged = rig.app.read_with(rig.visual, |this, _| {
        let mut staged: Vec<(usize, String, MutationValue)> = this.workspace.runtime(tab).unwrap().pending_edits.iter().map(|edit| (edit.row, edit.request.column.clone(), edit.request.value.clone())).collect();
        staged.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        staged
    });
    let text = |row: usize, column: &str| (row, column.to_owned(), MutationValue::Text(String::new()));
    // A number is emptied as an empty number is everywhere, to NULL, whether the item has the attribute or not.
    let null = |row: usize| (row, "count".to_owned(), MutationValue::Null);
    let mut expected = vec![null(other), text(other, "note"), null(row), text(row, "note")];
    expected.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    assert_eq!(staged, expected);
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());

    // A copy of an item that holds "" in a number column opens a draft that can be confirmed.
    put(2, json!({"count": {"S": ""}, "note": {"S": ""}}));
    rig.rerun_table("\"pk\" = 'c'", "");
    let row = ddb_row(&rig, "c", "2");
    ddb_clone(&mut rig, row);
    assert!(ddb_retype(&mut rig, |values| {
        values.insert("pk".into(), json!("c"));
        values.insert("sk".into(), json!("3"));
    }));
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(ddb_item(&uri, &table, "c", 3), json!({"pk": {"S": "c"}, "sk": {"N": "3"}, "count": {"S": ""}, "note": {"S": ""}}));
}

/// In the JSON of a new item each value is stored as the type the JSON gives it, whatever the column of the other items holds.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_verify_dynamodb_the_json_type_of_a_new_value_wins(cx: &mut TestAppContext) {
    use serde_json::json;
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_make(&uri, &table);
    ddb_call(&uri, "PutItem", &json!({"TableName": table, "Item": {"pk": {"S": "c"}, "sk": {"N": "1"}, "a": {"S": "x"}, "b": {"S": "x"}, "c": {"S": "x"}, "d": {"S": "x"},
        "number": {"N": "1"}, "set": {"SS": ["x"]}, "map": {"M": {}}, "bytes": {"B": "AQ=="}}}));
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &uri);
    let tab = rig.tab;
    ddb_open(&mut rig, "us-east-1", &table);
    rig.rerun_table("\"pk\" = 'c'", "");
    rig.app.update(rig.visual, |this, cx| this.stage_empty_sql_insert(tab, cx));
    settle(rig.visual);
    rig.app.update_in(rig.visual, |this, window, cx| this.open_staged_sql_insert_editor(tab, 0, window, cx));
    assert!(ddb_retype(&mut rig, |values| {
        for (name, value) in [("pk", json!("c")), ("sk", json!(2)), ("a", json!(5)), ("b", json!(true)), ("c", json!({"k": "v"})), ("d", json!([1, "two"])),
            ("number", json!("12")), ("set", json!(["y"])), ("map", json!("{not a map}")), ("bytes", json!("0x0aff"))] {
            values.insert(name.into(), value);
        }
    }));
    // Opened and confirmed again, nothing changes its type.
    rig.app.update_in(rig.visual, |this, window, cx| this.open_staged_sql_insert_editor(tab, 0, window, cx));
    assert!(ddb_retype(&mut rig, |_| {}));
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(
        ddb_item(&uri, &table, "c", 2),
        json!({"pk": {"S": "c"}, "sk": {"N": "2"}, "a": {"N": "5"}, "b": {"BOOL": true}, "c": {"M": {"k": {"S": "v"}}}, "d": {"L": [{"N": "1"}, {"S": "two"}]},
            "number": {"S": "12"}, "set": {"SS": ["y"]}, "map": {"S": "{not a map}"}, "bytes": {"B": "Cv8="}})
    );
}

/// A database sort is offered exactly where the sorted statement runs.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_verify_dynamodb_offers_the_sort_only_where_it_runs(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_make(&uri, &table);
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &uri);
    let tab = rig.tab;
    ddb_open(&mut rig, "us-east-1", &table);
    let mut wrong = Vec::new();
    for (condition, offered) in [
        ("\"pk\" = 'p'", true),
        ("\"pk\" = 'p' AND \"sk\" >= 2 AND \"sk\" <= 4", true),
        ("\"pk\" = 'p' AND \"sk\" BETWEEN 1 AND 3", true),
        ("(\"pk\" = 'p') AND \"name\" <> 'page1'", true),
        ("(\"pk\" = 'p' AND \"sk\" > 1) AND (\"name\" <> 'page1')", true),
        ("\"pk\" = 'p' AND \"sk\" > 1 AND \"sk\" < 5", false),
        ("\"pk\" = 'p' AND \"sk\" <> 3", false),
        ("\"pk\" = 'p' AND \"sk\" IN (1, 2)", false),
        ("\"pk\" = 'p' AND \"sk\" IS NOT NULL", false),
        ("\"pk\" = 'p' AND NOT (\"sk\" IN (1, 2))", false),
        ("\"pk\" = 'p' OR \"pk\" = 'a'", false),
    ] {
        rig.rerun_table(condition, "");
        vl_ok(&mut rig, condition);
        if rig.app.read_with(rig.visual, |this, _| this.partiql_sort_column(tab)).is_some() != offered {
            wrong.push(condition);
        }
        if offered {
            let rows = rig.rows();
            rig.rerun_table(condition, "\"sk\" DESC");
            vl_ok(&mut rig, condition);
            assert_eq!(rig.rows(), rows, "{condition}");
        }
    }
    assert!(wrong.is_empty(), "offered and run differ: {wrong:?}");
}

/// A draft confirmed unchanged writes the values the row held, whatever they read like: a copy of staged edits and a new row
/// filled in the grid, on the server.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_verify_dynamodb_a_draft_confirmed_unchanged_keeps_every_value(cx: &mut TestAppContext) {
    use serde_json::json;
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_make(&uri, &table);
    ddb_call(&uri, "PutItem", &json!({"TableName": table, "Item": {"pk": {"S": "c"}, "sk": {"N": "1"}, "big": {"N": "1E+100"}, "n": {"N": "1"}, "s": {"S": "x"}, "t": {"S": "y"},
        "b": {"B": "Cv8="}, "set": {"SS": ["a"]}, "map": {"M": {"k": {"N": "0.1000000000000000000001"}}}}}));
    // What the server holds, in its own spelling of the numbers.
    let original = ddb_item(&uri, &table, "c", 1);
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &uri);
    let tab = rig.tab;
    ddb_open(&mut rig, "us-east-1", &table);
    rig.rerun_table("\"pk\" = 'c'", "");
    let row = ddb_row(&rig, "c", "1");
    let (n, s, t) = (ca_column(&mut rig, "n"), ca_column(&mut rig, "s"), ca_column(&mut rig, "t"));
    for (column, typed) in [(n, "+8"), (s, "007"), (t, "null")] {
        rig.edit_cell(row, column, typed);
    }
    ddb_clone(&mut rig, row);
    assert!(ddb_type_first(&mut rig, r#""pk": "c", "sk": 2"#));
    ddb_discard(&mut rig);
    // Discarding drops the staged copy too: take it again from the edited row, and apply.
    for (column, typed) in [(n, "+8"), (s, "007"), (t, "null")] {
        rig.edit_cell(row, column, typed);
    }
    ddb_clone(&mut rig, row);
    assert!(ddb_type_first(&mut rig, r#""pk": "c", "sk": 2"#));
    rig.app.update(rig.visual, |this, cx| this.stage_empty_sql_insert(tab, cx));
    settle(rig.visual);
    // The new row is the staged one with no value yet (the other is the copy).
    let staged = rig.app.read_with(rig.visual, |this, _| {
        let runtime = this.workspace.runtime(tab).unwrap();
        this.active_grid().staged_rows().iter().copied().find(|row| runtime.staged_insert_at(*row).is_some_and(|(_, request)| request.values.is_empty())).expect("the new row")
    });
    let (pk, sk) = (ca_column(&mut rig, "pk"), ca_column(&mut rig, "sk"));
    for (column, typed) in [(pk, "c"), (sk, "3"), (n, ".5"), (s, "5"), (t, " true ")] {
        rig.edit_cell(staged, column, typed);
    }
    rig.app.update_in(rig.visual, |this, window, cx| {
        let index = this.workspace.runtime(tab).unwrap().staged_inserts().position(|request| request.values.iter().any(|(name, value)| name == "sk" && *value == MutationValue::Number("3".into()))).expect("the new row");
        this.open_staged_sql_insert_editor(tab, index, window, cx)
    });
    assert!(ddb_retype(&mut rig, |_| {}));
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    let copy = ddb_item(&uri, &table, "c", 2);
    assert_eq!((&copy["n"], &copy["s"], &copy["t"]), (&json!({"N": "8"}), &json!({"S": "007"}), &json!({"S": "null"})), "{copy}");
    for name in ["big", "b", "set", "map"] {
        assert_eq!(copy[name], original[name], "{name}: {copy}");
    }
    let new = ddb_item(&uri, &table, "c", 3);
    assert_eq!(new["n"]["N"].as_str().and_then(|n| n.parse::<f64>().ok()), Some(0.5), "{new}");
    assert_eq!((&new["s"], &new["t"]), (&json!({"S": "5"}), &json!({"S": " true "})), "{new}");
}
