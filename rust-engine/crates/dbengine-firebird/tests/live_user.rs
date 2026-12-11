//! Live tests of the driver as an account that is not SYSDBA: one that may only what it was granted, and a
//! second that has the role `RDB$ADMIN`, to compare. Both are accounts of the server of the test, made once
//! (the passwords are throwaway; `docker exec <container> isql -user SYSDBA ... <database>`):
//!
//! ```text
//! CREATE USER txplain PASSWORD '<password>';
//! CREATE USER txadmin PASSWORD '<password>' GRANT ADMIN ROLE;
//! GRANT RDB$ADMIN TO txadmin;
//! COMMIT;
//! ```
//!
//! ```text
//! TABLEX_TEST_FIREBIRD_URI='firebird://SYSDBA:<password>@127.0.0.1:3050//var/lib/firebird/data/test.fdb' \
//! TABLEX_TEST_FIREBIRD_USER_URI='firebird://TXPLAIN:<password>@127.0.0.1:3050//var/lib/firebird/data/test.fdb' \
//! TABLEX_TEST_FIREBIRD_RDBADMIN_URI='firebird://TXADMIN:<password>@127.0.0.1:3050//var/lib/firebird/data/test.fdb?role=RDB$ADMIN' \
//!   cargo test -p dbengine-firebird --test live_user -- --ignored --nocapture --test-threads=1
//! ```
//!
//! SYSDBA makes the objects of each test (tables, procedures and a view with a grant to the plain account, and
//! without) and drops them again.

mod common;

use common::*;
use engine_driver_conformance::harness::{Conn, Ctx};
use serde_json::json;

const USER_URI: &str = "TABLEX_TEST_FIREBIRD_USER_URI";
const ADMIN_URI: &str = "TABLEX_TEST_FIREBIRD_RDBADMIN_URI";
const SYSDBA_URI: &str = "TABLEX_TEST_FIREBIRD_URI";

/// The account name of a URI, and its password.
fn credentials(uri: &str) -> (String, String) {
    let (user, password) = uri
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('@'))
        .and_then(|(credentials, _)| credentials.split_once(':'))
        .expect("a URI with an account and a password");
    (user.to_owned(), password.to_owned())
}

/// The objects of one test, in the database of the SYSDBA URI, dropped when the guard goes.
struct Objects<'a> {
    ctx: &'a Ctx<'a>,
    prefix: String,
    drops: Vec<String>,
}

impl<'a> Objects<'a> {
    /// `TX_U_<n>_`, `plain` the account that gets the grants.
    fn new(ctx: &'a Ctx<'a>, plain: &str) -> Self {
        let prefix = format!("TX_U_{}_", ctx.unique().to_uppercase());
        let mut conn = ok(ctx.connect());
        let p = &prefix;
        let mut drops = Vec::new();
        for (create, drop) in [
            (format!("CREATE TABLE {p}OPEN (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(20))"), format!("DROP TABLE {p}OPEN")),
            (format!("CREATE TABLE {p}RW (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(20))"), format!("DROP TABLE {p}RW")),
            (format!("CREATE TABLE {p}CLOSED (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(20))"), format!("DROP TABLE {p}CLOSED")),
            (format!("CREATE VIEW {p}VIEW AS SELECT ID, V FROM {p}OPEN"), format!("DROP VIEW {p}VIEW")),
            (
                format!("CREATE PROCEDURE {p}P_OPEN (A INTEGER) RETURNS (B INTEGER) AS BEGIN B = A * 2; SUSPEND; END"),
                format!("DROP PROCEDURE {p}P_OPEN"),
            ),
            (
                format!("CREATE PROCEDURE {p}P_CLOSED RETURNS (B INTEGER) AS BEGIN B = 1; SUSPEND; END"),
                format!("DROP PROCEDURE {p}P_CLOSED"),
            ),
            (
                format!("CREATE PROCEDURE {p}P_READS RETURNS (N INTEGER) AS BEGIN SELECT COUNT(*) FROM {p}CLOSED INTO :N; SUSPEND; END"),
                format!("DROP PROCEDURE {p}P_READS"),
            ),
        ] {
            ok(conn.exec(&create));
            drops.push(drop);
        }
        for sql in [
            format!("INSERT INTO {p}OPEN VALUES (1, 'open row')"),
            format!("INSERT INTO {p}CLOSED VALUES (1, 'closed row')"),
            format!("GRANT SELECT ON {p}OPEN TO {plain}"),
            format!("GRANT ALL ON {p}RW TO {plain}"),
            format!("GRANT SELECT ON {p}VIEW TO {plain}"),
            format!("GRANT EXECUTE ON PROCEDURE {p}P_OPEN TO {plain}"),
            format!("GRANT EXECUTE ON PROCEDURE {p}P_READS TO {plain}"),
        ] {
            ok(conn.exec(&sql));
        }
        // Dropped newest first (the view before its table).
        drops.reverse();
        Self { ctx, prefix, drops }
    }

    fn name(&self, what: &str) -> String {
        format!("{}{what}", self.prefix)
    }
}

impl Drop for Objects<'_> {
    fn drop(&mut self) {
        if let Ok(mut conn) = self.ctx.connect() {
            for sql in &self.drops {
                let _ = conn.exec(sql);
            }
        }
    }
}

/// The message of a statement the server refused (and nothing that is a secret in it).
fn refusal(conn: &mut Conn<'_>, sql: &str, password: &str) -> String {
    let (code, retryable, message) = rejected(conn.run(sql));
    assert!(!retryable && code.starts_with("query."), "{sql}: {code}");
    assert!(!message.contains(password), "the password is not in the message: {message}");
    message
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (SYSDBA), TABLEX_TEST_FIREBIRD_USER_URI (an account that may do nothing by itself)"]
fn a_plain_account_reads_what_it_was_granted_and_is_told_what_it_was_not() {
    let (user_uri, sysdba_uri) = (env_uri(USER_URI), env_uri(SYSDBA_URI));
    let (plain, password) = credentials(&user_uri);
    let sysdba = load(&sysdba_uri);
    let objects = Objects::new(&sysdba, &plain);
    let o = |what: &str| objects.name(what);
    let ctx = load(&user_uri);
    let mut conn = ok(ctx.connect());
    let database = database_of(&mut conn);
    assert_eq!(ok(conn.scalar("SELECT CURRENT_USER FROM RDB$DATABASE")), plain.to_uppercase());

    // The navigator is the catalog, which every account reads: it lists the tables the account may not read, too, and
    // their columns and their DDL; what the account may not do is said when it does it.
    let tables = list(&mut conn, &database, None, 0);
    for what in ["OPEN", "RW", "CLOSED", "VIEW"] {
        assert!(tables.iter().any(|node| node.label == o(what)), "{what} in the navigator");
    }
    assert_eq!(columns_of(&mut conn, &database, &o("CLOSED")).len(), 2);
    let ddl = conn.describe(&json!({"database": database, "object": o("CLOSED")})).unwrap()["ddl"].as_str().unwrap().to_owned();
    assert!(ddl.starts_with(&format!("CREATE TABLE \"{}\"", o("CLOSED"))), "{ddl}");
    for (kind, what) in [("procedure", "P_OPEN"), ("procedure", "P_CLOSED"), ("procedure", "P_READS")] {
        let nodes = list(&mut conn, &database, Some(kind), 0);
        let node = nodes.iter().find(|node| node.label == o(what)).unwrap_or_else(|| panic!("{what} in the navigator"));
        assert!(conn.describe(&node.payload).unwrap()["source"].as_str().unwrap().contains(&o(what)));
    }

    // Data: what it was granted, and the server's words for what it was not.
    let (_, rows, _) = page_of(&mut conn, &format!("SELECT * FROM {}", o("OPEN")), 10).unwrap();
    assert_eq!(rows, [["1", "open row"]]);
    assert_eq!(page_of(&mut conn, &format!("SELECT * FROM {}", o("VIEW")), 10).unwrap().1.len(), 1);
    let message = refusal(&mut conn, &format!("SELECT * FROM {}", o("CLOSED")), &password);
    assert!(message.contains(&format!("no permission for SELECT access to TABLE {}", o("CLOSED"))), "{message}");
    // Firebird 3 does not say who the effective user is; 4 and 5 do.
    if major(&mut conn) >= 4 {
        assert!(message.to_uppercase().contains(&format!("EFFECTIVE USER IS {}", plain.to_uppercase())), "{message}");
    }
    // The session goes on after a refusal.
    assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1");

    // Edits: the grants of the table decide, and the message names the table and the right.
    let (code, _, message) = rejected(mutate(&mut conn, &o("OPEN"), "update", json!({"op": "update", "key": {"ID": 1}, "values": {"V": "x"}})));
    assert_eq!(code, "mutation.failed");
    assert!(message.contains(&format!("no permission for UPDATE access to TABLE {}", o("OPEN"))), "{message}");
    let (_, _, message) = rejected(mutate(&mut conn, &o("CLOSED"), "insert", json!({"op": "insert", "values": {"ID": 2}})));
    assert!(message.contains("no permission for INSERT access to TABLE"), "{message}");
    let rw = o("RW");
    let result = mutate(
        &mut conn,
        &rw,
        "batch",
        json!({"changes": [{"op": "insert", "values": {"ID": 1, "V": "a"}}, {"op": "insert", "values": {"ID": 2, "V": "b"}}, {"op": "update", "key": {"ID": 1}, "values": {"V": "c"}}, {"op": "delete", "key": {"ID": 2}}]}),
    )
    .unwrap();
    assert_eq!(result.affected_rows, 4);
    assert_eq!(ok(conn.scalar(&format!("SELECT V FROM {rw} WHERE ID = 1"))), "c");

    // Routines: executed with what the account may; a procedure that reads what the account may not fails with its line.
    assert_eq!(ok(conn.scalar(&format!("SELECT B FROM {}(21)", o("P_OPEN")))), "42");
    let message = refusal(&mut conn, &format!("SELECT B FROM {}", o("P_CLOSED")), &password);
    assert!(message.contains(&format!("no permission for EXECUTE access to PROCEDURE {}", o("P_CLOSED"))), "{message}");
    let message = refusal(&mut conn, &format!("SELECT N FROM {}", o("P_READS")), &password);
    assert!(message.contains(&format!("no permission for SELECT access to TABLE {}", o("CLOSED"))), "{message}");

    // Explain: the plan of what it may read, and the same refusal for what it may not (the server checks at prepare).
    let plan = conn.describe(&json!({"database": database, "kind": "plan", "sql": format!("SELECT * FROM {} WHERE ID = 1", o("OPEN"))})).unwrap();
    assert!(plan["legacy"].as_str().is_some_and(|plan| plan.starts_with("PLAN ")), "{plan}");
    let (code, _, message) = rejected(conn.describe(&json!({"database": database, "kind": "plan", "sql": format!("SELECT * FROM {}", o("CLOSED"))})));
    assert_eq!(code, "describe.failed");
    assert!(message.contains("no permission for SELECT access to TABLE"), "{message}");
    assert!(!message.contains(&password), "{message}");

    // What changes the database's structure or the server is refused in the server's words.
    let message = refusal(&mut conn, &format!("CREATE TABLE {}NEW (A INTEGER)", objects.prefix), &password);
    // (Firebird 3: `There is no privilege for this operation`.)
    assert!(message.to_lowercase().contains("no permission for create table operation") || message.contains("no privilege for this operation"), "{message}");
    let Err(engine_driver_conformance::harness::Failure::Fail(message)) = conn.exec(&format!("DROP TABLE {}", o("CLOSED"))) else { panic!("a table of another is dropped") };
    assert!(matches!(message.to_lowercase(), ref m if m.contains("no permission") || m.contains("no privilege")) && !message.contains(&password), "{message}");
    let message = refusal(&mut conn, "DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID <> CURRENT_CONNECTION", &password);
    assert!(message.contains("no permission for DELETE access to TABLE MON$ATTACHMENTS"), "{message}");
    let message = refusal(&mut conn, "DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID <> CURRENT_CONNECTION", &password);
    assert!(message.contains("no permission for DELETE access to TABLE MON$STATEMENTS"), "{message}");
    assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1");

    // Its own work is rolled back with the transaction it keeps, and the refusal in it does not end it.
    ok(conn.exec("SET TRANSACTION"));
    ok(conn.exec(&format!("INSERT INTO {rw} VALUES (5, 'mine')")));
    refusal(&mut conn, &format!("SELECT * FROM {}", o("CLOSED")), &password);
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {rw} WHERE ID = 5"))), "1");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {rw} WHERE ID = 5"))), "0");
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (SYSDBA), TABLEX_TEST_FIREBIRD_USER_URI and TABLEX_TEST_FIREBIRD_RDBADMIN_URI"]
fn the_monitoring_tables_show_a_plain_account_its_own_sessions_and_an_admin_all_of_them() {
    let (user_uri, admin_uri, sysdba_uri) = (env_uri(USER_URI), env_uri(ADMIN_URI), env_uri(SYSDBA_URI));
    let (plain, _) = credentials(&user_uri);
    let (admin, _) = credentials(&admin_uri);
    let sysdba = load(&sysdba_uri);
    let plain_ctx = load(&user_uri);
    let admin_ctx = load(&admin_uri);
    // One session of each account, kept open while they look.
    let mut as_sysdba = ok(sysdba.connect());
    let mut as_plain = ok(plain_ctx.connect());
    let mut as_admin = ok(admin_ctx.connect());
    assert_eq!(ok(as_admin.scalar("SELECT CURRENT_ROLE FROM RDB$DATABASE")), "RDB$ADMIN", "the role was granted and asked for");
    let users = |conn: &mut Conn<'_>| -> Vec<String> {
        let mut users: Vec<String> = ok(conn.rows("SELECT DISTINCT TRIM(MON$USER) FROM MON$ATTACHMENTS WHERE MON$SYSTEM_FLAG = 0 ORDER BY 1"))
            .into_iter()
            .map(|row| row[0].clone())
            .collect();
        users.sort();
        users
    };
    assert_eq!(users(&mut as_plain), [plain.to_uppercase()], "a plain account sees its own sessions only");
    let mut everyone = vec![plain.to_uppercase(), admin.to_uppercase(), "SYSDBA".to_owned()];
    everyone.sort();
    assert_eq!(users(&mut as_admin), everyone, "an admin sees every session");
    assert_eq!(users(&mut as_sysdba), everyone, "SYSDBA sees every session");
    // The statements and the counters follow: the plain account's are its own.
    let other = ok(as_sysdba.scalar("SELECT CURRENT_CONNECTION FROM RDB$DATABASE"));
    for (who, conn) in [("plain", &mut as_plain), ("admin", &mut as_admin)] {
        let seen = ok(conn.scalar(&format!("SELECT COUNT(*) FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = {other}")));
        assert_eq!(seen, if who == "plain" { "0" } else { "1" }, "{who} and the attachment of SYSDBA");
    }
    // The database row, the transaction counters and the memory are readable by the plain account.
    let database_row = ok(as_plain.scalar("SELECT MON$NEXT_TRANSACTION || ' ' || MON$PAGES || ' ' || MON$PAGE_SIZE FROM MON$DATABASE"));
    assert!(database_row.split(' ').all(|part| part.parse::<i64>().is_ok()), "{database_row}");
    assert!(ok(as_plain.scalar("SELECT COUNT(*) FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0")).parse::<i64>().unwrap() >= 1);

    // Ending another account's session or statement: a plain account is refused at the statement (no grant on the
    // monitoring table), an admin does it, and what it did not name stays.
    let (_, _, message) = rejected(as_plain.run(&format!("DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = {other}")));
    assert!(message.contains("no permission for DELETE access to TABLE MON$ATTACHMENTS"), "{message}");
    assert_eq!(ok(as_sysdba.scalar("SELECT 1 FROM RDB$DATABASE")), "1", "the session of SYSDBA is still there");
    let victim = ok(sysdba.connect());
    let victim_id = {
        let mut victim = victim;
        let id = ok(victim.scalar("SELECT CURRENT_CONNECTION FROM RDB$DATABASE"));
        ok(as_admin.exec(&format!("DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = {id} AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION")));
        // The ended session finds out when it next asks.
        assert!(victim.run("SELECT 1 FROM RDB$DATABASE").is_err() || victim.run("SELECT 1 FROM RDB$DATABASE").is_err());
        id
    };
    assert_eq!(ok(as_admin.scalar(&format!("SELECT COUNT(*) FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = {victim_id}"))), "0");
    // An admin's DELETE of an attachment that is not there changes no row, and says nothing.
    let page = as_admin.run("DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = 2147483000").unwrap();
    assert_eq!(page.row_count, 0);
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_USER_URI (an account that may do nothing by itself)"]
fn a_plain_account_cancels_its_own_statement_with_the_servers_cancel_and_goes_on() {
    use std::time::{Duration, Instant};
    let ctx = load(&env_uri(USER_URI));
    let mut conn = ok(ctx.connect());
    for sql in [
        "SELECT COUNT(*) FROM RDB$RELATION_FIELDS a, RDB$RELATION_FIELDS b, RDB$FIELDS c WHERE a.RDB$FIELD_POSITION + b.RDB$FIELD_POSITION + c.RDB$FIELD_TYPE < 0",
        "EXECUTE BLOCK AS DECLARE VARIABLE i BIGINT = 0; BEGIN WHILE (i < 4000000000) DO i = i + 1; END",
    ] {
        let running = ok(conn.spawn_query(sql));
        std::thread::sleep(Duration::from_millis(700));
        let started = Instant::now();
        conn.cancel(running.operation.id()).unwrap();
        let (code, retryable, message) = rejected(conn.join(running, Duration::from_secs(15)));
        assert_eq!((code.as_str(), retryable), ("query.cancelled", false), "{sql}: {message}");
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    }
    assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1", "the session goes on");
    // A run that may not write, as an account that may not either.
    let page = conn.open_page_with("SELECT 1 FROM RDB$DATABASE", 0, 10, json!({"read_only": true})).unwrap();
    assert_eq!(page.row_count, 1);
}
