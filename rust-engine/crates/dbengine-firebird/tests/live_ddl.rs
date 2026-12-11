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
    let domain_ddl = conn.describe(&json!({"database": database, "kind": "domain", "name": domain})).unwrap()["source"].as_str().unwrap().to_owned();
    assert!(domain_ddl.ends_with("\nCOLLATE UNICODE_CI;"), "{domain_ddl}");

    // Run again, the table and the domain gone: the collations are as they were.
    ok(conn.exec(&format!("DROP TABLE {table}")));
    ok(conn.exec(&format!("DROP DOMAIN {domain}")));
    ok(conn.exec(&domain_ddl));
    ok(conn.exec(&ddl));
    assert_eq!(collations(&mut conn, table), before);
}
