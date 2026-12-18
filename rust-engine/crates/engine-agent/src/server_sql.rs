//! What an agent may not send to SQL Server, Oracle, Db2, Firebird, Trino or Cassandra without a person looking at it, beyond
//! what the drivers' own classifier asks about (`DROP`, `TRUNCATE`, `DELETE` without `WHERE`).
//!
//! Those engines have verbs that administer the server, its files, its accounts or its
//! security by plain SQL (`BACKUP`, `ALTER SYSTEM`, `CALL SYSPROC.ADMIN_CMD`, `GRANT`, a stored
//! procedure such as `xp_cmdshell`). Each is a **dangerous** statement: it is put to the user every
//! time, whatever the access level, and a front end that does not allow dangerous statements
//! refuses it. Found in the lexed token stream, so a string, a comment or a quoted name never counts.
//!
//! Like every denylist this is the first of two layers: the second is the driver running a read
//! read-only (SQL Server refuses a text with a word that writes, Oracle runs it in `SET TRANSACTION
//! READ ONLY`, Db2 rolls the unit of work back), and the database user's own privileges.

use crate::ports::ConnectionKind;
use engine_driver_kit::sql::{tokens, SqlLexOptions, SqlToken, SqlTokenKind};

/// Statements whose first words administer the server or its security. Each entry is the words a
/// statement starts with (after `OR REPLACE`, `PUBLIC`, `GLOBAL`, `TEMPORARY` and the like are
/// skipped); `*` matches any word.
const MSSQL: &[&[&str]] = &[
    &["BACKUP"],
    &["RESTORE"],
    &["DBCC"],
    &["SHUTDOWN"],
    &["RECONFIGURE"],
    &["KILL"],
    &["BULK"],
    &["GRANT"],
    &["REVOKE"],
    &["DENY"],
    &["SETUSER"],
    &["REVERT"],
    &["ALTER", "AUTHORIZATION"],
    &["ALTER", "SERVER"],
    &["CREATE", "SERVER"],
    &["DROP", "SERVER"],
    &["CREATE", "LOGIN"],
    &["ALTER", "LOGIN"],
    &["DROP", "LOGIN"],
    &["CREATE", "USER"],
    &["ALTER", "USER"],
    &["DROP", "USER"],
    &["CREATE", "ROLE"],
    &["ALTER", "ROLE"],
    &["DROP", "ROLE"],
    &["CREATE", "CREDENTIAL"],
    &["ALTER", "CREDENTIAL"],
    &["DROP", "CREDENTIAL"],
    &["CREATE", "ASSEMBLY"],
    &["ALTER", "ASSEMBLY"],
    &["CREATE", "CERTIFICATE"],
    &["CREATE", "ASYMMETRIC"],
    &["CREATE", "SYMMETRIC"],
    &["CREATE", "MASTER"],
    &["CREATE", "ENDPOINT"],
    &["CREATE", "EXTERNAL"],
    &["ALTER", "EXTERNAL"],
    &["CREATE", "AVAILABILITY"],
    &["ALTER", "AVAILABILITY"],
    &["CREATE", "SECURITY"],
    &["ALTER", "SECURITY"],
    &["ALTER", "DATABASE"],
    &["DROP", "DATABASE"],
];

const ORACLE: &[&[&str]] = &[
    &["ALTER", "SYSTEM"],
    &["ALTER", "DATABASE"],
    &["CREATE", "DATABASE"],
    &["ALTER", "PLUGGABLE"],
    &["CREATE", "PLUGGABLE"],
    &["DROP", "PLUGGABLE"],
    &["GRANT"],
    &["REVOKE"],
    &["AUDIT"],
    &["NOAUDIT"],
    &["SHUTDOWN"],
    &["STARTUP"],
    &["FLASHBACK", "DATABASE"],
    &["CREATE", "USER"],
    &["ALTER", "USER"],
    &["DROP", "USER"],
    &["CREATE", "ROLE"],
    &["ALTER", "ROLE"],
    &["DROP", "ROLE"],
    &["CREATE", "PROFILE"],
    &["ALTER", "PROFILE"],
    &["DROP", "PROFILE"],
    &["CREATE", "DIRECTORY"],
    &["DROP", "DIRECTORY"],
    &["CREATE", "DATABASE", "LINK"],
    &["DROP", "DATABASE", "LINK"],
    &["CREATE", "JAVA"],
    &["ALTER", "JAVA"],
    &["DROP", "JAVA"],
    &["CREATE", "LIBRARY"],
    &["DROP", "LIBRARY"],
    &["CREATE", "TABLESPACE"],
    &["ALTER", "TABLESPACE"],
    &["DROP", "TABLESPACE"],
    &["CREATE", "CONTEXT"],
    &["CREATE", "PFILE"],
    &["CREATE", "SPFILE"],
    &["ADMINISTER"],
];

const DB2: &[&[&str]] = &[
    &["GRANT"],
    &["REVOKE"],
    &["CREATE", "ROLE"],
    &["DROP", "ROLE"],
    &["CREATE", "SERVER"],
    &["ALTER", "SERVER"],
    &["DROP", "SERVER"],
    &["CREATE", "WRAPPER"],
    &["ALTER", "WRAPPER"],
    &["CREATE", "USER", "MAPPING"],
    &["ALTER", "USER", "MAPPING"],
    &["CREATE", "TABLESPACE"],
    &["ALTER", "TABLESPACE"],
    &["DROP", "TABLESPACE"],
    &["CREATE", "BUFFERPOOL"],
    &["ALTER", "BUFFERPOOL"],
    &["DROP", "BUFFERPOOL"],
    &["CREATE", "STOGROUP"],
    &["ALTER", "STOGROUP"],
    &["CREATE", "WORKLOAD"],
    &["ALTER", "WORKLOAD"],
    &["CREATE", "SERVICE"],
    &["CREATE", "AUDIT"],
    &["ALTER", "AUDIT"],
    &["CREATE", "SECURITY"],
    &["ALTER", "SECURITY"],
    &["CREATE", "PERMISSION"],
    &["ALTER", "PERMISSION"],
    &["CREATE", "MASK"],
    &["ALTER", "MASK"],
    &["CREATE", "TRUSTED"],
    &["CREATE", "EVENT"],
    &["CREATE", "EXTERNAL"],
    &["DROP", "DATABASE"],
    &["CREATE", "FUNCTION", "MAPPING"],
];

/// Firebird: accounts and roles (`CREATE USER`, `ALTER USER`, `GRANT`, `REVOKE`, the Windows / trusted-user mappings), the
/// database itself and its security classes, character sets and external connection pool. Code that runs native
/// libraries or reaches another database or a file (`EXTERNAL NAME`, `EXTERNAL FILE`, `EXECUTE STATEMENT`, the legacy
/// `DECLARE EXTERNAL FUNCTION`) is found by the words anywhere in the text, see [`firebird_words`].
///
/// [`lead_words`] skips `OR` and `GLOBAL` (see [`MODIFIERS`]) but not `ALTER`: `CREATE OR ALTER USER` reads `CREATE ALTER USER`, and
/// `CREATE [OR ALTER] GLOBAL MAPPING` reads as the entries without `GLOBAL`.
const FIREBIRD: &[&[&str]] = &[
    &["GRANT"],
    &["REVOKE"],
    &["CREATE", "USER"],
    &["ALTER", "USER"],
    &["DROP", "USER"],
    &["CREATE", "ALTER", "USER"],
    &["ALTER", "CURRENT", "USER"],
    &["CREATE", "ROLE"],
    &["ALTER", "ROLE"],
    &["DROP", "ROLE"],
    &["CREATE", "MAPPING"],
    &["ALTER", "MAPPING"],
    &["DROP", "MAPPING"],
    &["CREATE", "ALTER", "MAPPING"],
    &["CREATE", "DATABASE"],
    &["ALTER", "DATABASE"],
    &["DROP", "DATABASE"],
    &["CREATE", "SCHEMA"],
    &["ALTER", "EXTERNAL"],
    &["ALTER", "CHARACTER"],
    &["ALTER", "SESSION"],
    &["CREATE", "COLLATION"],
    &["DROP", "COLLATION"],
    &["CREATE", "FILTER"],
    &["DECLARE", "FILTER"],
    &["DROP", "FILTER"],
    &["DECLARE", "EXTERNAL"],
    &["SET", "TRUSTED"],
    &["SET", "ROLE"],
];

/// Trino: accounts, roles and privileges, the catalogs themselves (a dynamic catalog connects the server to a data source with
/// credentials the statement carries), and text built at run time (`EXECUTE IMMEDIATE`). `CALL` of the procedures that
/// stop queries or run a text on a data source is judged in [`procedure_danger`].
const TRINO: &[&[&str]] = &[
    &["GRANT"],
    &["REVOKE"],
    &["DENY"],
    &["CREATE", "ROLE"],
    &["DROP", "ROLE"],
    &["SET", "ROLE"],
    &["CREATE", "CATALOG"],
    &["DROP", "CATALOG"],
    &["ALTER", "SYSTEM"],
    &["EXECUTE", "IMMEDIATE"],
];

/// Cassandra and ScyllaDB: accounts, roles and privileges (`GRANT` and `REVOKE` too: the kit says so, this says why), server-side code
/// (`CREATE FUNCTION` and `CREATE AGGREGATE` run Java or JavaScript on every node), ScyllaDB's service levels (they set the
/// workload limits of a role), and every `DELETE`, wherever it stands in a piece (see [`CASSANDRA_DELETE`]).
const CASSANDRA: &[&[&str]] = &[
    &["GRANT"],
    &["REVOKE"],
    &["CREATE", "ROLE"],
    &["ALTER", "ROLE"],
    &["DROP", "ROLE"],
    &["CREATE", "USER"],
    &["ALTER", "USER"],
    &["DROP", "USER"],
    &["CREATE", "FUNCTION"],
    &["CREATE", "AGGREGATE"],
    // ScyllaDB spells it `SERVICE_LEVEL`; `DROP` is below.
    &["CREATE", "SERVICE_LEVEL"],
    &["ALTER", "SERVICE_LEVEL"],
    &["ATTACH", "SERVICE_LEVEL"],
    &["DETACH", "SERVICE_LEVEL"],
    &["CREATE", "SERVICE", "LEVEL"],
    &["ALTER", "SERVICE", "LEVEL"],
    &["ATTACH", "SERVICE", "LEVEL"],
    &["DETACH", "SERVICE", "LEVEL"],
    // The kit judges these at the start of a statement; the first statement of a batch starts with `BEGIN BATCH`.
    &["DROP"],
    &["TRUNCATE"],
];

/// Why a `DELETE` is dangerous on Cassandra: the agent cannot tell a `WHERE` that names the whole primary key from one that removes
/// a partition or a range (the driver asks about that itself, and answers `query.confirmation_required` to a call that was not
/// flagged). Any `DELETE` word of a piece counts, not only the first one: `BEGIN BATCH USING TIMESTAMP 1 DELETE ...` starts with
/// a number the lead words stop at. Comments and strings are no words.
const CASSANDRA_DELETE: &str = "DELETE removes a row, or a whole partition or a range of rows when its WHERE does not name every primary key column; the agent cannot tell which";

/// Words that, anywhere in a Firebird text, run code of the server's machine or reach beyond the database: `EXTERNAL` (an
/// external function or table, `EXECUTE STATEMENT ... ON EXTERNAL DATA SOURCE`, a UDR's `EXTERNAL NAME`) and `ENGINE` (the
/// plugin a UDR runs on).
fn firebird_words(sql: &str, tokens: &[SqlToken]) -> Option<String> {
    let mut previous = String::new();
    for token in tokens {
        let Some(word) = word_text(sql, token) else {
            previous.clear();
            continue;
        };
        if word == "EXTERNAL" || (word == "STATEMENT" && previous == "EXECUTE") {
            return Some(
                if word == "EXTERNAL" {
                    "EXTERNAL names a native library, a file of the server's machine or another database".to_owned()
                } else {
                    "EXECUTE STATEMENT runs text built at run time, possibly on another database".to_owned()
                },
            );
        }
        previous = word;
    }
    None
}

/// Words skipped between the verb and what it makes.
const MODIFIERS: &[&str] = &[
    "OR", "REPLACE", "PUBLIC", "GLOBAL", "TEMPORARY", "SHARED", "EDITIONABLE", "NONEDITIONABLE", "FORCE", "NOFORCE",
    "UNIQUE", "CLUSTERED", "NONCLUSTERED",
];

/// SQL Server system procedures an agent may call after approval without the call being
/// dangerous: they read the catalog.
const MSSQL_READING_PROCEDURES: &[&str] = &[
    "sp_help", "sp_helptext", "sp_helpindex", "sp_helpconstraint", "sp_columns", "sp_tables", "sp_stored_procedures",
    "sp_spaceused", "sp_who", "sp_who2", "sp_pkeys", "sp_fkeys", "sp_sproc_columns", "sp_databases",
    "sp_describe_first_result_set", "sp_depends", "sp_help_job",
];

fn word_text(sql: &str, token: &SqlToken) -> Option<String> {
    (token.kind == SqlTokenKind::Word).then(|| sql[token.range.clone()].to_ascii_uppercase())
}

/// The words a statement starts with, modifiers skipped, at most four.
fn lead_words(sql: &str, statement: &[SqlToken]) -> Vec<String> {
    let mut words = Vec::with_capacity(4);
    for token in statement.iter().take(12) {
        let Some(word) = word_text(sql, token) else { break };
        if !words.is_empty() && MODIFIERS.contains(&word.as_str()) {
            continue;
        }
        words.push(word);
        if words.len() == 4 {
            break;
        }
    }
    words
}

fn pattern_matches(pattern: &[&str], words: &[String]) -> bool {
    pattern.len() <= words.len() && pattern.iter().zip(words).all(|(want, word)| *want == "*" || want == word)
}

/// The name of the thing a statement calls after `EXEC`, `EXECUTE` or `CALL`: the unquoted last part
/// of its (possibly qualified) name, lower-cased, with its qualifier.
fn call_target(sql: &str, statement: &[SqlToken], start: usize) -> (Vec<String>, bool) {
    let mut parts = Vec::new();
    let mut at = start;
    let mut dynamic = false;
    while let Some(token) = statement.get(at) {
        let text = &sql[token.range.clone()];
        match token.kind {
            SqlTokenKind::Word => parts.push(text.to_ascii_lowercase()),
            SqlTokenKind::Quoted if text.starts_with(['"', '[']) => {
                parts.push(text.trim_matches(['"', '[', ']']).to_ascii_lowercase());
            }
            // `EXEC ('text')` and `EXEC @name`: text built at run time.
            SqlTokenKind::Open | SqlTokenKind::Quoted => {
                dynamic = parts.is_empty();
                break;
            }
            SqlTokenKind::Other if text == "@" && parts.is_empty() => {
                dynamic = true;
                break;
            }
            _ => break,
        }
        // A `.` continues the name.
        match statement.get(at + 1) {
            Some(dot) if dot.kind == SqlTokenKind::Other && &sql[dot.range.clone()] == "." => at += 2,
            _ => break,
        }
    }
    (parts, dynamic)
}

fn procedure_danger(kind: ConnectionKind, sql: &str, statement: &[SqlToken], words: &[String]) -> Option<String> {
    let verb = words.first()?.as_str();
    match (kind, verb) {
        (ConnectionKind::Mssql, "EXEC" | "EXECUTE") => {
            // `EXEC @rc = name` assigns the return code.
            let mut start = 1;
            if statement.get(1).is_some_and(|t| &sql[t.range.clone()] == "@") {
                let equals = statement.iter().position(|t| &sql[t.range.clone()] == "=");
                start = equals.map_or(1, |at| at + 1);
            }
            let (parts, dynamic) = call_target(sql, statement, start);
            if dynamic {
                return Some("EXEC of text built at run time runs a statement nobody read".to_owned());
            }
            let name = parts.last()?;
            let schema_qualified = parts.len() > 1;
            let system = name.starts_with("xp_") || name.starts_with("sp_") || name.starts_with("fn_");
            let reading = MSSQL_READING_PROCEDURES.contains(&name.as_str());
            (system && !reading && (!schema_qualified || parts.iter().any(|part| part == "sys" || part == "master" || part == "msdb" || part == "dbo")))
                .then(|| format!("`{name}` is a system procedure of the server (it can run programs, change the server's settings, accounts or jobs)"))
        }
        (ConnectionKind::Oracle, "CALL" | "EXEC" | "EXECUTE") | (ConnectionKind::Db2, "CALL") => {
            let (parts, _) = call_target(sql, statement, 1);
            let first = parts.first().map(String::as_str).unwrap_or_default();
            let package_call = parts.len() > 1 || kind == ConnectionKind::Db2;
            let system = match kind {
                ConnectionKind::Oracle => {
                    first == "sys" || first.starts_with("dbms_") || first.starts_with("utl_") || first.starts_with("owa_")
                }
                _ => matches!(first, "sysproc" | "sysibm" | "sysibmadm" | "sysfun" | "sysstat") || parts.last().is_some_and(|name| name.starts_with("admin_")),
            };
            (package_call && system).then(|| {
                format!(
                    "`{}` is a procedure of the server's own packages (it can run jobs, touch files, change accounts or the server's settings)",
                    parts.join(".")
                )
            })
        }
        // Every procedure of a catalog is the connector's own code (it changes the table's history, files, the source behind the
        // catalog), and `system.runtime.kill_query` ends another user's query: none of it is a plain change.
        (ConnectionKind::Trino, "CALL") => {
            let (parts, _) = call_target(sql, statement, 1);
            let name = if parts.is_empty() { "a procedure".to_owned() } else { format!("`{}`", parts.join(".")) };
            Some(format!("{name} is a procedure of a catalog (it can change data and files the statement does not show, or stop queries of the server)"))
        }
        _ => None,
    }
}

/// Why `sql` administers the server, its files, its accounts or its security, if it does (one
/// statement at a time; for SQL Server also the words of the whole text, since T-SQL needs no `;`).
pub fn danger(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> Option<String> {
    let table = match kind {
        ConnectionKind::Mssql => MSSQL,
        ConnectionKind::Oracle => ORACLE,
        ConnectionKind::Db2 => DB2,
        ConnectionKind::Firebird => FIREBIRD,
        ConnectionKind::Trino => TRINO,
        ConnectionKind::Cassandra => CASSANDRA,
        _ => return None,
    };
    let scan = tokens(sql, options);
    if scan.tokens.is_empty() {
        return None;
    }
    // An executable comment does not exist on these engines; a text that does not close is not read.
    if scan.unterminated {
        return None;
    }
    for statement in scan.tokens.split(|token| token.kind == SqlTokenKind::Semicolon) {
        let mut words = lead_words(sql, statement);
        // A batch's first statement follows its `BEGIN [UNLOGGED | COUNTER] BATCH` in the same piece.
        if kind == ConnectionKind::Cassandra && words.first().map(String::as_str) == Some("BEGIN") {
            let skip = if matches!(words.get(1).map(String::as_str), Some("UNLOGGED" | "COUNTER")) { 3 } else { 2 };
            words.drain(..skip.min(words.len()));
        }
        if let Some(pattern) = table.iter().find(|pattern| pattern_matches(pattern, &words)) {
            return Some(format!(
                "`{}` administers the server, its files, its accounts or its security",
                pattern.join(" ")
            ));
        }
        if let Some(reason) = procedure_danger(kind, sql, statement, &words) {
            return Some(reason);
        }
        if kind == ConnectionKind::Cassandra
            && statement.iter().any(|token| word_text(sql, token).as_deref() == Some("DELETE"))
        {
            return Some(CASSANDRA_DELETE.to_owned());
        }
    }
    if kind == ConnectionKind::Mssql {
        // No `;` between statements in T-SQL: a system procedure after a SELECT is still called.
        for token in &scan.tokens {
            let Some(word) = word_text(sql, token) else { continue };
            if word.starts_with("XP_") || word.starts_with("SP_OA") || matches!(word.as_str(), "SP_CONFIGURE" | "RECONFIGURE") {
                return Some(format!(
                    "`{}` is a system procedure of the server (it can run programs or change the server's settings)",
                    word.to_ascii_lowercase()
                ));
            }
        }
    }
    if kind == ConnectionKind::Firebird {
        if let Some(reason) = firebird_words(sql, &scan.tokens) {
            return Some(reason);
        }
    }
    if kind == ConnectionKind::Oracle {
        // `ORGANIZATION EXTERNAL`: a table that is a file on the server.
        let mut words = scan.tokens.iter().filter_map(|token| word_text(sql, token));
        let mut previous = String::new();
        for word in &mut words {
            if previous == "ORGANIZATION" && word == "EXTERNAL" {
                return Some("an external table reads a file of the server's machine".to_owned());
            }
            previous = word;
        }
    }
    None
}

/// The statement changes the session's own state in a way the agent tools keep to themselves
/// (Oracle `ALTER SESSION`, Db2 `CONNECT` / `TERMINATE`), as `SET` and `USE` do elsewhere.
pub fn changes_session(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> bool {
    if !matches!(kind, ConnectionKind::Oracle | ConnectionKind::Db2) {
        return false;
    }
    let scan = tokens(sql, options);
    let words = lead_words(sql, scan.tokens.as_slice());
    matches!(
        (kind, words.first().map(String::as_str), words.get(1).map(String::as_str)),
        (ConnectionKind::Oracle, Some("ALTER"), Some("SESSION"))
            | (ConnectionKind::Oracle, Some("CONNECT" | "DISCONNECT"), _)
            | (ConnectionKind::Db2, Some("CONNECT" | "TERMINATE" | "DISCONNECT"), _)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn danger_of(kind: ConnectionKind, sql: &str) -> Option<String> {
        danger(sql, kind, &kind.lex_options().unwrap())
    }

    #[test]
    fn server_administration_is_dangerous_on_each_engine() {
        use ConnectionKind::{Db2, Mssql, Oracle};
        for (kind, sql) in [
            (Mssql, "BACKUP DATABASE d TO DISK = 'x'"),
            (Mssql, "exec xp_cmdshell 'dir'"),
            (Mssql, "EXEC master.dbo.sp_configure 'show advanced options', 1"),
            (Mssql, "EXEC sp_executesql N'select 1'"),
            (Mssql, "EXEC ('DROP TABLE t')"),
            (Mssql, "EXEC @sql"),
            (Mssql, "SELECT 1 EXEC xp_cmdshell 'dir'"),
            (Mssql, "CREATE LOGIN x WITH PASSWORD = 'y'"),
            (Mssql, "GRANT SELECT ON t TO u"),
            (Mssql, "ALTER DATABASE d SET RECOVERY SIMPLE"),
            (Oracle, "ALTER SYSTEM KILL SESSION '1,2'"),
            (Oracle, "grant dba to scott"),
            (Oracle, "CREATE PUBLIC DATABASE LINK l CONNECT TO u IDENTIFIED BY p USING 't'"),
            (Oracle, "CREATE OR REPLACE DIRECTORY d AS '/tmp'"),
            (Oracle, "CALL dbms_scheduler.create_job('j')"),
            (Oracle, "CREATE TABLE t (a int) ORGANIZATION EXTERNAL (TYPE oracle_loader)"),
            (Db2, "CALL SYSPROC.ADMIN_CMD('EXPORT TO x OF DEL SELECT 1 FROM t')"),
            (Db2, "call admin_cmd('x')"),
            (Db2, "GRANT SELECT ON t TO u"),
            (Db2, "CREATE ROLE r"),
        ] {
            assert!(danger_of(kind, sql).is_some(), "{kind:?}: {sql}");
        }
    }

    #[test]
    fn trino_privileges_catalogs_and_calls_that_reach_beyond_the_query_are_dangerous() {
        for sql in [
            "GRANT SELECT ON t TO USER bob",
            "REVOKE SELECT ON t FROM USER bob",
            "DENY SELECT ON t TO USER bob",
            "CREATE ROLE r",
            "SET ROLE ALL",
            "CREATE CATALOG c USING memory",
            "DROP CATALOG c",
            "EXECUTE IMMEDIATE 'DROP TABLE t'",
            "CALL system.runtime.kill_query(query_id => 'x')",
            "CALL mysql.system.execute(query => 'DROP TABLE t')",
            "call EXECUTE(query => 'x')",
            "CALL iceberg.system.rollback_to_snapshot('s', 't', 1)",
            "CALL system.sync_partition_metadata('s', 't', 'FULL')",
            "call \"hive\".\"system\".\"drop_stats\"('s', 't')",
        ] {
            assert!(danger_of(ConnectionKind::Trino, sql).is_some(), "{sql}");
        }
        for sql in ["SELECT 1", "CREATE TABLE roles (a int)", "SELECT current_user"] {
            assert_eq!(danger_of(ConnectionKind::Trino, sql), None, "{sql}");
        }
    }

    #[test]
    fn cassandra_accounts_server_code_and_deletes_are_dangerous() {
        for sql in [
            "GRANT SELECT ON ks.t TO bob",
            "REVOKE ALL PERMISSIONS ON ks.t FROM bob",
            "CREATE ROLE r WITH LOGIN = true",
            "create or replace role r",
            "ALTER USER u WITH PASSWORD 'x'",
            "CREATE FUNCTION f(a int) RETURNS NULL ON NULL INPUT RETURNS int LANGUAGE java AS 'return a;'",
            "CREATE OR REPLACE AGGREGATE a(int) SFUNC f STYPE int",
            "DELETE FROM ks.t WHERE id = 1",
            "INSERT INTO ks.t (id) VALUES (1); DELETE FROM ks.t WHERE id = 1",
            "BEGIN BATCH DELETE FROM ks.t WHERE id = 1; APPLY BATCH",
            "BEGIN UNLOGGED BATCH DELETE v FROM ks.t WHERE id = 1; APPLY BATCH",
            "BEGIN BATCH USING TIMESTAMP 1 DELETE FROM t WHERE k = 1; APPLY BATCH",
            "BEGIN UNLOGGED BATCH USING TIMESTAMP 1 DELETE FROM t WHERE k = 1; APPLY BATCH",
            "BEGIN COUNTER BATCH USING TIMEOUT 5s DELETE FROM t WHERE k = 1; APPLY BATCH",
            "BEGIN BATCH USING TIMESTAMP 1 UPDATE t SET a = 1 WHERE k = 1; DELETE FROM t WHERE k = 2; APPLY BATCH",
            "begin batch using timestamp 1 delete from t where k = 1; apply batch",
            "/* x */ DELETE /* y */ FROM t WHERE k = 1",
            "CREATE SERVICE_LEVEL sl WITH shares = 100",
            "ALTER SERVICE_LEVEL sl WITH shares = 200",
            "ATTACH SERVICE_LEVEL sl TO bob",
            "DETACH SERVICE_LEVEL FROM bob",
            "create service level sl",
            "ATTACH SERVICE LEVEL sl TO bob",
            "DETACH SERVICE LEVEL FROM bob",
        ] {
            assert!(danger_of(ConnectionKind::Cassandra, sql).is_some(), "{sql}");
        }
        for sql in ["SELECT 1 FROM t", "CREATE TABLE roles (id int PRIMARY KEY)", "UPDATE t SET deleted = true WHERE id = 1", "SELECT 'DELETE FROM t' FROM t",
            "UPDATE t SET a = 'delete' WHERE id = 1",
            "UPDATE t SET a = $$ delete $$ WHERE id = 1",
            "-- delete\nSELECT * FROM t",
            "// delete\nSELECT * FROM t",
            "/* DELETE */ SELECT * FROM t",
            "BEGIN BATCH USING TIMESTAMP 1 UPDATE t SET a = 1 WHERE k = 1; APPLY BATCH",
            "SELECT \"delete\" FROM t",
            "LIST SERVICE_LEVEL sl",
            "LIST ALL SERVICE_LEVELS",
        ] {
            assert_eq!(danger_of(ConnectionKind::Cassandra, sql), None, "{sql}");
        }
    }

    #[test]
    fn firebird_accounts_roles_and_mappings_are_dangerous_in_every_spelling() {
        for sql in [
            "CREATE USER u PASSWORD 'x'",
            "ALTER USER u SET PASSWORD 'x'",
            "CREATE OR ALTER USER u PASSWORD 'x'",
            "create or alter user u password 'x'",
            "ALTER CURRENT USER SET PASSWORD 'x'",
            "DROP USER u",
            "CREATE MAPPING m USING PLUGIN WIN_SSPI FROM ANY USER TO USER",
            "CREATE GLOBAL MAPPING m USING PLUGIN WIN_SSPI FROM ANY USER TO USER",
            "CREATE OR ALTER MAPPING m USING PLUGIN WIN_SSPI FROM ANY USER TO USER",
            "CREATE OR ALTER GLOBAL MAPPING m USING PLUGIN WIN_SSPI FROM ANY USER TO USER",
            "ALTER MAPPING m USING PLUGIN WIN_SSPI FROM ANY USER TO USER",
            "ALTER GLOBAL MAPPING m USING PLUGIN WIN_SSPI FROM ANY USER TO USER",
            "DROP GLOBAL MAPPING m",
            "DROP MAPPING m",
            "SELECT 1 FROM rdb$database; CREATE OR ALTER USER u PASSWORD 'x'",
        ] {
            assert!(danger_of(ConnectionKind::Firebird, sql).is_some(), "{sql}");
        }
        // Ordinary routines and tables named like them are not.
        for sql in ["CREATE OR ALTER PROCEDURE p AS BEGIN END", "CREATE TABLE users (a INT)", "ALTER TABLE users ADD b INT", "SELECT CURRENT_USER FROM rdb$database"] {
            assert_eq!(danger_of(ConnectionKind::Firebird, sql), None, "{sql}");
        }
    }

    #[test]
    fn ordinary_work_is_not_dangerous() {
        use ConnectionKind::{Db2, Mssql, Oracle};
        for (kind, sql) in [
            (Mssql, "SELECT backup, restore FROM t"),
            (Mssql, "SELECT 'xp_cmdshell' AS note -- sp_configure"),
            (Mssql, "EXEC dbo.refresh_totals @year = 2024"),
            (Mssql, "EXEC sp_help 'dbo.t'"),
            (Mssql, "CREATE TABLE t (a int)"),
            (Mssql, "INSERT INTO t VALUES (1)"),
            (Oracle, "SELECT grant_date FROM t"),
            (Oracle, "CALL refresh_totals(2024)"),
            (Oracle, "CREATE TABLE t (a number)"),
            (Oracle, "UPDATE t SET a = 1 WHERE b = 2"),
            (Db2, "CALL myschema.refresh_totals(2024)"),
            (Db2, "CREATE TABLE t (a int)"),
            (Db2, "INSERT INTO t VALUES (1)"),
        ] {
            assert_eq!(danger_of(kind, sql), None, "{kind:?}: {sql}");
        }
    }

    #[test]
    fn session_statements_of_oracle_and_db2_are_session_state() {
        let on = |kind: ConnectionKind, sql: &str| changes_session(sql, kind, &kind.lex_options().unwrap());
        assert!(on(ConnectionKind::Oracle, "ALTER SESSION SET current_schema = x"));
        assert!(on(ConnectionKind::Db2, "CONNECT TO sample"));
        assert!(!on(ConnectionKind::Oracle, "ALTER TABLE t ADD c int"));
        assert!(!on(ConnectionKind::Mssql, "ALTER SESSION"));
    }
}
