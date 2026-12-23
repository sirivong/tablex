use super::sql::{queries, Gap};
use super::*;
use engine_driver_api::sql::{TableColumn, TableTrigger};

fn subject(kind: ConnectionKind, place: &str, name: &str) -> Subject {
    Subject { kind, place: place.into(), name: name.into(), is_view: false, column: None }
}

fn row(direction: &str, kind: &str, schema: &str, name: &str, how: &str, text: &str) -> Vec<Option<String>> {
    [direction, kind, schema, name, how, text].iter().map(|part| Some((*part).to_owned())).collect()
}

fn fk(name: &str, table: &str, columns: &[&str], referenced: &str, referenced_columns: &[&str]) -> TableForeignKey {
    TableForeignKey {
        name: name.into(),
        table: table.into(),
        columns: columns.iter().map(|column| (*column).to_owned()).collect(),
        referenced_table: referenced.into(),
        referenced_columns: referenced_columns.iter().map(|column| (*column).to_owned()).collect(),
        on_update: None,
        on_delete: None,
        definition: None,
    }
}

fn properties() -> TableProperties {
    TableProperties {
        columns: vec![TableColumn { name: "id".into(), data_type: "integer".into(), nullable: false, primary_key: true, ..TableColumn::default() }],
        keys: None,
        foreign_keys: Some(vec![fk("orders_customer_fk", "orders", &["customer_id"], "public.customers", &["id"]), fk("orders_region_fk", "orders", &["region"], "regions", &["code"])]),
        indexes: None,
        references: Some(vec![fk("items_order_fk", "items", &["order_id"], "orders", &["id"])]),
        triggers: Some(vec![TableTrigger { name: "orders_audit".into(), timing: Some("AFTER".into()), events: vec!["INSERT".into(), "UPDATE".into()], enabled: Some(true), definition: Some("CREATE TRIGGER orders_audit AFTER INSERT OR UPDATE ON orders FOR EACH ROW EXECUTE FUNCTION audit(total)".into()) }]),
        ddl: None,
    }
}

#[test]
fn a_name_is_found_as_a_whole_word_whatever_the_case_and_the_quotes() {
    assert!(mentions("SELECT * FROM Orders o", "orders"));
    assert!(mentions("select 1 from \"orders\"", "orders"));
    assert!(mentions("FROM `shop`.`orders`", "orders"));
    assert!(mentions("FROM [dbo].[orders];", "orders"));
    assert!(!mentions("SELECT * FROM orders_archive", "orders"), "a longer name is another name");
    assert!(!mentions("SELECT * FROM reorders", "orders"));
    assert!(!mentions("SELECT 1", ""));
    assert!(mentions("ORDERS", "orders"));
}

#[test]
fn a_name_written_after_its_schema_is_qualified_however_it_is_quoted() {
    for text in ["FROM public.orders", "FROM \"public\".\"orders\"", "FROM `public`.`orders`", "FROM [public].[orders]", "from PUBLIC.orders"] {
        assert!(mentions_qualified(text, "public", "orders"), "{text}");
    }
    assert!(!mentions_qualified("FROM orders", "public", "orders"));
    assert!(!mentions_qualified("FROM other.orders", "public", "orders"));
    assert!(!mentions_qualified("FROM notpublic.orders", "public", "orders"), "the schema is a whole word too");
    assert!(!mentions_qualified("FROM public.orders", "", "orders"));
}

#[test]
fn the_dependency_catalog_is_certain_and_a_definition_is_as_sure_as_it_names_the_object() {
    let subject = subject(ConnectionKind::Postgres, "public", "orders");
    let rows = vec![
        row("used_by", "view", "public", "v_catalog", "catalog", "SELECT 1"),
        row("used_by", "view", "public", "v_qualified", "text", "SELECT * FROM public.orders"),
        row("used_by", "view", "public", "v_bare", "text", "SELECT * FROM orders"),
        row("used_by", "view", "public", "v_other", "text", "SELECT * FROM orders_archive"),
        row("used_by", "routine", "public", "refresh()", "text", "BEGIN UPDATE public.orders SET x = 1; END"),
        row("used_by", "matview", "reports", "m_daily", "catalog", "SELECT date_trunc('day', created) FROM public.orders"),
    ];
    let items = merge(items_from_rows(&subject, &rows));
    let grades: Vec<(&str, Grade, Kind)> = items.iter().map(|item| (item.name.as_str(), item.grade, item.kind)).collect();
    assert_eq!(
        grades,
        [
            ("v_catalog", Grade::Certain, Kind::View),
            ("m_daily", Grade::Certain, Kind::MaterializedView),
            ("v_qualified", Grade::Likely, Kind::View),
            ("refresh()", Grade::Likely, Kind::Routine),
            ("v_bare", Grade::Possible, Kind::View),
        ],
        "a definition that does not hold the name as a word (orders_archive) is not an item"
    );
    // What a click opens: a view's data, a routine's definition in an editor.
    assert_eq!(items[0].open, Open::Table { schema: "public".into(), name: "v_catalog".into() });
    let routine = items.iter().find(|item| item.kind == Kind::Routine).unwrap();
    assert_eq!(routine.open, Open::Text { title: "refresh()".into(), text: "BEGIN UPDATE public.orders SET x = 1; END".into() });
}

#[test]
fn a_function_body_that_ends_with_the_name_before_its_dollar_quote_names_it() {
    let definition = "CREATE OR REPLACE FUNCTION public.g() RETURNS bigint LANGUAGE sql AS $function$SELECT count(*) FROM orders$function$";
    let rows = vec![row("used_by", "routine", "public", "g()", "text", definition)];
    let items = items_from_rows(&subject(ConnectionKind::Postgres, "public", "orders"), &rows);
    assert_eq!(items.iter().map(|item| (item.name.as_str(), item.grade)).collect::<Vec<_>>(), [("g()", Grade::Possible)]);
    let qualified = vec![row("used_by", "routine", "public", "h()", "text", "AS $$SELECT 1 FROM public.orders$$")];
    assert_eq!(items_from_rows(&subject(ConnectionKind::Postgres, "public", "orders"), &qualified)[0].grade, Grade::Likely);
    // Other engines keep `$` in names: Oracle's V$SESSION is one word.
    let oracle = vec![row("used_by", "routine", "APP", "P", "text", "SELECT * FROM v$session$x")];
    assert!(items_from_rows(&subject(ConnectionKind::Oracle, "APP", "v$session"), &oracle).is_empty());
    assert_eq!(blank_dollar_quotes(ConnectionKind::Postgres, "a $$b$$ c $1 d"), "a   b   c $1 d");
}

#[test]
fn what_a_view_uses_is_graded_by_the_name_of_what_it_reads_in_its_own_definition() {
    let subject = Subject { is_view: true, ..subject(ConnectionKind::Mariadb, "shop", "v_totals") };
    let definition = "select `shop`.`orders`.`id` AS `id`, c.name from `shop`.`orders` join customers c";
    let rows = vec![
        row("uses", "table", "shop", "orders", "text", definition),
        row("uses", "table", "shop", "customers", "text", definition),
        row("uses", "table", "shop", "products", "text", definition),
        row("uses", "table", "shop", "regions", "catalog", ""),
    ];
    let items = merge(items_from_rows(&subject, &rows));
    let found: Vec<(&str, Grade)> = items.iter().map(|item| (item.name.as_str(), item.grade)).collect();
    assert_eq!(found, [("regions", Grade::Certain), ("orders", Grade::Likely), ("customers", Grade::Possible)], "products is not in the text");
    assert!(items.iter().all(|item| item.direction == Direction::Uses));
}

#[test]
fn a_column_keeps_the_dependents_that_name_it_at_most_likely_and_those_that_select_everything_as_possible() {
    let subject = Subject { column: Some("total".into()), ..subject(ConnectionKind::Mysql, "shop", "orders") };
    let rows = vec![
        row("used_by", "view", "shop", "v_named", "catalog", "select `orders`.`total` from `orders`"),
        row("used_by", "view", "shop", "v_star", "catalog", "select * from `orders`"),
        row("used_by", "view", "shop", "v_other", "catalog", "select `id` from `orders`"),
        row("used_by", "view", "shop", "v_unread", "catalog", ""),
        row("used_by", "view", "shop", "v_total_sum", "text", "select sum(total_price) from shop.orders"),
        row("related", "column", "shop", "invoices", "name", "total"),
    ];
    let items = merge(items_from_rows(&subject, &rows));
    let found: Vec<(&str, Grade)> = items.iter().map(|item| (item.name.as_str(), item.grade)).collect();
    assert_eq!(found, [("v_named", Grade::Likely), ("v_star", Grade::Possible), ("v_unread", Grade::Possible), ("invoices", Grade::Possible)]);
    let related = items.iter().find(|item| item.direction == Direction::Related).unwrap();
    assert_eq!((related.kind, related.detail.as_str()), (Kind::Column, "total"));
    assert_eq!(related.open, Open::Table { schema: "shop".into(), name: "invoices".into() });
}

#[test]
fn a_view_and_a_materialized_view_found_twice_are_one_item_and_the_more_specific_kind_wins() {
    let item = |kind, grade| Item { direction: Direction::UsedBy, kind, grade, schema: "shop".into(), name: "mv_daily".into(), detail: String::new(), open: Open::Nothing };
    let merged = merge([item(Kind::View, Grade::Certain), item(Kind::MaterializedView, Grade::Possible)]);
    assert_eq!(merged.iter().map(|item| (item.kind, item.grade)).collect::<Vec<_>>(), [(Kind::MaterializedView, Grade::Certain)]);
}

#[test]
fn a_select_everything_is_a_wildcard_and_a_count_or_a_product_is_not() {
    for text in ["SELECT * FROM orders", "select o.* from orders o", "SELECT id, * FROM orders", "SELECT DISTINCT * FROM t", "select\n  *\nfrom t"] {
        assert!(selects_everything(text), "{text}");
    }
    for text in ["SELECT count(*) FROM orders", "SELECT COUNT( * ) FROM orders", "SELECT a * b FROM t", "SELECT price*2 FROM t", "SELECT /* all of it */ a FROM t", "SELECT 1"] {
        assert!(!selects_everything(text), "{text}");
    }
}

#[test]
fn rows_that_are_not_what_the_queries_answer_are_left_out() {
    let subject = subject(ConnectionKind::Sqlite, "main", "t");
    let rows = vec![
        vec![Some("used_by".into())],
        row("sideways", "view", "main", "v", "catalog", ""),
        row("used_by", "gizmo", "main", "v", "catalog", ""),
        row("used_by", "view", "main", "", "catalog", ""),
        row("used_by", "view", "main", "v", "guess", ""),
        vec![Some("used_by".into()), Some("view".into()), None, Some("ok".into()), Some("catalog".into()), None],
    ];
    let items = items_from_rows(&subject, &rows);
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!((items[0].name.as_str(), items[0].schema.as_str(), items[0].grade), ("ok", "", Grade::Certain));
}

#[test]
fn the_foreign_keys_in_and_out_and_the_triggers_of_the_table_are_certain() {
    let subject = subject(ConnectionKind::Postgres, "public", "orders");
    let items = merge(items_from_properties(&subject, &properties()));
    let found: Vec<(Direction, Kind, &str, &str, Grade)> = items.iter().map(|item| (item.direction, item.kind, item.schema.as_str(), item.name.as_str(), item.grade)).collect();
    assert_eq!(
        found,
        [
            (Direction::Uses, Kind::ForeignKey, "public", "customers", Grade::Certain),
            (Direction::Uses, Kind::ForeignKey, "public", "regions", Grade::Certain),
            (Direction::UsedBy, Kind::ForeignKey, "public", "items", Grade::Certain),
            (Direction::UsedBy, Kind::Trigger, "public", "orders_audit", Grade::Certain),
        ]
    );
    assert_eq!(items[0].detail, "customer_id \u{2192} customers(id)");
    assert_eq!(items[2].detail, "items(order_id) \u{2192} id");
    assert_eq!(items[3].detail, "AFTER INSERT OR UPDATE");
    assert!(matches!(&items[3].open, Open::Text { text, .. } if text.contains("EXECUTE FUNCTION audit")));
    assert_eq!(items[0].open, Open::Table { schema: "public".into(), name: "customers".into() });
}

#[test]
fn for_a_column_only_the_keys_and_triggers_that_involve_it_are_listed() {
    let mut subject = subject(ConnectionKind::Postgres, "public", "orders");
    subject.column = Some("customer_id".into());
    let items = items_from_properties(&subject, &properties());
    let found: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(found, ["customers"], "the other key, the key into this table on another column and the trigger do not name it");
    subject.column = Some("id".into());
    let items = items_from_properties(&subject, &properties());
    assert_eq!(items.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), ["items"], "orders.id is what items points at");
    subject.column = Some("total".into());
    let items = items_from_properties(&subject, &properties());
    assert_eq!(items.iter().map(|item| (item.kind, item.grade)).collect::<Vec<_>>(), [(Kind::Trigger, Grade::Likely)], "the trigger's text names the column");
}

#[test]
fn the_history_is_possible_and_names_the_table_and_the_column() {
    let mut subject = subject(ConnectionKind::Postgres, "public", "orders");
    let statements = vec![
        HistoryStatement { text: "SELECT id, total\nFROM orders WHERE total > 10".into() },
        HistoryStatement { text: "SELECT * FROM orders_archive".into() },
        HistoryStatement { text: "SELECT email FROM customers".into() },
    ];
    let table = items_from_history(&subject, &statements);
    assert_eq!(table.len(), 1);
    assert_eq!((table[0].kind, table[0].grade, table[0].name.as_str()), (Kind::History, Grade::Possible, "SELECT id, total FROM orders WHERE total > 10"));
    assert_eq!(table[0].open, Open::Text { title: "orders".into(), text: "SELECT id, total\nFROM orders WHERE total > 10".into() });
    subject.column = Some("email".into());
    assert!(items_from_history(&subject, &statements).is_empty(), "a statement on customers does not name orders");
    subject.column = Some("total".into());
    assert_eq!(items_from_history(&subject, &statements).len(), 1);
    // A long statement is cut for the row, not for what opens.
    let long = HistoryStatement { text: format!("SELECT orders.{}", "x".repeat(200)) };
    subject.column = None;
    let items = items_from_history(&subject, std::slice::from_ref(&long));
    assert!(items[0].name.ends_with('\u{2026}') && items[0].name.chars().count() == 91 && matches!(&items[0].open, Open::Text { text, .. } if *text == long.text));
}

#[test]
fn the_same_object_found_twice_keeps_its_surest_grade_and_the_list_is_in_the_order_the_dialog_shows() {
    let item = |direction, kind, grade, name: &str| Item { direction, kind, grade, schema: "s".into(), name: name.into(), detail: String::new(), open: Open::Nothing };
    let merged = merge([
        item(Direction::Related, Kind::Column, Grade::Possible, "z"),
        item(Direction::UsedBy, Kind::View, Grade::Possible, "v"),
        item(Direction::UsedBy, Kind::View, Grade::Certain, "v"),
        item(Direction::Uses, Kind::Table, Grade::Likely, "t"),
        item(Direction::UsedBy, Kind::Routine, Grade::Likely, "r"),
    ]);
    assert_eq!(merged.iter().map(|item| (item.direction, item.name.as_str(), item.grade)).collect::<Vec<_>>(), [
        (Direction::Uses, "t", Grade::Likely),
        (Direction::UsedBy, "v", Grade::Certain),
        (Direction::UsedBy, "r", Grade::Likely),
        (Direction::Related, "z", Grade::Possible),
    ]);
}

fn sql_of(subject: &Subject) -> String {
    queries(subject).iter().map(|query| query.sql.as_str()).collect::<Vec<_>>().join("\n")
}

#[test]
fn every_sql_dialect_reads_its_own_dependency_catalog() {
    let pg = sql_of(&subject(ConnectionKind::Postgres, "public", "orders"));
    assert!(pg.contains("pg_depend") && pg.contains("pg_rewrite") && pg.contains("to_regclass('\"public\".\"orders\"')") && pg.contains("pg_get_functiondef"), "{pg}");
    let my = sql_of(&subject(ConnectionKind::Mysql, "shop", "orders"));
    assert!(my.contains("VIEW_TABLE_USAGE") && my.contains("information_schema.TRIGGERS") && my.contains("ROUTINES") && my.contains("TABLE_SCHEMA = 'shop'"), "{my}");
    let ms = sql_of(&subject(ConnectionKind::Mssql, "dbo", "orders"));
    assert!(ms.contains("sys.sql_expression_dependencies") && ms.contains("OBJECT_ID(N'[dbo].[orders]')") && ms.contains("sys.triggers"), "{ms}");
    let oracle = sql_of(&subject(ConnectionKind::Oracle, "APP", "ORDERS"));
    assert!(oracle.contains("all_dependencies") && oracle.contains("referenced_owner = 'APP'") && oracle.contains("all_triggers"), "{oracle}");
    let db2 = sql_of(&subject(ConnectionKind::Db2, "APP", "ORDERS"));
    assert!(db2.contains("syscat.tabdep") && db2.contains("bschema = 'APP'") && db2.contains("syscat.routinedep") && db2.contains("syscat.triggers") && db2.contains("FETCH FIRST"), "{db2}");
    // Firebird names no schema: the place is empty, the names come from `RDB$DEPENDENCIES` and `RDB$TRIGGERS`, trimmed.
    let firebird = sql_of(&subject(ConnectionKind::Firebird, "", "ORDERS"));
    assert!(firebird.contains("RDB$DEPENDENCIES") && firebird.contains("RDB$DEPENDED_ON_NAME = 'ORDERS'") && firebird.contains("RDB$TRIGGERS") && firebird.contains("TRIM(") && firebird.contains("FETCH FIRST"), "{firebird}");
    // Trino has no dependency catalog: the views of the catalog are searched as text.
    let trino = sql_of(&subject(ConnectionKind::Trino, "sales", "orders"));
    assert!(trino.contains("information_schema.views") && trino.contains("lower(view_definition) LIKE lower('%orders%')") && trino.contains("table_schema = 'sales'"), "{trino}");
    let sqlite = sql_of(&subject(ConnectionKind::Sqlite, "main", "orders"));
    assert!(sqlite.contains("sqlite_master") && sqlite.contains("tbl_name = 'orders'"), "{sqlite}");
    let duck = sql_of(&subject(ConnectionKind::Duckdb, "main", "orders"));
    assert!(duck.contains("duckdb_views()"), "{duck}");
    let ch = sql_of(&subject(ConnectionKind::Clickhouse, "logs", "events"));
    assert!(ch.contains("system.tables") && ch.contains("dependencies_table") && ch.contains("positionCaseInsensitive"), "{ch}");
    for kind in [ConnectionKind::Mongodb, ConnectionKind::Redis] {
        assert!(queries(&subject(kind, "x", "y")).is_empty(), "{kind:?}");
    }
}

#[test]
fn a_view_also_asks_what_it_uses_and_a_name_with_a_quote_stays_inside_its_literal() {
    for kind in [ConnectionKind::Postgres, ConnectionKind::Mysql, ConnectionKind::Mariadb, ConnectionKind::Sqlite, ConnectionKind::Duckdb, ConnectionKind::Clickhouse, ConnectionKind::Mssql, ConnectionKind::Oracle, ConnectionKind::Db2, ConnectionKind::Firebird, ConnectionKind::Trino] {
        let table = Subject { is_view: false, ..subject(kind, "s", "o'k") };
        let view = Subject { is_view: true, ..table.clone() };
        let (table_sql, view_sql) = (sql_of(&table), sql_of(&view));
        assert!(!table_sql.contains("'uses'"), "{kind:?}: a table's own uses are its foreign keys, which the description has");
        assert!(view_sql.contains("'uses'"), "{kind:?}");
        assert!(view_sql.contains("o''k") && !view_sql.contains("= 'o'k'"), "{kind:?}: {view_sql}");
    }
}

#[test]
fn a_column_adds_the_columns_of_the_same_name_as_a_read_that_may_fail_and_the_catalog_views_some_servers_lack_are_optional() {
    for kind in [ConnectionKind::Postgres, ConnectionKind::Mysql, ConnectionKind::Sqlite, ConnectionKind::Duckdb, ConnectionKind::Clickhouse, ConnectionKind::Mssql, ConnectionKind::Oracle, ConnectionKind::Db2, ConnectionKind::Firebird, ConnectionKind::Trino] {
        let with_column = Subject { column: Some("total".into()), ..subject(kind, "s", "orders") };
        let all = queries(&with_column);
        let last = all.last().unwrap();
        assert_eq!(last.gap, Some(Gap::SameName), "{kind:?}");
        assert!(last.sql.contains("'related'") && last.sql.contains("'total'"), "{kind:?}: {}", last.sql);
        assert!(!queries(&subject(kind, "s", "orders")).iter().any(|query| query.sql.contains("'related'")), "{kind:?}: no column, no same-name read");
    }
    let mysql = queries(&subject(ConnectionKind::Mysql, "shop", "orders"));
    assert_eq!(mysql[0].gap, Some(Gap::CatalogViews));
    assert!(mysql[0].sql.contains("VIEW_TABLE_USAGE") && mysql.iter().skip(1).all(|query| query.gap.is_none()), "the text search always runs");
    // PostgreSQL's views are found by the attribute a view reads, and a routine must name the column too.
    let pg = sql_of(&Subject { column: Some("total".into()), ..subject(ConnectionKind::Postgres, "public", "orders") });
    assert!(pg.contains("d.refobjsubid = (SELECT a.attnum") && pg.contains("prosrc ILIKE '%total%'"), "{pg}");
    let mssql = sql_of(&Subject { column: Some("total".into()), ..subject(ConnectionKind::Mssql, "dbo", "orders") });
    assert!(mssql.contains("referenced_minor_id IN (0, COLUMNPROPERTY(OBJECT_ID(N'[dbo].[orders]'), 'total', 'ColumnId'))"), "{mssql}");
}

/// The statements of SQLite run on a real database (rusqlite, in memory): the rows they answer become the items.
#[test]
fn sqlite_finds_the_views_and_triggers_that_name_a_table_and_the_tables_a_view_reads() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT, total REAL);
         CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), total REAL);
         CREATE TABLE orders_archive(id INTEGER, total REAL);
         CREATE TABLE log(msg TEXT);
         CREATE VIEW v_big AS SELECT o.id, c.name, o.total FROM orders o JOIN customers c ON c.id = o.customer_id;
         CREATE VIEW v_archive AS SELECT id FROM orders_archive;
         CREATE VIEW v_stacked AS SELECT id FROM v_big;
         CREATE TRIGGER orders_log AFTER INSERT ON orders BEGIN INSERT INTO log VALUES ('new order'); END;
         CREATE TRIGGER customers_log AFTER INSERT ON customers BEGIN INSERT INTO log SELECT 'customer, first order ' || id FROM orders; END;",
    )
    .unwrap();
    let run = |subject: &Subject| -> Vec<Item> {
        let mut rows = Vec::new();
        for query in queries(subject) {
            let mut statement = db.prepare(&query.sql).unwrap_or_else(|error| panic!("{error}: {}", query.sql));
            let found = statement.query_map([], |row| (0..6).map(|at| row.get::<_, Option<String>>(at)).collect::<Result<Vec<_>, _>>()).unwrap();
            rows.extend(found.map(Result::unwrap));
        }
        merge(items_from_rows(subject, &rows))
    };
    let summary = |items: &[Item]| items.iter().map(|item| (item.direction, item.kind, item.name.clone(), item.grade)).collect::<Vec<_>>();

    // Who uses `orders`: its own trigger (certain), the view over it (it names it as a bare word: possible), and the trigger of customers that reads it.
    let orders = run(&subject(ConnectionKind::Sqlite, "main", "orders"));
    assert_eq!(
        summary(&orders),
        [
            (Direction::UsedBy, Kind::Trigger, "orders_log".into(), Grade::Certain),
            (Direction::UsedBy, Kind::View, "v_big".into(), Grade::Possible),
            (Direction::UsedBy, Kind::Trigger, "customers_log".into(), Grade::Possible),
        ]
    );
    // `orders_archive` is another name: its view is not the view of `orders`.
    assert!(!orders.iter().any(|item| item.name == "v_archive"));

    // What a view reads.
    let uses = run(&Subject { is_view: true, ..subject(ConnectionKind::Sqlite, "main", "v_big") });
    let reads: Vec<(Direction, &str)> = uses.iter().map(|item| (item.direction, item.name.as_str())).collect();
    assert_eq!(reads, [(Direction::Uses, "customers"), (Direction::Uses, "orders"), (Direction::UsedBy, "v_stacked")], "what it reads, and the view that reads it");
    let stacked = run(&Subject { is_view: true, ..subject(ConnectionKind::Sqlite, "main", "v_stacked") });
    assert_eq!(stacked.iter().map(|item| (item.kind, item.name.as_str())).collect::<Vec<_>>(), [(Kind::View, "v_big")]);

    // A column: the view that names it, and the columns called the same elsewhere.
    let total = run(&Subject { column: Some("total".into()), ..subject(ConnectionKind::Sqlite, "main", "orders") });
    let names: Vec<(Direction, &str)> = total.iter().map(|item| (item.direction, item.name.as_str())).collect();
    assert_eq!(names, [(Direction::UsedBy, "v_big"), (Direction::Related, "customers"), (Direction::Related, "orders_archive")], "{total:?}");
    let id = run(&Subject { column: Some("id".into()), ..subject(ConnectionKind::Sqlite, "main", "orders") });
    assert!(id.iter().any(|item| item.direction == Direction::Related && item.name == "customers"));
}

/// Prints the statements of a scenario (`cargo test -- --ignored --nocapture print_queries`), to run them by hand on a live server.
#[test]
#[ignore]
fn print_queries() {
    let places = [
        (ConnectionKind::Postgres, "public"),
        (ConnectionKind::Mysql, "shop"),
        (ConnectionKind::Mariadb, "shop"),
        (ConnectionKind::Clickhouse, "shop"),
        (ConnectionKind::Mssql, "dbo"),
        (ConnectionKind::Oracle, "SHOP"),
        (ConnectionKind::Db2, "SHOP"),
        (ConnectionKind::Firebird, ""),
        (ConnectionKind::Trino, "sales"),
        (ConnectionKind::Duckdb, "main"),
        (ConnectionKind::Sqlite, "main"),
    ];
    for (kind, place) in places {
        for (is_view, name, column) in [(false, "orders", None), (true, "v_big", None), (false, "orders", Some("total"))] {
            let subject = Subject { kind, place: place.into(), name: name.into(), is_view, column: column.map(str::to_owned) };
            for query in queries(&subject) {
                println!("QUERY\t{kind:?}\t{name}\t{column:?}\t{:?}\t{}", query.gap, query.sql);
            }
        }
    }
}

/// `object_dependencies` of the MCP server (`engine_agent::dependencies`) runs these same statements, written again because this module is
/// built on the app's own connection kinds and SQL dialect: the two lists are compared here, per dialect, for a table, a view and a column,
/// so that a change to one fails until the other follows.
#[test]
fn the_statements_are_the_ones_the_agent_tool_runs() {
    use engine_agent::dependencies as agent;
    let kinds = [
        ConnectionKind::Postgres,
        ConnectionKind::Mysql,
        ConnectionKind::Mariadb,
        ConnectionKind::Sqlite,
        ConnectionKind::Duckdb,
        ConnectionKind::Clickhouse,
        ConnectionKind::Mssql,
        ConnectionKind::Oracle,
        ConnectionKind::Db2,
        ConnectionKind::Firebird,
        ConnectionKind::Trino,
    ];
    for kind in kinds {
        let agent_kind = engine_agent::ConnectionKind::from_driver_id(kind.driver_id()).expect("the agent has every SQL kind");
        for (is_view, column) in [(false, None), (true, None), (false, Some("total")), (true, Some("total"))] {
            for (place, name) in [("shop", "orders"), ("cửa hàng", "Đặng")] {
            let ours = Subject { kind, place: place.into(), name: name.into(), is_view, column: column.map(str::to_owned) };
            let theirs = agent::Subject { kind: agent_kind, place: place.into(), name: name.into(), is_view, column: column.map(str::to_owned) };
            let ours: Vec<(String, Option<String>)> = queries(&ours).into_iter().map(|query| (query.sql, query.gap.map(|gap| format!("{gap:?}")))).collect();
            let theirs: Vec<(String, Option<String>)> = agent::queries(&theirs).unwrap().into_iter().map(|query| (query.sql, query.gap.map(|gap| format!("{gap:?}")))).collect();
            assert_eq!(ours, theirs, "{kind:?} view={is_view} column={column:?} {name}");
            if kind == ConnectionKind::Mssql && name == "Đặng" && column.is_some() {
                let all: String = ours.iter().map(|(sql, _)| sql.as_str()).collect();
                assert!(all.contains("TABLE_NAME = N'Đặng'") && all.contains("TABLE_SCHEMA = N'cửa hàng'") && !all.contains("= 'Đ") && !all.contains("NN'"), "{all}");
            }
            }
        }
    }
}
