//! CQL text: names, strings and the scripts a request carries. Nothing here touches the network.
//!
//! * Names the driver writes into a statement are always `"quoted"` (`""` inside); names it shows
//!   in rebuilt DDL are quoted only when CQL needs it ([`display_ident`]).
//! * [`split`] cuts a script with the kit's lexer ([`SqlLexOptions::cassandra`]) and keeps a
//!   `BEGIN [UNLOGGED | COUNTER] BATCH ... APPLY BATCH` together: the statements inside it end in
//!   `;` too, but it is one statement to the server.
//! * [`delete_scope`] reads the table and the columns a `DELETE` pins with `=`: a `DELETE` that does
//!   not pin the whole primary key removes more than one row (a partition, a range of it) or more
//!   than the row's cells, and needs the user's confirmation.

use engine_driver_kit::sql::{classify, Keyword, SqlLexOptions};
use std::ops::Range;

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

pub(crate) fn quoted(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    push_ident(&mut out, name);
    out
}

/// `"keyspace"."name"`.
pub(crate) fn qualified(keyspace: &str, name: &str) -> String {
    format!("{}.{}", quoted(keyspace), quoted(name))
}

/// A string literal: `'` doubled, nothing else is special in CQL.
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

/// The reserved words of CQL: a name spelled like one needs quotes.
const RESERVED: &[&str] = &[
    "add", "allow", "alter", "and", "apply", "asc", "authorize", "batch", "begin", "by", "columnfamily", "create",
    "delete", "desc", "describe", "drop", "entries", "execute", "from", "full", "grant", "if", "in", "index",
    "infinity", "insert", "into", "keyspace", "limit", "materialized", "modify", "nan", "norecursive", "not",
    "null", "of", "on", "or", "order", "primary", "rename", "replace", "revoke", "schema", "select", "set",
    "table", "to", "token", "truncate", "unlogged", "update", "use", "using", "view", "where", "with",
];

/// `name` as CQL writes it unquoted when it can, quoted when it cannot (an upper-case letter would
/// be folded, a reserved word or a name with other characters would not parse).
pub(crate) fn display_ident(name: &str) -> String {
    let simple = name
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_lowercase())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if simple && !RESERVED.contains(&name) {
        name.to_owned()
    } else {
        quoted(name)
    }
}

/// One statement of a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stmt {
    pub range: Range<usize>,
    pub kind: Kind,
    /// The statements a batch holds (the statement itself otherwise).
    pub parts: Vec<Range<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Select,
    Describe,
    /// `USE keyspace`, with the name as the server reads it.
    Use(Option<String>),
    Insert,
    Update,
    Delete,
    Batch,
    /// `LIST ROLES`, `LIST USERS`, `LIST PERMISSIONS`, `LIST ALL PERMISSIONS`: they read the accounts and grants and write nothing.
    List,
    /// `CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `GRANT` ... anything else.
    Other,
}

pub(crate) struct Script {
    pub statements: Vec<Stmt>,
    /// The classifier's first danger, over the statements as it cut them.
    pub danger: Option<&'static str>,
}

impl Script {
    /// Exactly one statement and it is a `SELECT`: the one thing that can be paged.
    pub(crate) fn pageable(&self) -> bool {
        matches!(self.statements.as_slice(), [only] if only.kind == Kind::Select)
    }

    /// Every statement is a plain read (`SELECT`, `DESCRIBE`, `LIST ROLES|USERS|PERMISSIONS`), or the script is one `USE`: a
    /// `USE` among other statements would change the keyspace the reads after it run in.
    pub(crate) fn reads_only(&self) -> bool {
        self.statements.iter().all(|statement| match statement.kind {
            Kind::Select | Kind::Describe | Kind::List => true,
            Kind::Use(_) => self.statements.len() == 1,
            _ => false,
        })
    }
}

fn first_words(sql: &str, range: &Range<usize>, count: usize) -> Vec<String> {
    tokens(&sql[range.clone()])
        .into_iter()
        .filter_map(|token| match token {
            Tok::Word(word) => Some(word),
            _ => None,
        })
        .take(count)
        .collect()
}

pub(crate) fn split(sql: &str) -> Script {
    let classification = classify(sql, &SqlLexOptions::cassandra());
    let mut statements: Vec<Stmt> = Vec::new();
    let mut open: Option<Stmt> = None;
    for statement in &classification.statements {
        let range = statement.range.clone();
        let words = first_words(sql, &range, 3);
        let word = |index: usize| words.get(index).map(String::as_str);
        if let Some(batch) = open.as_mut() {
            batch.range.end = range.end;
            batch.parts.push(range.clone());
            if word(0) == Some("apply") && word(1) == Some("batch") {
                statements.push(open.take().expect("a batch is open"));
            }
            continue;
        }
        if statement.keyword == Some(Keyword::Begin)
            && (word(1) == Some("batch") || (matches!(word(1), Some("unlogged" | "counter")) && word(2) == Some("batch")))
        {
            open = Some(Stmt {
                range: range.clone(),
                kind: Kind::Batch,
                parts: vec![range],
            });
            continue;
        }
        let kind = match statement.keyword {
            Some(Keyword::Select) => Kind::Select,
            Some(Keyword::Describe) => Kind::Describe,
            Some(Keyword::Use) => Kind::Use(use_target(&sql[range.clone()])),
            Some(Keyword::Insert) => Kind::Insert,
            Some(Keyword::Update) => Kind::Update,
            Some(Keyword::Delete) => Kind::Delete,
            _ if word(0) == Some("desc") => Kind::Describe,
            _ if word(0) == Some("list")
                && (matches!(word(1), Some("roles" | "users" | "permissions")) || (word(1) == Some("all") && word(2) == Some("permissions"))) =>
            {
                Kind::List
            }
            _ => Kind::Other,
        };
        statements.push(Stmt {
            parts: vec![range.clone()],
            range,
            kind,
        });
    }
    // A batch with no `APPLY BATCH` is the server's syntax error to report: it is sent as it is.
    statements.extend(open);
    Script {
        statements,
        danger: classification.danger.map(|danger| danger.reason),
    }
}

/// The keyspace `USE` names.
fn use_target(statement: &str) -> Option<String> {
    let mut words = tokens(statement).into_iter();
    words.next()?;
    match words.next()? {
        Tok::Word(name) | Tok::Ident(name) => Some(name),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------
// A small tokenizer, enough to read names out of one statement.
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tok {
    /// An unquoted word, lower-cased (a keyword, or a name as CQL folds it).
    Word(String),
    /// A `"quoted"` name, exactly.
    Ident(String),
    /// A string, number or anything that is a value.
    Value,
    Punct(char),
}

pub(crate) fn tokens(text: &str) -> Vec<Tok> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        match byte {
            b if b.is_ascii_whitespace() => at += 1,
            b'-' | b'/' if bytes.get(at + 1) == Some(&byte) => {
                while at < bytes.len() && bytes[at] != b'\n' && bytes[at] != b'\r' {
                    at += 1;
                }
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                at = text[at + 2..].find("*/").map_or(bytes.len(), |end| at + 2 + end + 2);
            }
            b'\'' => {
                at += 1;
                loop {
                    match bytes.get(at) {
                        None => break,
                        Some(b'\'') if bytes.get(at + 1) == Some(&b'\'') => at += 2,
                        Some(b'\'') => {
                            at += 1;
                            break;
                        }
                        Some(_) => at += 1,
                    }
                }
                out.push(Tok::Value);
            }
            b'$' if bytes.get(at + 1) == Some(&b'$') => {
                at = text[at + 2..].find("$$").map_or(bytes.len(), |end| at + 2 + end + 2);
                out.push(Tok::Value);
            }
            b'"' => {
                let mut name = String::new();
                at += 1;
                loop {
                    match bytes.get(at) {
                        None => break,
                        Some(b'"') if bytes.get(at + 1) == Some(&b'"') => {
                            name.push('"');
                            at += 2;
                        }
                        Some(b'"') => {
                            at += 1;
                            break;
                        }
                        Some(_) => {
                            let ch = text[at..].chars().next().expect("inside the text");
                            name.push(ch);
                            at += ch.len_utf8();
                        }
                    }
                }
                out.push(Tok::Ident(name));
            }
            b if b.is_ascii_digit() => {
                while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || matches!(bytes[at], b'.' | b'_')) {
                    at += 1;
                }
                out.push(Tok::Value);
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = at;
                while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
                    at += 1;
                }
                out.push(Tok::Word(text[start..at].to_ascii_lowercase()));
            }
            _ => {
                let ch = text[at..].chars().next().expect("inside the text");
                out.push(Tok::Punct(ch));
                at += ch.len_utf8();
            }
        }
    }
    out
}

/// The statements only CQL has that need the user's confirmation, on top of the classifier's
/// (`DROP`, `TRUNCATE`, `ALTER`, `GRANT`, `REVOKE`, `UPDATE` and `DELETE` without `WHERE`): the ones
/// that create a keyspace or change who can log in.
pub(crate) fn extra_danger(statement: &str) -> Option<&'static str> {
    let words: Vec<Tok> = tokens(statement).into_iter().take(3).collect();
    let word = |index: usize| match words.get(index) {
        Some(Tok::Word(word)) => Some(word.as_str()),
        _ => None,
    };
    if word(0) != Some("create") {
        return None;
    }
    // `CREATE [OR REPLACE] ROLE`, `CREATE [IF NOT EXISTS] KEYSPACE` read the same from the third word on.
    let kind = if word(1) == Some("or") || word(1) == Some("if") { word(2) } else { word(1) };
    match kind {
        Some("keyspace" | "schema") => Some("CREATE KEYSPACE adds a keyspace to the cluster"),
        Some("role" | "user") => Some("CREATE ROLE changes who can log in"),
        _ => None,
    }
}

/// What a `DELETE` names: its table and the columns its `WHERE` pins with `=`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeleteScope {
    pub keyspace: Option<String>,
    pub table: String,
    pub pinned: Vec<String>,
}

fn name_of(token: &Tok) -> Option<&str> {
    match token {
        Tok::Word(name) | Tok::Ident(name) => Some(name),
        _ => None,
    }
}

/// The tokens of a statement without a batch header in front: the first statement of a batch is
/// `BEGIN [UNLOGGED | COUNTER] BATCH [USING TIMESTAMP n] <statement>`.
pub(crate) fn without_batch_header(tokens: &[Tok]) -> &[Tok] {
    if tokens.first() != Some(&Tok::Word("begin".into())) {
        return tokens;
    }
    let Some(batch) = tokens.iter().position(|token| *token == Tok::Word("batch".into())) else {
        return tokens;
    };
    let mut rest = &tokens[batch + 1..];
    if rest.first() == Some(&Tok::Word("using".into())) && rest.get(1) == Some(&Tok::Word("timestamp".into())) {
        rest = rest.get(3..).unwrap_or_default();
    }
    rest
}

/// Every `DELETE` of a script (one inside a batch too) with the keyspace it runs in: the one its
/// table names, else the session's at that point of the script. `session` is the keyspace before
/// the script; each `USE` changes it for the statements after it (`None` when it names none the
/// driver can read). `Err`: a `DELETE ... WHERE` the reader cannot make sense of.
pub(crate) fn delete_targets(
    sql: &str,
    script: &Script,
    session: Option<&str>,
) -> Result<Vec<(Option<String>, DeleteScope)>, &'static str> {
    let mut current = session.map(str::to_owned);
    let mut found = Vec::new();
    for statement in &script.statements {
        if let Kind::Use(target) = &statement.kind {
            current.clone_from(target);
            continue;
        }
        for part in &statement.parts {
            let text = &sql[part.clone()];
            let all = tokens(text);
            if without_batch_header(&all).first() != Some(&Tok::Word("delete".into())) {
                continue;
            }
            match delete_scope(text) {
                Some(scope) => found.push((scope.keyspace.clone().or_else(|| current.clone()), scope)),
                None if all.contains(&Tok::Word("where".into())) => {
                    return Err("a DELETE the driver cannot read removes rows it cannot name");
                }
                None => {}
            }
        }
    }
    Ok(found)
}

/// `None`: the text is not a `DELETE ... FROM table ... WHERE ...` this reader understands (the
/// caller treats that as a delete that pins nothing).
pub(crate) fn delete_scope(statement: &str) -> Option<DeleteScope> {
    let all = tokens(statement);
    let tokens = without_batch_header(&all);
    if tokens.first() != Some(&Tok::Word("delete".into())) {
        return None;
    }
    // The first `FROM` outside parentheses and brackets (the selection can hold `m['from']`: a string).
    let mut depth = 0_i32;
    let mut from = None;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Tok::Punct('(' | '[') => depth += 1,
            Tok::Punct(')' | ']') => depth -= 1,
            Tok::Word(word) if word == "from" && depth == 0 => {
                from = Some(index);
                break;
            }
            _ => {}
        }
    }
    let mut at = from? + 1;
    let first = name_of(tokens.get(at)?)?.to_owned();
    at += 1;
    let (keyspace, table) = if tokens.get(at) == Some(&Tok::Punct('.')) {
        let table = name_of(tokens.get(at + 1)?)?.to_owned();
        at += 2;
        (Some(first), table)
    } else {
        (None, first)
    };
    let where_at = tokens[at..]
        .iter()
        .position(|token| *token == Tok::Word("where".into()))?
        + at
        + 1;
    // Split the clause at the top-level `AND`; a relation `col = value` or `(a, b) = (..)` pins its columns.
    let mut pinned = Vec::new();
    let mut depth = 0_i32;
    let mut relation: Vec<&Tok> = Vec::new();
    let mut finish = |relation: &mut Vec<&Tok>| {
        match relation.as_slice() {
            [column, Tok::Punct('='), ..] => {
                if let Some(name) = name_of(column) {
                    pinned.push(name.to_owned());
                }
            }
            [Tok::Punct('('), rest @ ..] => {
                if let Some(close) = rest.iter().position(|token| **token == Tok::Punct(')')) {
                    if rest.get(close + 1) == Some(&&Tok::Punct('=')) {
                        pinned.extend(rest[..close].iter().filter_map(|token| name_of(token)).map(str::to_owned));
                    }
                }
            }
            _ => {}
        }
        relation.clear();
    };
    for token in &tokens[where_at..] {
        match token {
            Tok::Punct('(' | '[' | '{') => depth += 1,
            Tok::Punct(')' | ']' | '}') => depth -= 1,
            Tok::Word(word) if depth == 0 && word == "and" => {
                finish(&mut relation);
                continue;
            }
            // `IF EXISTS` / `IF col = v` end the clause.
            Tok::Word(word) if depth == 0 && word == "if" => break,
            _ => {}
        }
        relation.push(token);
    }
    finish(&mut relation);
    Some(DeleteScope { keyspace, table, pinned })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_strings_are_quoted_by_doubling() {
        assert_eq!(quoted("a\"b"), "\"a\"\"b\"");
        assert_eq!(qualified("My Space", "t"), "\"My Space\".\"t\"");
        assert_eq!(string_literal("it's"), "'it''s'");
        // A backslash is an ordinary character.
        assert_eq!(string_literal("a\\"), "'a\\'");
    }

    #[test]
    fn display_names_are_quoted_only_when_cql_needs_it() {
        assert_eq!(display_ident("orders_2"), "orders_2");
        assert_eq!(display_ident("Orders"), "\"Orders\"");
        assert_eq!(display_ident("order"), "\"order\"");
        assert_eq!(display_ident("2fa"), "\"2fa\"");
        assert_eq!(display_ident("a b"), "\"a b\"");
        assert_eq!(display_ident("key"), "key");
    }

    #[test]
    fn a_batch_is_one_statement() {
        let sql = "USE ks; BEGIN BATCH INSERT INTO t (a) VALUES (1); DELETE FROM t WHERE a = 2; APPLY BATCH; SELECT * FROM t";
        let script = split(sql);
        let kinds: Vec<&Kind> = script.statements.iter().map(|statement| &statement.kind).collect();
        assert_eq!(kinds, [&Kind::Use(Some("ks".into())), &Kind::Batch, &Kind::Select]);
        let batch = &script.statements[1];
        // The statement that opens the batch carries its first statement.
        assert_eq!(batch.parts.len(), 3);
        let text = sql[batch.range.clone()].trim();
        assert!(text.starts_with("BEGIN BATCH") && text.ends_with("APPLY BATCH"), "{text}");
        let unlogged = split("BEGIN UNLOGGED BATCH INSERT INTO t (a) VALUES (1); APPLY BATCH;");
        assert_eq!(unlogged.statements.len(), 1);
        let counter = split("BEGIN COUNTER BATCH UPDATE t SET c = c + 1 WHERE a = 1; APPLY BATCH");
        assert_eq!(counter.statements.len(), 1);
        assert_eq!(counter.statements[0].kind, Kind::Batch);
        // No `APPLY BATCH`: the server reports it.
        assert_eq!(split("BEGIN BATCH INSERT INTO t (a) VALUES (1);").statements.len(), 1);
    }

    #[test]
    fn only_a_single_select_is_pageable_and_reads_are_told_apart() {
        assert!(split("SELECT * FROM t").pageable());
        assert!(split("select * from t;").pageable());
        assert!(!split("SELECT 1 FROM t; SELECT 2 FROM t").pageable());
        assert!(!split("INSERT INTO t (a) VALUES (1)").pageable());
        assert!(!split("DESCRIBE TABLE t").pageable());
        assert!(split("DESCRIBE TABLE t").reads_only());
        assert!(split("DESC TABLE t").reads_only());
        assert!(split("USE ks").reads_only());
        // `LIST ROLES`, `USERS` and `PERMISSIONS` only read the accounts.
        for list in ["LIST ROLES", "list roles of bob NORECURSIVE", "LIST USERS", "LIST PERMISSIONS", "LIST ALL PERMISSIONS ON ks.t OF bob", "/* x */ LIST ROLES;"] {
            assert!(split(list).reads_only(), "{list}");
            assert!(!split(list).pageable(), "{list}");
        }
        assert!(split("SELECT 1 FROM t; LIST ROLES").reads_only());
        for other in ["LIST", "LIST ALL", "LIST SERVICE_LEVEL x", "LIST ROLES; DROP TABLE t", "LIST ROLES; USE ks", "GRANT SELECT ON ks.t TO bob", "SELECT 1 FROM t; LIST ROLES; TRUNCATE t"] {
            assert!(!split(other).reads_only(), "{other}");
        }
        // A `USE` in a script moves the keyspace of the statements after it: not a plain read.
        assert!(!split("USE ks; SELECT * FROM t").reads_only());
        assert!(!split("SELECT * FROM t; USE ks").reads_only());
        assert!(split("SELECT 1 FROM t; DESCRIBE TABLE t").reads_only());
        assert!(!split("SELECT * FROM t; INSERT INTO t (a) VALUES (1)").reads_only());
        assert!(!split("TRUNCATE t").reads_only());
        assert!(!split("BEGIN BATCH APPLY BATCH").reads_only());
    }

    #[test]
    fn the_classifier_dangers_apply_to_cql() {
        assert!(split("TRUNCATE ks.t").danger.is_some());
        assert!(split("DROP TABLE ks.t").danger.is_some());
        assert!(split("DROP KEYSPACE ks").danger.is_some());
        assert!(split("ALTER TABLE ks.t DROP c").danger.is_some());
        assert!(split("SELECT * FROM t // DROP TABLE t").danger.is_none());
        assert!(split("INSERT INTO t (a) VALUES ('DROP TABLE t; --')").danger.is_none());
        assert!(split("INSERT INTO t (a) VALUES ($$x; DROP TABLE t$$)").danger.is_none());
    }

    #[test]
    fn creating_a_keyspace_or_a_role_needs_confirmation() {
        assert!(extra_danger("CREATE KEYSPACE k WITH replication = {'class': 'SimpleStrategy'}").is_some());
        assert!(extra_danger("create keyspace if not exists k with replication = {}").is_some());
        assert!(extra_danger("CREATE ROLE r WITH LOGIN = true").is_some());
        assert!(extra_danger("CREATE USER u WITH PASSWORD 'x'").is_some());
        assert!(extra_danger("CREATE TABLE t (a int PRIMARY KEY)").is_none());
        assert!(extra_danger("CREATE INDEX i ON t (a)").is_none());
        assert!(extra_danger("INSERT INTO t (a) VALUES ('CREATE ROLE')").is_none());
    }

    #[test]
    fn use_names_the_keyspace_as_the_server_reads_it() {
        let target = |sql: &str| match split(sql).statements.remove(0).kind {
            Kind::Use(name) => name,
            other => panic!("{other:?}"),
        };
        assert_eq!(target("USE Shop"), Some("shop".into()));
        assert_eq!(target("USE \"Shop\";"), Some("Shop".into()));
        assert_eq!(target("use \"a\"\"b\""), Some("a\"b".into()));
    }

    #[test]
    fn a_delete_runs_in_the_keyspace_a_use_before_it_set() {
        let targets = |sql: &str, session: Option<&str>| {
            let script = split(sql);
            delete_targets(sql, &script, session)
                .unwrap()
                .into_iter()
                .map(|(keyspace, scope)| (keyspace, scope.table))
                .collect::<Vec<_>>()
        };
        let at = |keyspace: Option<&str>, table: &str| (keyspace.map(str::to_owned), table.to_owned());
        assert_eq!(targets("DELETE FROM t WHERE a = 1", Some("ks1")), [at(Some("ks1"), "t")]);
        // The `USE` of the script wins over the session's keyspace, for what follows it only.
        assert_eq!(
            targets("DELETE FROM t WHERE a = 1; USE ks2; DELETE FROM t WHERE a = 1; USE \"Ks3\"; DELETE FROM u WHERE a = 1", Some("ks1")),
            [at(Some("ks1"), "t"), at(Some("ks2"), "t"), at(Some("Ks3"), "u")]
        );
        // A table that names its keyspace is not moved by it.
        assert_eq!(targets("USE ks2; DELETE FROM ks9.t WHERE a = 1", Some("ks1")), [at(Some("ks9"), "t")]);
        // No keyspace known: none is guessed.
        assert_eq!(targets("DELETE FROM t WHERE a = 1", None), [at(None, "t")]);
        assert_eq!(targets("USE; DELETE FROM t WHERE a = 1", Some("ks1")), [at(None, "t")]);
        // In a batch too, and a read in between is not a delete.
        assert_eq!(
            targets("USE ks2; SELECT * FROM t; BEGIN BATCH INSERT INTO t (a) VALUES (1); DELETE FROM t WHERE a = 2; APPLY BATCH", Some("ks1")),
            [at(Some("ks2"), "t")]
        );
        let sql = "DELETE FROM WHERE a = 1";
        assert!(delete_targets(sql, &split(sql), Some("ks")).is_err());
    }

    #[test]
    fn a_delete_pins_the_columns_its_where_compares_with_equals() {
        let scope = |sql: &str| delete_scope(sql).unwrap_or_else(|| panic!("{sql}"));
        let one = scope("DELETE FROM ks.t WHERE a = 1 AND b = 'x and y'");
        assert_eq!(one.keyspace.as_deref(), Some("ks"));
        assert_eq!(one.table, "t");
        assert_eq!(one.pinned, ["a", "b"]);
        let cols = scope("DELETE c, m['from'] FROM \"Ks\".\"T\" USING TIMESTAMP 5 WHERE \"A\" = 1 IF EXISTS");
        assert_eq!((cols.keyspace.as_deref(), cols.table.as_str()), (Some("Ks"), "T"));
        assert_eq!(cols.pinned, ["A"]);
        // A range or `IN` pins nothing; a tuple pins its columns.
        assert_eq!(scope("DELETE FROM t WHERE a = 1 AND b > 2").pinned, ["a"]);
        assert_eq!(scope("DELETE FROM t WHERE a IN (1, 2)").pinned, Vec::<String>::new());
        assert_eq!(scope("DELETE FROM t WHERE a = 1 AND (b, c) = (1, 2)").pinned, ["a", "b", "c"]);
        assert_eq!(scope("DELETE FROM t WHERE a = 1 -- AND b = 2\n AND c = 3").pinned, ["a", "c"]);
        assert_eq!(scope("DELETE FROM t WHERE a = f(1, 2) AND b = 3").pinned, ["a", "b"]);
        assert_eq!(scope("BEGIN BATCH USING TIMESTAMP 5 DELETE FROM t WHERE a = 1").pinned, ["a"]);
        assert!(delete_scope("DELETE FROM t").is_none());
        assert!(delete_scope("UPDATE t SET a = 1 WHERE b = 2").is_none());
    }
}
