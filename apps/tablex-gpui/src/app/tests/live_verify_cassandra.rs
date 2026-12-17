// Live verification of the Cassandra and ScyllaDB integration of the app, through the REAL Cassandra driver and the real UI.
// `#[ignore]`d: it needs a node of its own that may create keyspaces (never a real one):
//
//   TABLEX_TEST_CASSANDRA_URI='cassandra://127.0.0.1:19042'   TABLEX_TEST_SCYLLA_URI='cassandra://127.0.0.1:19043'
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_cassandra
//
// Every object the tests make lives in the keyspace `cf_vca_<random>`, which is dropped again, pass or fail.

const CASSANDRA_DRIVER: (&str, &str) = ("dbengine-cassandra", "");

/// Drops the keyspace the test made, on success and on a panic alike.
struct CassCleanup(std::sync::Arc<engine_driver_host::SharedDriverSession>, String);

impl Drop for CassCleanup {
    fn drop(&mut self) {
        try_exec(&self.0, &format!("DROP KEYSPACE IF EXISTS {}", self.1));
    }
}

const CA_UUID: &str = "123e4567-e89b-12d3-a456-426614174000";

/// The scratch keyspace: customers (every type the grid shows), 250 orders to page through and an index; the materialized view only
/// where the server allows one (Cassandra 5 has them off by default). Whether the view exists is the answer.
fn ca_make(rig: &mut SqlRig<'_>, ks: &str) -> bool {
    for sql in [
        format!("CREATE KEYSPACE {ks} WITH replication = {{'class': 'NetworkTopologyStrategy', 'replication_factor': 1}}"),
        format!("CREATE TYPE {ks}.address (street text, zip int)"),
        format!(
            "CREATE TABLE {ks}.customers (id int PRIMARY KEY, name text, active boolean, born date, seen timestamp, amount decimal, big varint, ref uuid, tags set<text>, home frozen<address>)"
        ),
        format!("CREATE TABLE {ks}.orders (tenant int, id int, customer_id int, total decimal, placed date, PRIMARY KEY ((tenant), id))"),
        format!("CREATE INDEX orders_by_customer ON {ks}.orders (customer_id)"),
    ] {
        run_confirmed(rig, &sql);
        vl_ok(rig, &sql);
    }
    run_confirmed(
        rig,
        &format!(
            "INSERT INTO {ks}.customers (id, name, active, born, seen, amount, big, ref, tags, home) VALUES (1, 'Ann', true, '1990-05-17', '2024-02-29 13:14:15.123+0000', 1234.50, 123456789012345678901234567890, {CA_UUID}, {{'a', 'b'}}, {{street: 'Main', zip: 94000}}); \
             INSERT INTO {ks}.customers (id, name, active, born, seen, amount, big, ref) VALUES (2, 'Bob', false, '1985-01-02', '2023-12-31 23:59:59.000+0000', 0.05, -7, 223e4567-e89b-12d3-a456-426614174000); \
             INSERT INTO {ks}.customers (id, name) VALUES (3, 'Zoë Ünï')"
        ),
    );
    vl_ok(rig, "the customers");
    let orders: Vec<String> = (1..=250).map(|id| format!("INSERT INTO {ks}.orders (tenant, id, customer_id, total, placed) VALUES (1, {id}, {}, {id}, '2024-01-01')", 1 + id % 3)).collect();
    run_confirmed(rig, &orders.join("; "));
    vl_ok(rig, "the 250 orders");
    try_exec(
        &rig.session,
        &format!(
            "CREATE MATERIALIZED VIEW {ks}.orders_by_customer_view AS SELECT * FROM {ks}.orders WHERE customer_id IS NOT NULL AND tenant IS NOT NULL AND id IS NOT NULL PRIMARY KEY ((customer_id), tenant, id)"
        ),
    )
}

/// The index of the grid's column `name` in the active tab, once the grid has it (a rerun answers a moment after it was asked).
fn ca_column(rig: &mut SqlRig<'_>, name: &str) -> usize {
    for _ in 0..250 {
        settle(rig.visual);
        let found = rig.app.read_with(rig.visual, |this, _| (0..this.active_grid().column_count()).find(|column| this.active_grid().column_name(*column) == Some(name)));
        if let Some(column) = found {
            return column;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let names: Vec<String> = rig.app.read_with(rig.visual, |this, _| (0..this.active_grid().column_count()).filter_map(|column| this.active_grid().column_name(column).map(str::to_owned)).collect());
    panic!("no column {name} in {names:?}, {:?}, {:?}", rig.status(), rig.log())
}

/// `open_table_in` that says what the run answered when it did not get ready.
fn ca_open(rig: &mut SqlRig<'_>, ks: &str, table: &str) {
    let tab = rig.tab;
    let columns = describe_columns(&rig.session, ks, Some(ks), table);
    let (ks2, table2) = (ks.to_owned(), table.to_owned());
    rig.app.update(rig.visual, |this, cx| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.database = ks2.clone();
        target.schema = Some(ks2);
        target.collection = table2.clone();
        target.query_mode = Some(QueryMode::SqlTable);
        let target = target.clone();
        let sql = crate::sql_table::base_select(this.sql_table_dialect(&target), target.schema.as_deref(), &table2).unwrap();
        this.workspace.tab_mut(tab).unwrap().sql = sql;
        this.workspace.runtime_mut(tab).unwrap().structure_columns = columns;
        this.run_active_tab_query(cx);
    });
    for _ in 0..500 {
        settle(rig.visual);
        if !matches!(rig.status(), crate::query::QueryStatus::Running { .. }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let statement = rig.app.read_with(rig.visual, |this, _| this.sql_table_statement(this.workspace.tab(tab).unwrap()));
    assert!(matches!(rig.status(), crate::query::QueryStatus::Ready { .. }), "{table}: {:?} / {statement:?} / {:?}", rig.status(), rig.log());
}

fn cass_live_verify(cx: &mut TestAppContext, uri: &str) {
    let ks = vc_name("cf_vca");
    let mut rig = nav_rig(cx, ConnectionKind::Cassandra, CASSANDRA_DRIVER, uri);
    let key = rig.key.clone();
    let _cleanup = CassCleanup(rig.session.clone(), ks.clone());
    let with_view = ca_make(&mut rig, &ks);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {ks}.orders")), "250");

    // 1. The navigator: the keyspaces (the database level), then the groups, the tables, and a table's columns and indexes.
    rig.expand(&connection_node(&key));
    let keyspaces = rig.tree_children(&connection_node(&key));
    assert!(keyspaces.contains(&ks) && keyspaces.iter().any(|name| name == "system_schema"), "{keyspaces:?}");
    rig.expand(&database_node(&key, &ks));
    let schema = schema_node(&key, &ks, &ks);
    rig.expand(&schema);
    assert_eq!(rig.tree_children(&schema), ["Tables", "Materialized Views", "Types", "Functions"]);
    let node = |name: &str| object_node(&key, &ks, &ks, name);
    rig.expand(&group_node(&key, &ks, &ks, ObjectGroup::Tables));
    assert_eq!(rig.tree_children(&group_node(&key, &ks, &ks, ObjectGroup::Tables)), ["customers", "orders"]);
    rig.expand(&node("orders"));
    assert_eq!(rig.tree_children(&node("orders")), ["Columns", "Indexes"]);
    let columns = node("orders").table_folder(crate::navigator::TableFolder::Columns).expect("a table");
    rig.expand(&columns);
    assert_eq!(rig.tree_children(&columns), ["tenant", "id", "customer_id", "placed", "total"]);
    let indexes = node("orders").table_folder(crate::navigator::TableFolder::Indexes).expect("a table");
    rig.expand(&indexes);
    assert_eq!(rig.tree_children(&indexes), ["orders_by_customer"]);
    rig.click_node(&group_node(&key, &ks, &ks, ObjectGroup::Tables), "nav-disclosure");
    rig.expand(&group_node(&key, &ks, &ks, ObjectGroup::Types));
    assert_eq!(rig.tree_children(&group_node(&key, &ks, &ks, ObjectGroup::Types)), ["address"]);
    if with_view {
        rig.expand(&group_node(&key, &ks, &ks, ObjectGroup::MaterializedViews));
        assert_eq!(rig.tree_children(&group_node(&key, &ks, &ks, ObjectGroup::MaterializedViews)), ["orders_by_customer_view"]);
    }

    // 2. DDL as the server prints it, and the keys and the index in the properties.
    let described = rig.session.lock().unwrap().describe_object(&serde_json::json!({ "database": ks, "object": "orders" })).expect("the driver describes the table");
    let ddl = described["ddl"].as_str().unwrap_or_default().to_owned();
    eprintln!("--- table DDL ---\n{ddl}");
    assert!(ddl.contains("CREATE TABLE") && ddl.contains("PRIMARY KEY") && ddl.contains("customer_id"), "{ddl}");
    assert_eq!(described["indexes"].as_array().map(Vec::len), Some(1), "{described}");

    // 3. Generate SQL: the SELECT is `LIMIT` under its keyspace and runs; the UPDATE and DELETE name the whole key.
    let app = rig.app.clone();
    rig.expand(&group_node(&key, &ks, &ks, ObjectGroup::Tables));
    assert_eq!(app.read_with(rig.visual, |this, _| this.generate_sql_kinds(&node("orders")).len()), 4, "SELECT, INSERT, UPDATE and DELETE");
    gs_pick(&app, rig.visual, &node("orders"), "object-generate-select");
    let generated = wait_active_sql(&mut rig, "LIMIT");
    eprintln!("--- generated SELECT ---\n{generated}");
    assert!(generated.contains(&format!("FROM \"{ks}\".\"orders\"\nLIMIT 100;")), "{generated}");
    rig.run(&generated);
    rig.wait_not_running("the generated select");
    vl_ok(&mut rig, "generated SELECT");
    assert_eq!(rig.rows(), 100);
    gs_pick(&app, rig.visual, &node("orders"), "object-generate-delete");
    let generated = wait_active_sql(&mut rig, "DELETE");
    assert!(generated.contains(&format!("DELETE FROM \"{ks}\".\"orders\"\nWHERE \"tenant\" = :tenant\n  AND \"id\" = :id;")), "{generated}");

    // 4. The values of every type, as the grid shows them, and what the app writes back for them (copy as SQL).
    let one = dt_select(&rig.session, &format!("SELECT id, name, active, born, seen, amount, big, ref FROM {ks}.customers WHERE id = 1"));
    assert_eq!(one, format!("1|Ann|true|1990-05-17|2024-02-29 13:14:15.123|1234.50|123456789012345678901234567890|{CA_UUID}"));
    assert_eq!(dt_select(&rig.session, &format!("SELECT tags, home FROM {ks}.customers WHERE id = 1")), "[\"a\",\"b\"]|{\"street\":\"Main\",\"zip\":94000}");
    assert_eq!(dt_select(&rig.session, &format!("SELECT id, born, seen, amount, ref, tags FROM {ks}.customers WHERE id = 3")), "3|~|~|~|~|~");
    let target = crate::app::results::copy::SqlTarget {
        dialect: crate::sql_table::SqlDialect::CASSANDRA,
        binary: crate::sql_table::BinaryLiteral::for_kind(ConnectionKind::Cassandra),
    };
    let literal = |raw: &str, data_type: &str| crate::app::results::copy::sql_literal(Some(raw), data_type, target).unwrap();
    run_confirmed(
        &mut rig,
        &format!(
            "INSERT INTO {ks}.customers (id, name, born, seen, amount, big, ref) VALUES (10, {}, {}, {}, {}, {}, {})",
            literal("it's", "text"),
            literal("1990-05-17", "date"),
            literal("2024-02-29 13:14:15.123", "timestamp (utc)"),
            literal("1234.50", "decimal"),
            literal("123456789012345678901234567890", "varint"),
            literal(CA_UUID, "uuid"),
        ),
    );
    vl_ok(&mut rig, "the copied INSERT");
    assert_eq!(dt_select(&rig.session, &format!("SELECT id, name, born, seen, amount, big, ref FROM {ks}.customers WHERE id = 10")), format!("10|it's|1990-05-17|2024-02-29 13:14:15.123|1234.50|123456789012345678901234567890|{CA_UUID}"));
    assert!(crate::app::results::copy::sql_literal(Some("[1]"), "list<int> (read-only)", target).is_err());

    // 5. Filters: a column that is no key needs ALLOW FILTERING, which a table tab adds itself; the builder writes only what CQL takes.
    run_confirmed(&mut rig, &format!("SELECT * FROM {ks}.orders WHERE placed = '2024-01-01'"));
    assert!(matches!(rig.status(), crate::query::QueryStatus::Failed(_)), "CQL refuses a filter on a column that is no key and has no index");
    ca_open(&mut rig, &ks, "orders");
    rig.wait_structure();
    rig.rerun_table("placed = '2024-01-01' AND tenant = 1", "");
    vl_ok(&mut rig, "the filtered table");
    assert_eq!(rig.rows(), 200, "the first page of 200 of the 250 rows");
    let tab = rig.tab;
    let statement = rig.app.read_with(rig.visual, |this, _| this.sql_table_statement(this.workspace.tab(tab).unwrap())).unwrap();
    assert!(statement.ends_with("\nALLOW FILTERING") && statement.contains("WHERE placed = '2024-01-01' AND tenant = 1"), "{statement}");
    rig.rerun_table("", "");
    let plain = rig.app.read_with(rig.visual, |this, _| this.sql_table_statement(this.workspace.tab(tab).unwrap())).unwrap();
    assert!(!plain.contains("ALLOW FILTERING"), "{plain}");
    use crate::sql_filter::{build_where_with, SqlFilterColumnKind as Kind, SqlFilterMode, SqlFilterRule, TextCast};
    let rule = |column: &str, mode, value: &str| SqlFilterRule { column: column.into(), mode, value: value.into(), ..SqlFilterRule::default() };
    let kinds = |column: &str| if column == "ref" { Kind::Other } else { Kind::Number };
    let condition = build_where_with(
        crate::sql_table::SqlDialect::CASSANDRA,
        TextCast::Cql,
        &[rule("tenant", SqlFilterMode::Equals, "1"), rule("id", SqlFilterMode::In, "1, 2, 3")],
        kinds,
    )
    .unwrap();
    assert_eq!(condition, "\"tenant\" = 1 AND \"id\" IN (1, 2, 3)");
    rig.rerun_table(&condition, "");
    vl_ok(&mut rig, &condition);
    assert_eq!(rig.rows(), 3);
    let uuid_filter = build_where_with(crate::sql_table::SqlDialect::CASSANDRA, TextCast::Cql, &[rule("ref", SqlFilterMode::Equals, CA_UUID)], kinds).unwrap();
    // The next table starts without the filter of this one.
    rig.rerun_table("", "");
    ca_open(&mut rig, &ks, "customers");
    rig.rerun_table(&uuid_filter, "");
    vl_ok(&mut rig, &uuid_filter);
    assert_eq!(rig.rows(), 2, "Ann and the copy of her row");
    assert!(build_where_with(crate::sql_table::SqlDialect::CASSANDRA, TextCast::Cql, &[rule("name", SqlFilterMode::Like, "A")], kinds).is_err());

    rig.rerun_table("", "");
    // 6. Editing: a key column is the row's address, a collection is read-only, an insert needs the whole key, the batch is not atomic.
    ca_open(&mut rig, &ks, "orders");
    rig.wait_structure();
    rig.rerun_table("tenant = 1 AND id = 5", "");
    assert_eq!(rig.rows(), 1);
    let total = ca_column(&mut rig, "total");
    rig.edit_cell(0, total, "99.50");
    rig.stage_insert(r#"{"tenant":9,"id":1000,"customer_id":1,"total":"1.25","placed":"2024-03-01"}"#);
    assert_eq!(rig.staged(), (1, 1));
    let request = rig.batch_request();
    eprintln!("--- batch ---\n{}", request.payload);
    assert_eq!(request.kind, "batch");
    assert_eq!(request.database.as_deref(), Some(ks.as_str()));
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None);
    assert_eq!(rig.staged(), (0, 0));
    assert_eq!(dt_select(&rig.session, &format!("SELECT total FROM {ks}.orders WHERE tenant = 1 AND id = 5")), "99.50");
    assert_eq!(dt_select(&rig.session, &format!("SELECT customer_id, total, placed FROM {ks}.orders WHERE tenant = 9 AND id = 1000")), "1|1.25|2024-03-01");
    // An insert of a key that exists is refused, and nothing of the batch is written.
    rig.stage_insert(r#"{"tenant":9,"id":1000,"customer_id":2,"total":"7"}"#);
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(dt_select(&rig.session, &format!("SELECT customer_id FROM {ks}.orders WHERE tenant = 9 AND id = 1000")), "1", "the row is not overwritten");
    assert!(!rig.log().is_empty(), "the refusal is in the error log");
    // The refused insert stays staged (the user fixes it or drops it): dropped here, so the next table can be opened.
    let tab = rig.tab;
    assert_eq!(rig.staged(), (0, 1));
    rig.app.update(rig.visual, |this, _| this.workspace.runtime_mut(tab).unwrap().pending_sql_rows.clear());
    rig.rerun_table("", "");
    // The collection columns of a table are read-only in the grid.
    ca_open(&mut rig, &ks, "customers");
    rig.wait_structure();
    rig.rerun_table("id = 1", "");
    let (tags, home) = (ca_column(&mut rig, "tags"), ca_column(&mut rig, "home"));
    for column in [tags, home] {
        let reason = rig.app.read_with(rig.visual, |this, _| this.sql_column_read_only_reason(tab, column));
        assert!(reason.is_some(), "column {column}");
    }
    let seen = ca_column(&mut rig, "seen");
    assert!(rig.app.read_with(rig.visual, |this, _| this.sql_column_read_only_reason(tab, seen)).is_none(), "a timestamp is editable");

    // 7. The New menu's templates run as they are.
    let make = |create, table| {
        crate::app::object_actions::create_templates::template(ConnectionKind::Cassandra, crate::sql_table::SqlDialect::CASSANDRA, create, Some(&ks), table).expect("offered").expect("quotable").text
    };
    use crate::app::object_actions::create_templates::CreateKind as Create;
    // (Straight to the driver: the tab is a table tab by now, which runs its own table when asked to run text.)
    for text in [
        make(Create::Column, Some("customers")).replace("\"new_column\"", "\"extra\""),
        make(Create::Index, Some("customers")).replace("\"new_index\"", "\"customers_by_name\"").replace("\"column_name\"", "\"name\""),
        make(Create::Type, None).replace("\"new_type\"", "\"pair\""),
    ] {
        assert!(try_exec(&rig.session, &text), "{text}");
    }
    assert_eq!(dt_select(&rig.session, &format!("SELECT type_name FROM system_schema.types WHERE keyspace_name = '{ks}' AND type_name = 'pair'")), "pair");
    // The table statistics and dependencies are not offered for CQL, and nothing of them is written.
    assert!(crate::app::table_stats::stats_sql(ConnectionKind::Cassandra, &ks, &ks).is_none());
    assert!(crate::dependencies::sql::queries(&crate::dependencies::Subject { kind: ConnectionKind::Cassandra, place: ks.clone(), name: "orders".into(), is_view: false, column: None }).is_empty());
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_CASSANDRA_URI (a Cassandra node of its own that may create keyspaces)"]
fn live_verify_cassandra_browses_generates_sql_filters_copies_and_edits_by_key(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_CASSANDRA_URI") else { return };
    cass_live_verify(cx, &uri);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_SCYLLA_URI (a ScyllaDB node of its own that may create keyspaces)"]
fn live_verify_scylladb_browses_generates_sql_filters_copies_and_edits_by_key(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_SCYLLA_URI") else { return };
    cass_live_verify(cx, &uri);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_CASSANDRA_URI (a Cassandra node of its own that may create keyspaces)"]
fn live_verify_cassandra_pages_a_table_and_runs_a_batch_script(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_CASSANDRA_URI") else { return };
    let ks = vc_name("cf_vca");
    let mut rig = nav_rig(cx, ConnectionKind::Cassandra, CASSANDRA_DRIVER, &uri);
    let _cleanup = CassCleanup(rig.session.clone(), ks.clone());
    ca_make(&mut rig, &ks);
    // A batch is one statement of a script, and its writes are all there afterwards.
    run_confirmed(
        &mut rig,
        &format!("BEGIN UNLOGGED BATCH INSERT INTO {ks}.orders (tenant, id, customer_id) VALUES (2, 1, 1); INSERT INTO {ks}.orders (tenant, id, customer_id) VALUES (2, 2, 1); APPLY BATCH"),
    );
    vl_ok(&mut rig, "the batch");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {ks}.orders WHERE tenant = 2")), "2");
    // A `DELETE` that does not name the whole key asks first (the dialog is confirmed by the helper) and removes the partition.
    run_confirmed(&mut rig, &format!("DELETE FROM {ks}.orders WHERE tenant = 2"));
    vl_ok(&mut rig, "the partition delete");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {ks}.orders WHERE tenant = 2")), "0");
    // Pages of the server's paging state: 100, 100, 50 rows, then no next page.
    rig.set_page_size(100);
    rig.open_table_in(&ks, Some(&ks), "orders");
    rig.wait_structure();
    assert_eq!((rig.rows(), rig.paging()), (100, (0, true)));
    rig.next_page();
    rig.wait_not_running("page 2");
    assert_eq!((rig.rows(), rig.paging()), (100, (1, true)));
    rig.next_page();
    rig.wait_not_running("page 3");
    assert_eq!((rig.rows(), rig.paging()), (50, (2, false)));
}
