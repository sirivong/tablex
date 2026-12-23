//! Live tests against real servers through the real driver dylibs: the keys `describe_object` reports are followed with the filter
//! `fk_nav` writes, and the target holds exactly the rows they say. `#[ignore]`d: each needs its own test server and builds the
//! driver in release mode (into `rust-engine/target/release`).
//!
//! ```text
//! TABLEX_TEST_PG_URI=postgres://tablex:tablex@127.0.0.1:55432/tablex \
//! TABLEX_TEST_MYSQL_URI=mysql://tablex:tablex@127.0.0.1:53306/tablex \
//! TABLEX_TEST_MARIADB_URI=mariadb://tablex:tablex@127.0.0.1:53307/tablex \
//!   cargo test -p tablex-gpui --bin tablex-gpui fk_nav::live -- --ignored --nocapture --test-threads=1
//! ```

// The tests sit in their own module (the scan that keeps driver sessions behind the connector skips what follows this line).
#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::app::accounts::DriverCatalog;
    use crate::app::find_data::run::{DriverFinder, FindSession};
    use crate::app::results::related_rows::{count_sql, run_counts, CountFail, SessionKey, SessionSlot, COUNT_CAP};
    use crate::app::structure_edit::apply::ApplyControl;
    use crate::sql_ddl::compare::qualifier_of;
    use crate::sql_ddl::live::dylib;
    use crate::sql_filter::sql_string_literal;
    use crate::sql_table::base_select;
    use engine_driver_conformance::fixtures::MysqlFixture;
    use engine_driver_conformance::harness::{Conn, Ctx, Failure};
    use engine_driver_conformance::SqlFixture;

    fn exec(conn: &mut Conn<'_>, statements: &[String]) {
        for sql in statements {
            conn.exec(sql).unwrap_or_else(|failure| match failure {
                Failure::Fail(message) | Failure::Skip(message) => panic!("`{sql}`: {message}"),
            });
        }
    }

    fn follows(fixture: &dyn SqlFixture, uri: &str, dylib: std::path::PathBuf, kind: ConnectionKind) {
        let ctx = Ctx::load(&dylib, uri, fixture).expect("load the driver");
        let guard = ctx.scratch(false).expect("scratch");
        let mut conn = ctx.connect().expect("connect");
        let name = guard.scratch.name.clone();
        let postgres = kind == ConnectionKind::Postgres;
        let database = if postgres { guard.scratch.database.clone() } else { name.clone() };
        let other = format!("{name}_x");
        let dialect = SqlDialect::for_kind(kind);
        let text = |value: &str| sql_string_literal(dialect, value);
        let t = |table: &str| guard.table(table);
        let tricky = "it's a\\b";
        exec(
            &mut conn,
            &[
                if postgres { format!("CREATE SCHEMA {other}") } else { format!("CREATE DATABASE {other}") },
                format!("CREATE TABLE {other}.xcust (id bigint PRIMARY KEY)"),
                format!("INSERT INTO {other}.xcust VALUES (7)"),
                format!("CREATE TABLE {} (id bigint PRIMARY KEY, name varchar(50))", t("customers")),
                format!("INSERT INTO {} VALUES (1, 'a'), (2, 'b')", t("customers")),
                format!(
                    "CREATE TABLE {} (id bigint PRIMARY KEY, customer_id bigint, x_id bigint, CONSTRAINT fk_orders_customer FOREIGN KEY (customer_id) REFERENCES {} (id), CONSTRAINT fk_orders_x FOREIGN KEY (x_id) REFERENCES {other}.xcust (id))",
                    t("orders"),
                    t("customers")
                ),
                format!("INSERT INTO {} VALUES (10, 1, 7), (11, 1, NULL), (12, 2, NULL)", t("orders")),
                format!(
                    "CREATE TABLE {} (order_id bigint, line_no integer, PRIMARY KEY (order_id, line_no), CONSTRAINT fk_lines_order FOREIGN KEY (order_id) REFERENCES {} (id))",
                    t("order_lines"),
                    t("orders")
                ),
                format!("INSERT INTO {} VALUES (10, 1), (10, 2), (11, 1)", t("order_lines")),
                format!(
                    "CREATE TABLE {} (order_id bigint, line_no integer, note varchar(20), CONSTRAINT fk_ship_line FOREIGN KEY (order_id, line_no) REFERENCES {} (order_id, line_no))",
                    t("shipments"),
                    t("order_lines")
                ),
                format!("INSERT INTO {} VALUES (10, 1, 'x'), (10, 2, 'y'), (10, 2, 'z')", t("shipments")),
                format!("CREATE TABLE {} (code varchar(20) PRIMARY KEY)", t("tags")),
                format!("INSERT INTO {} VALUES ({}), ('plain')", t("tags"), text(tricky)),
                format!("CREATE TABLE {} (tag varchar(20), CONSTRAINT fk_tagged_tag FOREIGN KEY (tag) REFERENCES {} (code))", t("tagged"), t("tags")),
                format!("INSERT INTO {} VALUES ({}), ({}), ('plain')", t("tagged"), text(tricky), text(tricky)),
            ],
        );
        let session = ctx.handle.connect(&serde_json::json!({ "uri": ctx.uri }).to_string()).expect("a session for describe");
        let from = Namespace { connection: "live".into(), database: database.clone(), schema: name.clone() };
        let mut follow = |table: &str, direction: Direction, column: &str, values: &[(&str, &str)]| -> (Namespace, String, i64) {
            let request = serde_json::json!({ "database": database, "schema": name, "object": table });
            let described = session.describe_object(&request).unwrap_or_else(|error| panic!("describe {table}: {error:?}"));
            let props: TableProperties = serde_json::from_value(described).expect("the properties");
            let keys: Vec<&TableForeignKey> = links(&props, direction, column).collect();
            assert_eq!(keys.len(), 1, "{table}.{column} {direction:?}: {keys:?}");
            let (target_name, pairs) = target(direction, keys[0]);
            let (qualifier, target_table) = split_qualified(target_name);
            let parts: Vec<Part> = pairs
                .iter()
                .map(|(there, here)| Part {
                    column: (*there).to_owned(),
                    data_type: props.columns.iter().find(|column| column.name == *here).expect("a column").data_type.clone(),
                    value: values.iter().find(|(column, _)| column == here).map(|(_, value)| (*value).to_owned()),
                })
                .collect();
            let filter = jump_filter(dialect, BinaryLiteral::for_kind(kind), &parts).unwrap_or_else(|error| panic!("{table}.{column}: {error:?}"));
            let namespace = target_namespace(&from, Some(kind), qualifier);
            let select = format!("{} WHERE {filter}", base_select(dialect, Some(&namespace.schema), target_table).expect("a table name"));
            eprintln!("{table}.{column} {direction:?}: {select}");
            let count = conn.rows(&format!("SELECT count(*) FROM ({select}) AS followed")).expect("the count")[0][0].parse().expect("a number");
            (namespace, target_table.to_owned(), count)
        };
        let (ns, table, rows) = follow("orders", Direction::Referenced, "customer_id", &[("customer_id", "1")]);
        assert_eq!((ns.schema.as_str(), table.as_str(), rows), (guard.scratch.name.as_str(), "customers", 1), "the referenced row");
        let (_, table, rows) = follow("customers", Direction::Referencing, "id", &[("id", "1")]);
        assert_eq!((table.as_str(), rows), ("orders", 2), "the referencing rows");
        let (_, table, rows) = follow("shipments", Direction::Referenced, "order_id", &[("order_id", "10"), ("line_no", "2")]);
        assert_eq!((table.as_str(), rows), ("order_lines", 1), "a composite key, referenced");
        let (_, table, rows) = follow("order_lines", Direction::Referencing, "line_no", &[("order_id", "10"), ("line_no", "2")]);
        assert_eq!((table.as_str(), rows), ("shipments", 2), "a composite key, referencing");
        let (ns, table, rows) = follow("orders", Direction::Referenced, "x_id", &[("x_id", "7")]);
        assert_eq!((ns.schema.as_str(), table.as_str(), rows), (other.as_str(), "xcust", 1), "another schema (database)");
        let (_, table, rows) = follow("tagged", Direction::Referenced, "tag", &[("tag", tricky)]);
        assert_eq!((table.as_str(), rows), ("tags", 1), "a text key with a quote and a backslash");
        let (_, table, rows) = follow("tags", Direction::Referencing, "code", &[("code", tricky)]);
        assert_eq!((table.as_str(), rows), ("tagged", 2));
        counts(&ctx, &mut conn, &guard.table("order_lines"), kind, &from);
        // A key to the table itself is among its own keys everywhere, and MySQL leaves it out of `references` (the section adds it).
        exec(
            &mut conn,
            &[
                format!("CREATE TABLE {} (id bigint PRIMARY KEY, boss_id bigint, CONSTRAINT fk_staff_boss FOREIGN KEY (boss_id) REFERENCES {} (id))", t("staff"), t("staff")),
                format!("INSERT INTO {} VALUES (1, NULL), (2, 1), (3, 1)", t("staff")),
            ],
        );
        let described = session.describe_object(&serde_json::json!({ "database": database, "schema": name, "object": "staff" })).expect("describe staff");
        let props: TableProperties = serde_json::from_value(described).expect("the properties");
        assert_eq!((props.foreign_keys.as_ref().map(Vec::len), props.references.as_ref().map(Vec::len)), (Some(1), Some(usize::from(postgres))), "{kind:?}");
        let (target_name, _) = target(Direction::Referencing, &props.foreign_keys.as_ref().expect("its keys")[0]);
        assert_eq!(split_qualified(target_name).1, "staff");
        // The key that crosses schemas goes before the schema does.
        exec(
            &mut conn,
            &[
                format!("ALTER TABLE {} DROP {} fk_orders_x", t("orders"), if postgres { "CONSTRAINT" } else { "FOREIGN KEY" }),
                if postgres { format!("DROP SCHEMA {other} CASCADE") } else { format!("DROP DATABASE {other}") },
            ],
        );
    }

    /// "Related rows": its count statements, sent the way a tab sends them (a counting session as Find Data opens one), answer the
    /// same rows the filters find, stop one past the cap, and a statement the server refuses is its own line.
    fn counts(ctx: &Ctx<'_>, conn: &mut Conn<'_>, lines: &str, kind: ConnectionKind, from: &Namespace) {
        let many: Vec<String> = (1..=1500).map(|line| format!("(12, {line})")).collect();
        exec(conn, &[format!("INSERT INTO {lines} VALUES {}", many.join(", "))]);
        let qualifier = qualifier_of(kind, &from.database, &from.schema);
        let part = |column: &str, data_type: &str, value: &str| Part { column: column.into(), data_type: data_type.into(), value: Some(value.to_owned()) };
        let count = |table: &str, parts: &[Part]| count_sql(kind, qualifier.as_deref(), table, parts).expect("a count");
        let statements = vec![
            count("orders", &[part("customer_id", "bigint", "1")]),
            count("shipments", &[part("order_id", "bigint", "10"), part("line_no", "integer", "2")]),
            count("tagged", &[part("tag", "varchar(20)", "it's a\\b")]),
            count("order_lines", &[part("order_id", "bigint", "12")]),
            count("order_lines", &[part("order_id", "bigint", "999")]),
            count("absent", &[part("id", "bigint", "1")]),
        ];
        let open = || {
            let session = ctx.handle.connect(&serde_json::json!({ "uri": ctx.uri }).to_string()).expect("a session of its own");
            let finder = DriverFinder::from_catalog(DriverCatalog::of_session_on(session, std::sync::Arc::clone(&ctx.handle)), from.clone(), kind)?;
            Ok(Box::new(finder) as Box<dyn FindSession>)
        };
        let answers = std::cell::RefCell::new(Vec::new());
        let key = SessionKey { connection: "live".into(), generation: 1, database: from.database.clone() };
        run_counts(&SessionSlot::default(), key, open, statements, &ApplyControl::default(), &|sql, answer| {
            eprintln!("{sql} -> {answer:?}");
            answers.borrow_mut().push(answer);
            true
        });
        let answers = answers.into_inner();
        assert_eq!(answers[..5], [Ok(2), Ok(2), Ok(2), Ok(COUNT_CAP + 1), Ok(0)]);
        assert!(matches!(&answers[5], Err(CountFail::Failed(message)) if message.contains("absent")), "{:?}", answers[5]);
    }

    fn uri(var: &str) -> Option<String> {
        let value = std::env::var(var).ok();
        if value.is_none() {
            eprintln!("skipped: {var} is not set");
        }
        value
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_PG_URI"]
    fn postgres_follows_its_keys() {
        let Some(uri) = uri("TABLEX_TEST_PG_URI") else { return };
        follows(&engine_driver_conformance::fixtures::PostgresFixture, &uri, dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]), ConnectionKind::Postgres);
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MYSQL_URI"]
    fn mysql_follows_its_keys() {
        let Some(uri) = uri("TABLEX_TEST_MYSQL_URI") else { return };
        follows(&MysqlFixture::MYSQL, &uri, dylib("dbengine-mysql", "dbengine_mysql", &["abi-v2"]), ConnectionKind::Mysql);
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MARIADB_URI"]
    fn mariadb_follows_its_keys() {
        let Some(uri) = uri("TABLEX_TEST_MARIADB_URI") else { return };
        follows(&MysqlFixture::MARIADB, &uri, dylib("dbengine-mariadb", "dbengine_mariadb", &["abi-v2"]), ConnectionKind::Mariadb);
    }
}
