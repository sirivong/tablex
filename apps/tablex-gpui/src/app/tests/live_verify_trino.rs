// Live verification of the Trino integration of the app, through the REAL Trino driver and the real UI. `#[ignore]`d: it needs a Trino
// server of its own with a catalog it may create schemas and tables in (Iceberg, Hive or memory):
//
//   TABLEX_TEST_TRINO_URI='trino://tablex@HOST:PORT/iceberg'
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_trino
//
// Every object the tests make lives in the schema `cf_vt_<random>` and is dropped again, pass or fail.

const TRINO_DRIVER: (&str, &str) = ("dbengine-trino", "");

/// Drops what the test made, each statement on its own (one that finds nothing to drop is no failure), on success and on a panic alike.
struct TrinoCleanup(std::sync::Arc<engine_driver_host::SharedDriverSession>, Vec<String>);

impl Drop for TrinoCleanup {
    fn drop(&mut self) {
        for sql in &self.1 {
            try_exec(&self.0, sql);
        }
    }
}

/// The catalog of the connection: the first part of the path of its URI.
fn tr_catalog(uri: &str) -> String {
    let rest = uri.split_once("://").map_or(uri, |(_, rest)| rest);
    let path = rest.split_once('/').map_or("", |(_, path)| path).split('?').next().unwrap_or_default();
    path.split('/').next().unwrap_or_default().to_owned()
}

fn tr_drops(s: &str) -> Vec<String> {
    ["DROP VIEW {s}.v_big", "DROP TABLE {s}.orders", "DROP TABLE {s}.customers", "DROP TABLE {s}.copy_of_customers", "DROP SCHEMA {s}"].map(|sql| sql.replace("{s}", s)).to_vec()
}

/// The scratch schema: customers (every type the grid shows), 250 orders to page through, and a view.
fn tr_make(rig: &mut SqlRig<'_>, s: &str) {
    for sql in [
        format!("CREATE SCHEMA {s}"),
        format!(
            "CREATE TABLE {s}.customers (id bigint, name varchar, active boolean, born date, seen timestamp(6), amount decimal(12,2), score double, tags array(varchar))"
        ),
        format!("CREATE TABLE {s}.orders (id bigint, customer_id bigint, total decimal(12,2), placed date)"),
        format!("CREATE VIEW {s}.v_big AS SELECT o.id, c.name, o.total FROM {s}.orders o JOIN {s}.customers c ON c.id = o.customer_id WHERE o.total > 100"),
    ] {
        run_confirmed(rig, &sql);
        vl_ok(rig, &sql);
    }
    run_confirmed(
        rig,
        &format!(
            "INSERT INTO {s}.customers VALUES (1, 'Ann', true, DATE '1990-05-17', TIMESTAMP '2024-02-29 13:14:15.123456', 1234.50, 1.5, ARRAY['a', 'b']), \
             (2, 'Bob', false, DATE '1985-01-02', TIMESTAMP '2023-12-31 23:59:59.000001', 0.05, -2.25, ARRAY[]), \
             (3, 'Zoë Ünï', NULL, NULL, NULL, NULL, NULL, NULL)"
        ),
    );
    vl_ok(rig, "the customers");
    run_confirmed(
        rig,
        &format!("INSERT INTO {s}.orders SELECT i, 1 + i % 3, CAST(i AS decimal(12,2)), date_add('day', i, DATE '2024-01-01') FROM UNNEST(sequence(1, 250)) AS t(i)"),
    );
    vl_ok(rig, "the 250 orders");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TRINO_URI (a Trino server of its own, a catalog it may create schemas in)"]
fn live_verify_trino_browses_the_catalogs_generates_sql_finds_data_and_runs_what_the_app_writes(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_TRINO_URI") else { return };
    let database = tr_catalog(&uri);
    let s = vc_name("cf_vt");
    let mut rig = nav_rig(cx, ConnectionKind::Trino, TRINO_DRIVER, &uri);
    let key = rig.key.clone();
    let _cleanup = TrinoCleanup(rig.session.clone(), tr_drops(&s));
    tr_make(&mut rig, &s);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {s}.orders")), "250");

    // 1. The navigator: the catalogs of the server (the database level), the schemas of one, then the groups of Trino.
    rig.expand(&connection_node(&key));
    let catalogs = rig.tree_children(&connection_node(&key));
    assert!(catalogs.iter().any(|name| name == &database) && catalogs.iter().any(|name| name == "system"), "{catalogs:?}");
    rig.expand(&database_node(&key, &database));
    let schemas = rig.tree_children(&database_node(&key, &database));
    assert!(schemas.contains(&s), "{schemas:?}");
    let schema = schema_node(&key, &database, &s);
    rig.expand(&schema);
    assert_eq!(rig.tree_children(&schema), ["Tables", "Views", "Materialized Views"]);
    let node = |name: &str| object_node(&key, &database, &s, name);
    rig.expand(&group_node(&key, &database, &s, ObjectGroup::Tables));
    assert_eq!(rig.tree_children(&group_node(&key, &database, &s, ObjectGroup::Tables)), ["customers", "orders"]);
    rig.expand(&node("orders"));
    assert_eq!(rig.tree_children(&node("orders")), ["Columns"]);
    let columns = node("orders").table_folder(crate::navigator::TableFolder::Columns).expect("a table");
    rig.expand(&columns);
    assert_eq!(rig.tree_children(&columns), ["id", "customer_id", "total", "placed"]);
    rig.click_node(&group_node(&key, &database, &s, ObjectGroup::Tables), "nav-disclosure");
    rig.expand(&group_node(&key, &database, &s, ObjectGroup::Views));
    assert_eq!(rig.tree_children(&group_node(&key, &database, &s, ObjectGroup::Views)), ["v_big"]);
    rig.click_node(&group_node(&key, &database, &s, ObjectGroup::Views), "nav-disclosure");

    // 2. DDL: the table's and the view's source, as the server prints them.
    let described = rig
        .session
        .lock()
        .unwrap()
        .describe_object(&serde_json::json!({ "database": database, "schema": s, "object": "orders" }))
        .expect("the driver describes the table");
    let ddl = described["ddl"].as_str().unwrap_or_default().to_owned();
    eprintln!("--- table DDL ---\n{ddl}");
    assert!(ddl.contains("CREATE TABLE") && ddl.contains("customer_id"), "{ddl}");

    // 3. Generate SQL: the SELECT is `LIMIT`, written under its schema, and it runs; an UPDATE needs a key Trino does not report.
    let app = rig.app.clone();
    rig.expand(&group_node(&key, &database, &s, ObjectGroup::Tables));
    assert_eq!(app.read_with(rig.visual, |this, _| this.generate_sql_kinds(&node("orders")).len()), 2, "SELECT and INSERT");
    gs_pick(&app, rig.visual, &node("orders"), "object-generate-select");
    let generated = wait_active_sql(&mut rig, "LIMIT");
    eprintln!("--- generated SELECT ---\n{generated}");
    assert!(generated.contains(&format!("FROM \"{s}\".\"orders\"\nLIMIT 100;")), "{generated}");
    rig.run(&generated);
    rig.wait_not_running("the generated select");
    vl_ok(&mut rig, "generated SELECT");
    assert_eq!(rig.rows(), 100);

    // 4. What the grid filter writes: Trino compares only what has the same type, so a date is `DATE '…'`.
    use crate::sql_filter::{build_where_with, SqlFilterColumnKind as Kind, SqlFilterMode, SqlFilterRule, TextCast};
    let rule = |column: &str, mode, value: &str, end: &str| SqlFilterRule { column: column.into(), mode, value: value.into(), end_value: end.into(), ..SqlFilterRule::default() };
    let condition = build_where_with(crate::sql_table::SqlDialect::TRINO, TextCast::Trino, &[rule("placed", SqlFilterMode::GreaterThanOrEqual, "2024-09-01", "")], |_| Kind::Temporal).unwrap();
    assert_eq!(condition, "\"placed\" >= DATE '2024-09-01'");
    let late = oa_scalar(&mut rig, &format!("SELECT count(*) FROM {s}.orders WHERE {condition}"));
    assert!(late.parse::<u32>().is_ok_and(|rows| rows > 0), "{late}");
    let listed = build_where_with(crate::sql_table::SqlDialect::TRINO, TextCast::Trino, &[rule("id", SqlFilterMode::In, "1, 2, 3", "")], |_| Kind::Number).unwrap();
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {s}.orders WHERE {listed}")), "3");
    let date_filter = build_where_with(crate::sql_table::SqlDialect::TRINO, TextCast::Trino, &[rule("placed", SqlFilterMode::Between, "2024-01-02", "2024-01-04")], |_| Kind::Temporal).unwrap();
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {s}.orders WHERE {date_filter}")), "3", "{date_filter}");
    let like = build_where_with(crate::sql_table::SqlDialect::TRINO, TextCast::Trino, &[rule("total", SqlFilterMode::Like, "5", "")], |_| Kind::Number).unwrap();
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {s}.orders WHERE {like}")), oa_scalar(&mut rig, &format!("SELECT count(*) FROM {s}.orders WHERE CAST(total AS varchar) LIKE '%5%'")), "{like}");

    // 5. Find data, Profile and the table statistics, as the app writes them for Trino.
    let customer_columns = [
        engine_driver_api::sql::TableColumn { name: "id".into(), data_type: "bigint".into(), ..Default::default() },
        engine_driver_api::sql::TableColumn { name: "name".into(), data_type: "varchar".into(), ..Default::default() },
        engine_driver_api::sql::TableColumn { name: "tags".into(), data_type: "array(varchar) (read-only)".into(), ..Default::default() },
    ];
    let find = |text: &str, mode| {
        crate::app::find_data::sql::plan(
            ConnectionKind::Trino,
            Some(&s),
            "customers",
            &customer_columns,
            &crate::app::find_data::sql::SearchOptions { text: text.into(), mode, ..Default::default() },
        )
        .unwrap()
        .unwrap()
        .sql
    };
    for (text, mode, rows) in [
        ("ANN", crate::app::find_data::sql::MatchMode::Contains, 1),
        ("bob", crate::app::find_data::sql::MatchMode::WholeWord, 1),
        ("^zo", crate::app::find_data::sql::MatchMode::Regex, 1),
        ("o", crate::app::find_data::sql::MatchMode::StartsWith, 0),
    ] {
        let sql = find(text, mode);
        run_confirmed(&mut rig, &sql);
        vl_ok(&mut rig, &sql);
        assert_eq!(rig.rows(), rows, "{sql}");
    }
    let table = crate::app::profile::sql::quoted_table(ConnectionKind::Trino, Some(&s), "orders").unwrap();
    let source = crate::app::profile::sql::Source::new(ConnectionKind::Trino, table.clone(), crate::app::profile::sql::Sample::Whole, false);
    use crate::app::profile::sql::Kind as Profile;
    let stats = source.stats("total", Profile::Number).unwrap();
    assert_eq!(oa_scalar(&mut rig, &stats.sql), "250");
    for sql in [
        source.top("customer_id", Profile::Number).unwrap().unwrap(),
        source.median("total", Profile::Number, 250).unwrap().unwrap(),
        source.bounds("total", Profile::Number).unwrap(),
        source.buckets("total", Profile::Number, 0.0, 10.0).unwrap(),
        source.stats("placed", Profile::Date).unwrap().sql,
        source.bounds("placed", Profile::Date).unwrap(),
        source.median("placed", Profile::Date, 250).unwrap().unwrap(),
        crate::app::profile::sql::probe(ConnectionKind::Trino, &table, 2),
    ] {
        run_confirmed(&mut rig, &sql);
        vl_ok(&mut rig, &sql);
    }
    let sql = crate::app::table_stats::stats_sql(ConnectionKind::Trino, &database, &s).unwrap();
    run_confirmed(&mut rig, &sql);
    vl_ok(&mut rig, "table stats");
    // The dependencies of a table: the view that reads it, found by the text of its definition.
    for query in crate::dependencies::sql::queries(&crate::dependencies::Subject { kind: ConnectionKind::Trino, place: s.clone(), name: "orders".into(), is_view: false, column: Some("total".into()) }) {
        run_confirmed(&mut rig, &query.sql);
        vl_ok(&mut rig, &query.sql);
        if query.sql.contains("view_definition") && !query.sql.contains("'related'") {
            assert_eq!(rig.rows(), 1, "{}", query.sql);
        }
    }

    // 6. The New menu's templates run as they are.
    let make = |create| {
        crate::app::object_actions::create_templates::template(ConnectionKind::Trino, crate::sql_table::SqlDialect::TRINO, create, Some(&s), Some("customers")).expect("offered").expect("quotable").text
    };
    use crate::app::object_actions::create_templates::CreateKind as Create;
    run_confirmed(&mut rig, &make(Create::Column).replace("\"new_column\"", "\"extra\""));
    vl_ok(&mut rig, "the column template");
    run_confirmed(&mut rig, &make(Create::View));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TRINO_URI (a Trino server of its own, a catalog it may create schemas in)"]
fn live_verify_trino_opens_a_table_pages_it_explains_and_lists_and_cancels_queries(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_TRINO_URI") else { return };
    let database = tr_catalog(&uri);
    let s = vc_name("cf_vt");
    let mut rig = nav_rig(cx, ConnectionKind::Trino, TRINO_DRIVER, &uri);
    let _cleanup = TrinoCleanup(rig.session.clone(), tr_drops(&s));
    tr_make(&mut rig, &s);

    // Open the table: its structure comes from the driver, the first page has the rows of one page, then the next ones.
    rig.set_page_size(100);
    rig.open_table_in(&database, Some(&s), "orders");
    rig.wait_structure();
    assert_eq!(rig.rows(), 100);
    assert_eq!(rig.paging(), (0, true));
    rig.next_page();
    rig.wait_not_running("page 2");
    assert_eq!((rig.paging(), rig.rows()), ((1, true), 100));
    rig.next_page();
    rig.wait_not_running("page 3");
    assert_eq!((rig.paging(), rig.rows()), ((2, false), 50));

    // The values of every type, as the grid shows them: a time zone aware timestamp is the UTC instant, an array is the server's text.
    run_confirmed(&mut rig, &format!("SELECT id, born, seen, amount, active, tags FROM {s}.customers ORDER BY id"));
    vl_ok(&mut rig, "the typed customers");
    assert_eq!(dt_select(&rig.session, &format!("SELECT id, born, seen, amount, active FROM {s}.customers ORDER BY id")), "1|1990-05-17|2024-02-29 13:14:15.123456|1234.50|true\n2|1985-01-02|2023-12-31 23:59:59.000001|0.05|false\n3|~|~|~|~");

    // Explain: the distributed plan as a tree, with the table each scan reads and the row estimates of the connector.
    let lex = engine_plan::ExplainDialect::Trino.default_lex_options();
    let sql = format!("SELECT c.name, count(*) FROM {s}.orders o JOIN {s}.customers c ON c.id = o.customer_id GROUP BY c.name");
    let statement = engine_plan::explain_sql(engine_plan::ExplainDialect::Trino, engine_plan::ExplainMode::Estimate, &sql, true, &lex).unwrap();
    assert!(statement.sql.starts_with("EXPLAIN (FORMAT JSON) "));
    let text = dt_select(&rig.session, &statement.sql);
    let plan = engine_plan::Plan::parse(
        engine_plan::ExplainDialect::Trino,
        engine_plan::ExplainMode::Estimate,
        &engine_plan::PlanRows { columns: vec!["Query Plan".into()], rows: vec![vec![Some(text)]] },
    )
    .expect("the plan parses");
    assert!(plan.nodes.iter().any(|node| node.object.as_deref().is_some_and(|object| object.contains("orders"))), "{:?}", plan.nodes.iter().map(|node| (&node.operation, &node.object)).collect::<Vec<_>>());
    assert!(plan.nodes.iter().any(|node| node.operation == "RemoteSource"));

    // The Process List: the queries that are not over, this very one among them, marked as the app's own (the last cell).
    let engine = crate::app::process_list::ProcessEngine::of(ConnectionKind::Trino).expect("Trino has a process list");
    let list = dt_select(&rig.session, engine.list);
    eprintln!("--- queries ---\n{list}");
    assert!(list.lines().any(|line| line.ends_with("|true")), "{list}");
    // The statement that stops a query is the server's own procedure: an id it does not know is its error, not the app's.
    assert!(!try_exec(&rig.session, "CALL system.runtime.kill_query(query_id => '20000101_000000_00000_xxxxx', message => 'test')"));
}
