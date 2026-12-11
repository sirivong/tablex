//! Live tests of the DDL the driver prints, for what a database of a real application has and the example
//! database does not (see `live_employee.rs`). The URI is the one of `live.rs` (SYSDBA, a database of its own):
//!
//! ```text
//! TABLEX_TEST_FIREBIRD_URI='firebird://SYSDBA:<password>@127.0.0.1:3050//var/lib/firebird/data/test.fdb' \
//!   cargo test -p dbengine-firebird --test live_ddl -- --ignored --nocapture --test-threads=1
//! ```

mod common;

use common::*;
use engine_driver_conformance::harness::{Conn, Ctx};
use serde_json::json;

/// A table and a domain of the test database, dropped when the guard goes (a unique name each).
struct Objects<'a> {
    ctx: &'a Ctx<'a>,
    table: String,
    domain: String,
}

impl Drop for Objects<'_> {
    fn drop(&mut self) {
        if let Ok(mut conn) = self.ctx.connect() {
            let _ = conn.exec(&format!("DROP TABLE {}", self.table));
            let _ = conn.exec(&format!("DROP DOMAIN {}", self.domain));
        }
    }
}

/// The collation each text column of `table` has, by column, as the server has it (what the DDL must keep).
fn collations(conn: &mut Conn<'_>, table: &str) -> Vec<(String, String)> {
    ok(conn.rows(&format!(
        "SELECT TRIM(rf.RDB$FIELD_NAME), COALESCE((SELECT TRIM(c.RDB$COLLATION_NAME) FROM RDB$COLLATIONS c WHERE c.RDB$CHARACTER_SET_ID = f.RDB$CHARACTER_SET_ID \
         AND c.RDB$COLLATION_ID = COALESCE(rf.RDB$COLLATION_ID, f.RDB$COLLATION_ID)), '-') \
         FROM RDB$RELATION_FIELDS rf JOIN RDB$FIELDS f ON f.RDB$FIELD_NAME = rf.RDB$FIELD_SOURCE WHERE rf.RDB$RELATION_NAME = '{table}' ORDER BY rf.RDB$FIELD_POSITION"
    )))
    .into_iter()
    .map(|row| (row[0].clone(), row[1].clone()))
    .collect()
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn the_ddl_of_a_table_and_a_domain_keeps_their_collations_when_it_runs_again() {
    let ctx = load(&env_uri("TABLEX_TEST_FIREBIRD_URI"));
    let mut conn = ok(ctx.connect());
    let database = database_of(&mut conn);
    let id = ctx.unique().to_uppercase();
    let objects = Objects { ctx: &ctx, table: format!("TX_C_{id}"), domain: format!("TX_CD_{id}") };
    let (table, domain) = (&objects.table, &objects.domain);
    ok(conn.exec(&format!("CREATE DOMAIN {domain} AS VARCHAR(10) CHARACTER SET UTF8 DEFAULT 'a' NOT NULL CHECK (VALUE <> 'z') COLLATE UNICODE_CI")));
    ok(conn.exec(&format!(
        "CREATE TABLE {table} (ID INTEGER NOT NULL PRIMARY KEY, \
         C1 VARCHAR(10) CHARACTER SET UTF8 COLLATE UNICODE_CI, C2 CHAR(5) CHARACTER SET WIN1252 COLLATE PXW_INTL, C3 {domain}, \
         C4 {domain} COLLATE UNICODE, C5 VARCHAR(5) CHARACTER SET UTF8, C6 BLOB SUB_TYPE TEXT CHARACTER SET UTF8 COLLATE UNICODE_CI, \
         C7 VARCHAR(10) CHARACTER SET UTF8 DEFAULT 'q' NOT NULL COLLATE UNICODE_CI, C8 INTEGER, C9 VARCHAR(7) CHARACTER SET UTF8 COLLATE UTF8)"
    )));
    let before = collations(&mut conn, table);
    let defaults_before = defaults(&mut conn, table);
    assert!(before.iter().any(|(column, collation)| column == "C1" && collation == "UNICODE_CI"), "{before:?}");
    assert!(before.iter().any(|(column, collation)| column == "C4" && collation == "UNICODE"), "{before:?}");

    // What the driver prints.
    let ddl = conn.describe(&json!({"database": database, "object": table})).unwrap()["ddl"].as_str().unwrap().to_owned();
    for part in [
        "\"C1\" VARCHAR(10) CHARACTER SET UTF8 COLLATE UNICODE_CI,",
        "\"C2\" CHAR(5) CHARACTER SET WIN1252 COLLATE PXW_INTL,",
        "\"C4\" ",
        "\"C5\" VARCHAR(5) CHARACTER SET UTF8,",
        "\"C7\" VARCHAR(10) CHARACTER SET UTF8 DEFAULT 'q' NOT NULL COLLATE UNICODE_CI,",
        // The character set's own collation is not said.
        "\"C9\" VARCHAR(7) CHARACTER SET UTF8,",
    ] {
        assert!(ddl.contains(part), "{part} in {ddl}");
    }
    assert!(ddl.contains("COLLATE UNICODE,") || ddl.contains("COLLATE UNICODE\n"), "the column's own collation on a domain: {ddl}");
    // The default and the NOT NULL a domain gives are not said again by the column.
    assert!(ddl.contains(&format!("\"C3\" {domain},")), "{ddl}");
    let domain_ddl = conn.describe(&json!({"database": database, "kind": "domain", "name": domain})).unwrap()["source"].as_str().unwrap().to_owned();
    assert!(domain_ddl.ends_with("\nCOLLATE UNICODE_CI;"), "{domain_ddl}");

    // Run again, the table and the domain gone: the collations are as they were.
    ok(conn.exec(&format!("DROP TABLE {table}")));
    ok(conn.exec(&format!("DROP DOMAIN {domain}")));
    ok(conn.exec(&domain_ddl));
    ok(conn.exec(&ddl));
    assert_eq!(collations(&mut conn, table), before);
    assert_eq!(defaults(&mut conn, table), defaults_before, "the default and the NOT NULL of every column, the domain's included");
}

/// The default and the nullability each column has, by column, whatever gave them (its own text or its domain).
fn defaults(conn: &mut Conn<'_>, table: &str) -> Vec<String> {
    ok(conn.rows(&format!(
        "SELECT TRIM(rf.RDB$FIELD_NAME) || ' ' || COALESCE(rf.RDB$NULL_FLAG, f.RDB$NULL_FLAG, 0) || ' ' || COALESCE(TRIM(rf.RDB$DEFAULT_SOURCE), TRIM(f.RDB$DEFAULT_SOURCE), '-') \
         FROM RDB$RELATION_FIELDS rf JOIN RDB$FIELDS f ON f.RDB$FIELD_NAME = rf.RDB$FIELD_SOURCE WHERE rf.RDB$RELATION_NAME = '{table}' ORDER BY rf.RDB$FIELD_POSITION"
    )))
    .into_iter()
    .map(|row| row[0].clone())
    .collect()
}

/// What an identity column and the keys of `table` are, by the names the server cannot be asked to keep (the ones it makes up are
/// all `INTEG_`, `RDB$PRIMARY` and `RDB$`): the identity's kind, start and step, and each key's kind, its index's name and direction.
fn keys_and_identity(conn: &mut Conn<'_>, table: &str) -> Vec<String> {
    let mut shape: Vec<String> = ok(conn.rows(&format!(
        "SELECT TRIM(rf.RDB$FIELD_NAME) || ' type ' || rf.RDB$IDENTITY_TYPE || ' start ' || g.RDB$INITIAL_VALUE || ' step ' || g.RDB$GENERATOR_INCREMENT \
         FROM RDB$RELATION_FIELDS rf JOIN RDB$GENERATORS g ON g.RDB$GENERATOR_NAME = rf.RDB$GENERATOR_NAME \
         WHERE rf.RDB$RELATION_NAME = '{table}' AND rf.RDB$IDENTITY_TYPE IS NOT NULL ORDER BY 1"
    )))
    .into_iter()
    .map(|row| row[0].clone())
    .collect();
    shape.extend(
        ok(conn.rows(&format!(
            "SELECT CASE WHEN rc.RDB$CONSTRAINT_NAME STARTING WITH 'INTEG_' THEN 'unnamed' ELSE TRIM(rc.RDB$CONSTRAINT_NAME) END || ' ' || TRIM(rc.RDB$CONSTRAINT_TYPE) || ' index ' || \
             CASE WHEN rc.RDB$INDEX_NAME STARTING WITH 'RDB$' THEN 'made by the server' ELSE TRIM(rc.RDB$INDEX_NAME) END || ' ' || COALESCE(i.RDB$INDEX_TYPE, 0) \
             FROM RDB$RELATION_CONSTRAINTS rc JOIN RDB$INDICES i ON i.RDB$INDEX_NAME = rc.RDB$INDEX_NAME \
             WHERE rc.RDB$RELATION_NAME = '{table}' AND rc.RDB$CONSTRAINT_TYPE <> 'CHECK' ORDER BY 1"
        )))
        .into_iter()
        .map(|row| row[0].clone()),
    );
    shape
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn the_ddl_of_identity_columns_and_of_keys_with_indexes_of_their_own_runs_again_identically() {
    let ctx = load(&env_uri("TABLEX_TEST_FIREBIRD_URI"));
    let mut conn = ok(ctx.connect());
    let database = database_of(&mut conn);
    let v4 = major(&mut conn) >= 4;
    let id = ctx.unique().to_uppercase();
    let (plain, started, keyed) = (format!("TX_I1_{id}"), format!("TX_I2_{id}"), format!("TX_I3_{id}"));
    // Dropped (the one that points at the other first) when the guard goes.
    struct Tables<'a>(&'a Ctx<'a>, Vec<String>);
    impl Drop for Tables<'_> {
        fn drop(&mut self) {
            if let Ok(mut conn) = self.0.connect() {
                for table in &self.1 {
                    let _ = conn.exec(&format!("DROP TABLE {table}"));
                }
            }
        }
    }
    let _tables = Tables(&ctx, vec![keyed.clone(), started.clone(), plain.clone()]);
    // An identity that says nothing; one with a first value (and, on Firebird 4 and 5, a step and ALWAYS); keys whose indexes have names
    // of their own or run downwards, and a key and an index that are what the server makes of them.
    let identity = if v4 { "GENERATED ALWAYS AS IDENTITY (START WITH 100 INCREMENT BY 5)" } else { "GENERATED BY DEFAULT AS IDENTITY (START WITH 100)" };
    for sql in [
        format!("CREATE TABLE {plain} (ID BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, U INTEGER UNIQUE)"),
        format!("CREATE TABLE {started} (ID BIGINT {identity} PRIMARY KEY)"),
        format!(
            "CREATE TABLE {keyed} (A BIGINT NOT NULL, B BIGINT, C BIGINT, D BIGINT, E BIGINT, \
             CONSTRAINT PK_{id} PRIMARY KEY (A) USING DESC INDEX PK_{id}_IX, \
             CONSTRAINT UQ_{id} UNIQUE (B) USING INDEX UQ_{id}_BY_B, \
             UNIQUE (C) USING DESC INDEX UQ_{id}_BY_C, \
             CONSTRAINT UQ2_{id} UNIQUE (D), \
             CONSTRAINT FK_{id} FOREIGN KEY (B) REFERENCES {keyed} (A) ON DELETE CASCADE USING DESC INDEX FK_{id}_BY_B, \
             FOREIGN KEY (E) REFERENCES {keyed} (A))"
        ),
    ] {
        ok(conn.exec(&sql));
    }
    let tables = [&plain, &started, &keyed];
    let before: Vec<Vec<String>> = tables.iter().map(|table| keys_and_identity(&mut conn, table)).collect();
    assert!(before[1].iter().any(|line| line.contains(" start 100 ")), "{before:?}");
    assert!(before[2].iter().any(|line| line.contains(&format!("PK_{id} PRIMARY KEY index PK_{id}_IX 1"))), "{before:?}");

    // What the driver prints: the clauses where they are needed, and nowhere else.
    let ddl: Vec<String> = tables.iter().map(|table| conn.describe(&json!({"database": database, "object": table})).unwrap()["ddl"].as_str().unwrap().to_owned()).collect();
    assert!(ddl[0].contains("\"ID\" BIGINT GENERATED BY DEFAULT AS IDENTITY NOT NULL,"), "an identity that says nothing: {}", ddl[0]);
    assert!(!ddl[0].contains("USING") && !ddl[0].contains("RDB$"), "keys of the server's own making: {}", ddl[0]);
    let said = if v4 { "GENERATED ALWAYS AS IDENTITY (START WITH 100 INCREMENT BY 5) NOT NULL" } else { "GENERATED BY DEFAULT AS IDENTITY (START WITH 100) NOT NULL" };
    assert!(ddl[1].contains(said), "{}", ddl[1]);
    for part in [
        format!("PRIMARY KEY (\"A\") USING DESC INDEX PK_{id}_IX"),
        format!("UNIQUE (\"B\") USING INDEX UQ_{id}_BY_B"),
        format!("UNIQUE (\"C\") USING DESC INDEX UQ_{id}_BY_C"),
        format!("CONSTRAINT \"UQ2_{id}\" UNIQUE (\"D\"),"),
        format!("ON DELETE CASCADE USING DESC INDEX FK_{id}_BY_B"),
    ] {
        assert!(ddl[2].contains(&part), "{part} in {}", ddl[2]);
    }
    assert!(!ddl[2].contains("RDB$") && !ddl[2].contains("INTEG_"), "{}", ddl[2]);

    // Run again, the tables gone: the same identity, the same keys, the same indexes.
    for table in [&keyed, &started, &plain] {
        ok(conn.exec(&format!("DROP TABLE {table}")));
    }
    for text in &ddl {
        ok(conn.exec(text));
    }
    let after: Vec<Vec<String>> = tables.iter().map(|table| keys_and_identity(&mut conn, table)).collect();
    assert_eq!(after, before);
}
