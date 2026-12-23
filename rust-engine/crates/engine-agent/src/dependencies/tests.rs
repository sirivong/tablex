use super::*;
use engine_driver_api::sql::{TableColumn, TableTrigger};
use serde_json::json;

fn subject(kind: ConnectionKind, place: &str, name: &str) -> Subject {
    Subject { kind, place: place.into(), name: name.into(), is_view: false, column: None }
}

fn row(direction: &str, kind: &str, schema: &str, name: &str, how: &str, text: &str) -> Vec<String> {
    [direction, kind, schema, name, how, text].iter().map(|part| (*part).to_owned()).collect()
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
    let subject = subject(ConnectionKind::PostgreSql, "public", "orders");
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
}

#[test]
fn a_function_body_that_ends_with_the_name_before_its_dollar_quote_names_it() {
    let definition = "CREATE OR REPLACE FUNCTION public.g() RETURNS bigint LANGUAGE sql AS $function$SELECT count(*) FROM orders$function$";
    let rows = vec![row("used_by", "routine", "public", "g()", "text", definition)];
    let items = items_from_rows(&subject(ConnectionKind::PostgreSql, "public", "orders"), &rows);
    assert_eq!(items.iter().map(|item| (item.name.as_str(), item.grade)).collect::<Vec<_>>(), [("g()", Grade::Possible)]);
    // Other engines keep `$` in names: Oracle's V$SESSION is one word.
    let oracle = vec![row("used_by", "routine", "APP", "P", "text", "SELECT * FROM v$session$x")];
    assert!(items_from_rows(&subject(ConnectionKind::Oracle, "APP", "v$session"), &oracle).is_empty());
    assert_eq!(blank_dollar_quotes(ConnectionKind::PostgreSql, "a $$b$$ c $1 d"), "a   b   c $1 d");
}

#[test]
fn what_a_view_uses_is_graded_by_the_name_of_what_it_reads_in_its_own_definition() {
    let subject = Subject { is_view: true, ..subject(ConnectionKind::MariaDb, "shop", "v_totals") };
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
    let subject = Subject { column: Some("total".into()), ..subject(ConnectionKind::MySql, "shop", "orders") };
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
}

#[test]
fn a_view_and_a_materialized_view_found_twice_are_one_item_and_the_more_specific_kind_wins() {
    let item = |kind, grade| Item { direction: Direction::UsedBy, kind, grade, schema: "shop".into(), name: "mv_daily".into(), detail: String::new() };
    let merged = merge([item(Kind::View, Grade::Certain), item(Kind::MaterializedView, Grade::Possible)]);
    assert_eq!(merged.iter().map(|item| (item.kind, item.grade)).collect::<Vec<_>>(), [(Kind::MaterializedView, Grade::Certain)]);
}

#[test]
fn a_trigger_found_in_the_description_and_in_the_catalog_is_one_item_with_the_description_s_detail() {
    let trigger = |detail: &str| Item { direction: Direction::UsedBy, kind: Kind::Trigger, grade: Grade::Certain, schema: "public".into(), name: "orders_audit".into(), detail: detail.into() };
    let merged = merge([trigger(""), trigger("AFTER INSERT")]);
    assert_eq!(merged, [trigger("AFTER INSERT")]);
    // Two foreign keys to the same table stay two.
    let key = |detail: &str| Item { direction: Direction::Uses, kind: Kind::ForeignKey, grade: Grade::Certain, schema: "public".into(), name: "customers".into(), detail: detail.into() };
    assert_eq!(merge([key("a \u{2192} customers(id)"), key("b \u{2192} customers(id)")]).len(), 2);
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
        vec!["used_by".to_owned()],
        row("sideways", "view", "main", "v", "catalog", ""),
        row("used_by", "gizmo", "main", "v", "catalog", ""),
        row("used_by", "view", "main", "", "catalog", ""),
        row("used_by", "view", "main", "v", "guess", ""),
        row("used_by", "view", "NULL", "ok", "catalog", "NULL"),
    ];
    let items = items_from_rows(&subject, &rows);
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!((items[0].name.as_str(), items[0].schema.as_str(), items[0].grade), ("ok", "", Grade::Certain));
}

#[test]
fn the_foreign_keys_in_and_out_and_the_triggers_of_the_table_are_certain() {
    let subject = subject(ConnectionKind::PostgreSql, "public", "orders");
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
}

#[test]
fn for_a_column_only_the_keys_and_triggers_that_involve_it_are_listed() {
    let mut subject = subject(ConnectionKind::PostgreSql, "public", "orders");
    subject.column = Some("customer_id".into());
    let items = items_from_properties(&subject, &properties());
    assert_eq!(items.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), ["customers"], "the other key, the key into this table on another column and the trigger do not name it");
    subject.column = Some("id".into());
    let items = items_from_properties(&subject, &properties());
    assert_eq!(items.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), ["items"], "orders.id is what items points at");
    subject.column = Some("total".into());
    let items = items_from_properties(&subject, &properties());
    assert_eq!(items.iter().map(|item| (item.kind, item.grade)).collect::<Vec<_>>(), [(Kind::Trigger, Grade::Likely)], "the trigger's text names the column");
}

#[test]
fn the_same_object_found_twice_keeps_its_surest_grade_and_the_list_is_in_the_order_the_app_shows() {
    let item = |direction, kind, grade, name: &str| Item { direction, kind, grade, schema: "s".into(), name: name.into(), detail: String::new() };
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
    queries(subject).unwrap().iter().map(|query| query.sql.as_str()).collect::<Vec<_>>().join("\n")
}

#[test]
fn every_sql_dialect_reads_its_own_dependency_catalog() {
    let pg = sql_of(&subject(ConnectionKind::PostgreSql, "public", "orders"));
    assert!(pg.contains("pg_depend") && pg.contains("pg_rewrite") && pg.contains("to_regclass('\"public\".\"orders\"')") && pg.contains("pg_get_functiondef"), "{pg}");
    let my = sql_of(&subject(ConnectionKind::MySql, "shop", "orders"));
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
    let duck = sql_of(&subject(ConnectionKind::DuckDb, "main", "orders"));
    assert!(duck.contains("duckdb_views()"), "{duck}");
    let ch = sql_of(&subject(ConnectionKind::ClickHouse, "logs", "events"));
    assert!(ch.contains("system.tables") && ch.contains("dependencies_table") && ch.contains("positionCaseInsensitive"), "{ch}");
    for kind in [ConnectionKind::MongoDb, ConnectionKind::Redis, ConnectionKind::Cassandra, ConnectionKind::Elasticsearch, ConnectionKind::Kafka, ConnectionKind::Nats, ConnectionKind::Dynamodb] {
        assert!(queries(&subject(kind, "x", "y")).unwrap().is_empty(), "{kind:?}");
    }
}

#[test]
fn a_view_also_asks_what_it_uses_and_a_name_with_a_quote_is_refused_not_spliced() {
    for kind in ConnectionKind::ALL {
        if matches!(kind, ConnectionKind::MongoDb | ConnectionKind::Redis | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb) {
            continue;
        }
        let table = subject(kind, "s", "orders");
        let view = Subject { is_view: true, ..table.clone() };
        assert!(!sql_of(&table).contains("'uses'"), "{kind:?}: a table's own uses are its foreign keys, which the description has");
        assert!(sql_of(&view).contains("'uses'"), "{kind:?}");
        for bad in ["o'k", "o\\k", "o\nk"] {
            assert!(queries(&Subject { name: bad.into(), ..table.clone() }).is_err(), "{kind:?} {bad:?}");
            assert!(queries(&Subject { place: bad.into(), ..table.clone() }).is_err(), "{kind:?} {bad:?}");
            assert!(queries(&Subject { column: Some(bad.into()), ..table.clone() }).is_err(), "{kind:?} {bad:?}");
        }
    }
}

#[test]
fn a_column_adds_the_columns_of_the_same_name_as_a_read_that_may_fail_and_the_catalog_views_some_servers_lack_are_optional() {
    for kind in [ConnectionKind::PostgreSql, ConnectionKind::MySql, ConnectionKind::Sqlite, ConnectionKind::DuckDb, ConnectionKind::ClickHouse, ConnectionKind::Mssql, ConnectionKind::Oracle, ConnectionKind::Db2, ConnectionKind::Firebird, ConnectionKind::Trino] {
        let with_column = Subject { column: Some("total".into()), ..subject(kind, "s", "orders") };
        let all = queries(&with_column).unwrap();
        let last = all.last().unwrap();
        assert_eq!(last.gap, Some(Gap::SameName), "{kind:?}");
        assert!(last.sql.contains("'related'") && last.sql.contains("'total'"), "{kind:?}: {}", last.sql);
        assert!(!queries(&subject(kind, "s", "orders")).unwrap().iter().any(|query| query.sql.contains("'related'")), "{kind:?}: no column, no same-name read");
    }
    let mysql = queries(&subject(ConnectionKind::MySql, "shop", "orders")).unwrap();
    assert_eq!(mysql[0].gap, Some(Gap::CatalogViews));
    assert!(mysql[0].sql.contains("VIEW_TABLE_USAGE") && mysql.iter().skip(1).all(|query| query.gap.is_none()), "the text search always runs");
    // PostgreSQL's views are found by the attribute a view reads, and a routine must name the column too.
    let pg = sql_of(&Subject { column: Some("total".into()), ..subject(ConnectionKind::PostgreSql, "public", "orders") });
    assert!(pg.contains("d.refobjsubid = (SELECT a.attnum") && pg.contains("prosrc ILIKE '%total%'"), "{pg}");
    let mssql = sql_of(&Subject { column: Some("total".into()), ..subject(ConnectionKind::Mssql, "dbo", "orders") });
    assert!(mssql.contains("referenced_minor_id IN (0, COLUMNPROPERTY(OBJECT_ID(N'[dbo].[orders]'), 'total', 'ColumnId'))"), "{mssql}");
}

#[test]
fn a_view_is_found_by_the_collection_it_reads_and_by_the_lookups_of_its_pipeline() {
    let collections = vec![
        json!({"name": "orders", "type": "collection", "options": {}}),
        json!({"name": "customers", "type": "collection", "options": {}}),
        json!({"name": "open_orders", "type": "view", "options": {"viewOn": "orders", "pipeline": [
            {"$match": {"open": true}},
            {"$lookup": {"from": "customers", "localField": "customer", "foreignField": "_id", "as": "c"}},
        ]}}),
        json!({"name": "everything", "type": "view", "options": {"viewOn": "open_orders", "pipeline": [
            {"$unionWith": {"coll": "orders", "pipeline": [{"$lookup": {"from": "archive", "as": "a", "pipeline": []}}]}},
            {"$facet": {"x": [{"$graphLookup": {"from": "customers", "startWith": "$a", "connectFromField": "a", "connectToField": "b", "as": "g"}}]}},
        ]}}),
        json!({"name": "unrelated", "type": "view", "options": {"viewOn": "customers", "pipeline": []}}),
    ];
    let used_by = |name: &str| -> Vec<(String, String, Grade)> {
        merge(mongo_items("shop", name, &collections)).into_iter().filter(|item| item.direction == Direction::UsedBy).map(|item| (item.name, item.detail, item.grade)).collect()
    };
    assert_eq!(used_by("orders"), [("everything".into(), "in its pipeline".into(), Grade::Certain), ("open_orders".into(), "view on".into(), Grade::Certain)]);
    assert_eq!(used_by("customers").iter().map(|item| item.0.as_str()).collect::<Vec<_>>(), ["everything", "open_orders", "unrelated"]);
    assert_eq!(used_by("open_orders"), [("everything".into(), "view on".into(), Grade::Certain)]);
    assert!(used_by("archive").iter().any(|item| item.0 == "everything"), "a lookup inside an $unionWith pipeline");
    let uses: Vec<(String, Kind)> = merge(mongo_items("shop", "everything", &collections)).into_iter().filter(|item| item.direction == Direction::Uses).map(|item| (item.name, item.kind)).collect();
    assert_eq!(
        uses,
        [
            ("open_orders".to_owned(), Kind::View),
            ("archive".to_owned(), Kind::Collection),
            ("customers".to_owned(), Kind::Collection),
            ("orders".to_owned(), Kind::Collection),
        ]
    );
}
