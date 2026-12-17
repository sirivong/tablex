//! Pure SQL text helpers: identifier and literal quoting, the top-level keyword scan behind
//! server-side paging, and the Trino-only dangerous statements. Nothing here touches the network.
//!
//! Which statements are pageable or dangerous is decided by `engine_driver_kit::sql::classify`
//! (the Trino lexer options); this module only answers "can this *single pure read* take a
//! trailing `OFFSET n ROWS LIMIT m`?" and adds the few statements Trino has that the generic
//! classifier does not know.

use std::fmt::Write;

/// Appends `name` as a `"`-quoted identifier (`"` doubled).
pub(crate) fn push_ident(out: &mut String, name: &str) {
    out.push('"');
    for ch in name.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
}

/// `"catalog"."schema"."table"`; a part that is `None` or empty is left out together with
/// everything before it that would then name the wrong thing, so a table is never qualified
/// by a schema without its catalog.
pub(crate) fn qualified(catalog: Option<&str>, schema: Option<&str>, table: &str) -> String {
    let mut out = String::new();
    let catalog = catalog.filter(|catalog| !catalog.is_empty());
    let schema = schema.filter(|schema| !schema.is_empty());
    if let (Some(catalog), Some(schema)) = (catalog, schema) {
        push_ident(&mut out, catalog);
        out.push('.');
        push_ident(&mut out, schema);
        out.push('.');
    } else if let Some(schema) = schema {
        push_ident(&mut out, schema);
        out.push('.');
    }
    push_ident(&mut out, table);
    out
}

/// A string literal: `'` doubled, nothing else is special in Trino. For text the driver itself
/// puts in a statement (a name in a catalog query, a value it has already validated).
pub(crate) fn string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
    out
}

/// Top-level clauses that stop a trailing `OFFSET`/`LIMIT` from being appended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Scan {
    /// `LIMIT`, `OFFSET` or `FETCH` outside parentheses: another one appended after them would
    /// be a syntax error (or change the query).
    pub paging: bool,
}

impl Scan {
    pub(crate) fn accepts_limit(&self) -> bool {
        !self.paging
    }
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

/// Index just past the quoted run starting at `start` (a doubled quote is an escaped quote).
fn skip_quoted(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
            } else {
                return index + 1;
            }
        } else {
            index += 1;
        }
    }
    bytes.len()
}

/// Scans one statement (no allocation), reading quotes and comments as Trino does.
pub(crate) fn scan(statement: &str) -> Scan {
    let bytes = statement.as_bytes();
    let mut result = Scan::default();
    let mut depth = 0_usize;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                // A line comment ends at a line feed or a carriage return.
                index = bytes[index..]
                    .iter()
                    .position(|byte| matches!(byte, b'\n' | b'\r'))
                    .map_or(bytes.len(), |end| index + end + 1);
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = statement[index + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |end| index + 2 + end + 2);
            }
            b'\'' | b'"' => index = skip_quoted(bytes, index),
            b'(' => {
                depth += 1;
                index += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                index += 1;
            }
            byte if is_word(byte) => {
                let start = index;
                while index < bytes.len() && is_word(bytes[index]) {
                    index += 1;
                }
                let word = &bytes[start..index];
                if depth == 0
                    && ["limit", "offset", "fetch"]
                        .iter()
                        .any(|keyword| word.eq_ignore_ascii_case(keyword.as_bytes()))
                {
                    result.paging = true;
                }
            }
            _ => index += 1,
        }
    }
    result
}

/// `statement` (one pure `SELECT`/`WITH`) with `OFFSET`/`LIMIT` appended, fetching one row more
/// than `limit` so the caller can tell whether the result continues. Call only when
/// [`Scan::accepts_limit`].
pub(crate) fn with_limit(statement: &str, offset: u64, limit: u64) -> String {
    let mut out = String::with_capacity(statement.len() + 40);
    out.push_str(statement);
    // A newline first: the statement may end in a `-- comment`. Saturating: `limit + 1` must
    // not wrap for absurd page sizes. Trino reads `OFFSET` before `LIMIT`.
    out.push('\n');
    if offset > 0 {
        let _ = write!(out, "OFFSET {offset} ROWS ");
    }
    let _ = write!(out, "LIMIT {}", limit.saturating_add(1));
    out
}

/// The first `count` words of `statement`, comments skipped.
fn leading_words(statement: &str, count: usize) -> Vec<&str> {
    let mut words = Vec::new();
    let mut rest = statement;
    while words.len() < count {
        rest = rest.trim_start();
        if let Some(comment) = rest.strip_prefix("--") {
            rest = comment.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, after)| after);
        } else {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            if end == 0 {
                break;
            }
            words.push(&rest[..end]);
            rest = &rest[end..];
        }
    }
    words
}

/// Statements the driver cannot honour, with why: the session's user cannot be switched (the
/// protocol carries it in headers this driver does not send), and running on as the original user
/// would hand the user more rights than the switch meant to leave them.
pub(crate) fn unsupported(statement: &str) -> Option<&'static str> {
    let words = leading_words(statement, 3);
    let is = |index: usize, keyword: &str| {
        words.get(index).is_some_and(|word| word.eq_ignore_ascii_case(keyword))
    };
    ((is(0, "set") || is(0, "reset")) && is(1, "session") && is(2, "authorization")).then_some(
        "SET SESSION AUTHORIZATION is not supported: the Trino driver cannot switch the user of a session",
    )
}

/// Statements Trino has that `engine_driver_kit::sql::classify` does not know to be dangerous.
/// `statement` is one statement's text. Returns the reason shown with
/// `query.confirmation_required`.
pub(crate) fn extra_danger(statement: &str) -> Option<&'static str> {
    let words = leading_words(statement, 4);
    let is = |index: usize, keyword: &str| {
        words.get(index).is_some_and(|word| word.eq_ignore_ascii_case(keyword))
    };
    if is(0, "call") {
        return Some("CALL runs a procedure, which may change data or the cluster");
    }
    if is(0, "execute") {
        return Some("EXECUTE runs a statement that cannot be checked here");
    }
    if is(0, "deny") {
        return Some("DENY changes who may use database objects");
    }
    if is(0, "create") && is(1, "or") && is(2, "replace") && is(3, "table") {
        return Some("CREATE OR REPLACE TABLE replaces the table and all its rows");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_and_literals_are_escaped() {
        assert_eq!(qualified(Some("my cat"), Some("s\"x"), "t"), "\"my cat\".\"s\"\"x\".\"t\"");
        assert_eq!(qualified(None, None, "t"), "\"t\"");
        assert_eq!(qualified(Some(""), Some("s"), "t"), "\"s\".\"t\"");
        // A catalog alone does not name a schema: the table stays unqualified.
        assert_eq!(qualified(Some("c"), None, "t"), "\"t\"");
        assert_eq!(string_literal("a'b\\c"), "'a''b\\c'");
        assert_eq!(string_literal(""), "''");
    }

    #[test]
    fn limit_is_appended_only_to_statements_that_take_it() {
        for sql in [
            "SELECT 1",
            "SELECT a FROM t WHERE b = 'limit' ORDER BY a",
            "SELECT * FROM (SELECT * FROM t LIMIT 5) AS x",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "SELECT \"limit\", \"offset\" FROM t -- limit 1",
            "SELECT 1 /* fetch first 2 rows only */",
            "SELECT 'it''s a limit' FROM t",
            "SELECT 1 AS limit_",
        ] {
            assert!(scan(sql).accepts_limit(), "{sql}");
        }
        for sql in [
            "SELECT * FROM t LIMIT 10",
            "SELECT * FROM t limit 10",
            "SELECT * FROM t OFFSET 5 ROWS FETCH FIRST 3 ROWS ONLY",
            "SELECT * FROM t ORDER BY a OFFSET 5",
            "SELECT 1 -- c\r\nLIMIT 1",
        ] {
            assert!(!scan(sql).accepts_limit(), "{sql}");
        }
        // A carriage return ends a line comment, so what follows it is code.
        assert!(!scan("SELECT 1 -- c\rLIMIT 1").accepts_limit());
    }

    #[test]
    fn with_limit_adds_a_lookahead_row_and_survives_trailing_comments() {
        assert_eq!(with_limit("SELECT 1", 0, 10), "SELECT 1\nLIMIT 11");
        assert_eq!(
            with_limit("SELECT 1 -- c", 20, 10),
            "SELECT 1 -- c\nOFFSET 20 ROWS LIMIT 11"
        );
        assert_eq!(
            with_limit("SELECT 1", 0, u64::MAX),
            format!("SELECT 1\nLIMIT {}", u64::MAX)
        );
    }

    #[test]
    fn trino_only_statements_are_flagged() {
        assert!(extra_danger("CALL").is_some());
        assert!(extra_danger("call").is_some());
        assert!(extra_danger("EXECUTE").is_some());
        assert!(extra_danger("deny").is_some());
        assert_eq!(extra_danger("SELECT"), None);
        assert_eq!(extra_danger("INSERT"), None);
        assert_eq!(extra_danger("PREPARE"), None);
    }

    #[test]
    fn a_session_authorization_switch_is_refused() {
        for sql in [
            "SET SESSION AUTHORIZATION alice",
            "reset  session\nauthorization",
            "/* x */ set session authorization 'bob'",
        ] {
            assert!(unsupported(sql).is_some(), "{sql}");
        }
        for sql in ["SET SESSION query_max_run_time = '5m'", "SET ROLE admin", "SELECT 'SET SESSION AUTHORIZATION x'"] {
            assert_eq!(unsupported(sql), None, "{sql}");
        }
    }

    #[test]
    fn create_or_replace_table_needs_a_confirmation() {
        for sql in [
            "CREATE OR REPLACE TABLE t AS SELECT 1",
            "create  or\n replace\ttable t (a int)",
            "-- hi\n/* x */ CREATE /* y */ OR REPLACE TABLE t AS SELECT 1",
        ] {
            assert!(extra_danger(sql).is_some(), "{sql}");
        }
        for sql in [
            "CREATE TABLE t (a int)",
            "CREATE TABLE IF NOT EXISTS t (a int)",
            "CREATE OR REPLACE VIEW v AS SELECT 1",
            "SELECT 'CREATE OR REPLACE TABLE t'",
            "CREATE OR REPLACE",
        ] {
            assert_eq!(extra_danger(sql), None, "{sql}");
        }
    }
}
