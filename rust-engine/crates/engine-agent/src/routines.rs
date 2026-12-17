//! Stored routines, triggers, events and rules: where one starts, where its body ends, and what the
//! body does. A routine runs later (when it is called, or when its trigger, event or rule fires)
//! and nobody is asked then, so creating one that holds a dangerous statement is as dangerous as
//! running the statement, and the statements of its body are judged as the top-level statements
//! they are.
//!
//! * [`mysql_header`] reads the header of a MySQL / MariaDB `CREATE ... PROCEDURE|FUNCTION|TRIGGER|
//!   EVENT` **by position** (a table with a column named `event` is not a routine).
//! * [`statement_ranges`] splits a script like the drivers do, except that the `;` inside the
//!   `BEGIN ... END` body of such a routine is not a split point.
//! * [`text_danger`] looks for a dangerous statement in a body.
//! * [`danger`] is the verdict for a whole text.

use std::ops::Range;

use engine_driver_kit::psql;
use engine_driver_kit::sql::{classify, tokens, SqlLexOptions, SqlToken, SqlTokenKind};

use crate::classify::classify_sql;
use crate::ports::ConnectionKind;

/// What a MySQL / MariaDB `CREATE` makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Routine {
    Procedure,
    Function,
    Trigger,
    Event,
}

impl Routine {
    fn name(self) -> &'static str {
        match self {
            Self::Procedure => "procedure",
            Self::Function => "function",
            Self::Trigger => "trigger",
            Self::Event => "event",
        }
    }
}

/// The upper-cased bare word at `at`.
fn word(sql: &str, tokens: &[SqlToken], at: usize) -> Option<String> {
    tokens
        .get(at)
        .filter(|token| token.kind == SqlTokenKind::Word)
        .map(|token| sql[token.range.clone()].to_ascii_uppercase())
}

/// The token at `at` is this single punctuation byte.
fn symbol(sql: &str, tokens: &[SqlToken], at: usize, byte: u8) -> bool {
    tokens
        .get(at)
        .is_some_and(|token| token.kind == SqlTokenKind::Other && sql.as_bytes()[token.range.start] == byte)
}

/// The index after `DEFINER = user` at `at` (`'u'@'h'`, `CURRENT_USER`, `CURRENT_USER()`).
fn after_definer(sql: &str, tokens: &[SqlToken], at: usize) -> Option<usize> {
    if !symbol(sql, tokens, at + 1, b'=') {
        return None;
    }
    let mut at = at + 2;
    tokens.get(at)?;
    let current = word(sql, tokens, at).as_deref() == Some("CURRENT_USER");
    at += 1;
    if current && tokens.get(at).map(|token| token.kind) == Some(SqlTokenKind::Open) {
        at += 1;
        if tokens.get(at).map(|token| token.kind) == Some(SqlTokenKind::Close) {
            at += 1;
        }
    } else if symbol(sql, tokens, at, b'@') {
        at += 2;
    }
    Some(at)
}

/// The header `CREATE [OR REPLACE] [DEFINER = user] [SQL SECURITY DEFINER|INVOKER] [AGGREGATE]
/// PROCEDURE|FUNCTION|TRIGGER|EVENT` at the start of `tokens` (one statement, as the driver cut it),
/// and the index of the token after the keyword.
pub fn mysql_header(sql: &str, tokens: &[SqlToken]) -> Option<(Routine, usize)> {
    let w = |at: usize| word(sql, tokens, at);
    if w(0).as_deref() != Some("CREATE") {
        return None;
    }
    let mut at = 1;
    if w(at).as_deref() == Some("OR") && w(at + 1).as_deref() == Some("REPLACE") {
        at += 2;
    }
    loop {
        match w(at).as_deref() {
            Some("DEFINER") => at = after_definer(sql, tokens, at)?,
            Some("SQL")
                if w(at + 1).as_deref() == Some("SECURITY")
                    && matches!(w(at + 2).as_deref(), Some("DEFINER" | "INVOKER")) =>
            {
                at += 3;
            }
            Some("AGGREGATE") => at += 1,
            Some("PROCEDURE") => return Some((Routine::Procedure, at + 1)),
            Some("FUNCTION") => return Some((Routine::Function, at + 1)),
            Some("TRIGGER") => return Some((Routine::Trigger, at + 1)),
            Some("EVENT") => return Some((Routine::Event, at + 1)),
            _ => return None,
        }
    }
}

/// The tokens of `sql` that lie in `range`.
fn within<'a>(all: &'a [SqlToken], range: &Range<usize>) -> &'a [SqlToken] {
    let start = all.partition_point(|token| token.range.start < range.start);
    let length = all[start..].partition_point(|token| token.range.end <= range.end);
    &all[start..start + length]
}

/// A name token: a bare word or a quoted identifier.
fn is_name(tokens: &[SqlToken], at: usize) -> bool {
    tokens.get(at).is_some_and(|token| matches!(token.kind, SqlTokenKind::Word | SqlTokenKind::Quoted))
}

/// The index after a (possibly `schema.`-qualified) name at `at`.
fn after_name(sql: &str, tokens: &[SqlToken], at: usize) -> Option<usize> {
    if !is_name(tokens, at) {
        return None;
    }
    let mut at = at + 1;
    while symbol(sql, tokens, at, b'.') && is_name(tokens, at + 1) {
        at += 2;
    }
    Some(at)
}

/// The index after the balanced parentheses that open at `at`.
fn after_parentheses(tokens: &[SqlToken], at: usize) -> Option<usize> {
    if tokens.get(at)?.kind != SqlTokenKind::Open {
        return None;
    }
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(at) {
        match token.kind {
            SqlTokenKind::Open => depth += 1,
            SqlTokenKind::Close => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Words of the type a function `RETURNS`.
const TYPE_WORDS: &[&str] = &[
    "INT", "INTEGER", "BIGINT", "SMALLINT", "TINYINT", "MEDIUMINT", "DECIMAL", "DEC", "NUMERIC", "FIXED",
    "FLOAT", "DOUBLE", "REAL", "PRECISION", "BIT", "BOOL", "BOOLEAN", "SERIAL", "CHAR", "VARCHAR", "NCHAR",
    "NVARCHAR", "NATIONAL", "CHARACTER", "VARYING", "TEXT", "TINYTEXT", "MEDIUMTEXT", "LONGTEXT", "BINARY",
    "VARBINARY", "BLOB", "TINYBLOB", "MEDIUMBLOB", "LONGBLOB", "DATE", "TIME", "DATETIME", "TIMESTAMP", "YEAR",
    "JSON", "ENUM", "SET", "UNSIGNED", "SIGNED", "ZEROFILL", "ASCII", "UNICODE", "BYTE", "GEOMETRY", "POINT",
    "LINESTRING", "POLYGON", "UUID", "INET4", "INET6",
];

/// The index of the first token of the body of a routine whose header keyword ends just before
/// `at`, or `None` when the header is not of the documented shape (then nothing is merged and the
/// text is split as the driver does):
/// * `PROCEDURE name (params) [characteristic ...] body`;
/// * `FUNCTION name (params) RETURNS type [characteristic ...] body`, a characteristic being
///   `COMMENT 'x'`, `LANGUAGE SQL`, `[NOT] DETERMINISTIC`, `CONTAINS SQL`, `NO SQL`, `READS SQL
///   DATA`, `MODIFIES SQL DATA` or `SQL SECURITY DEFINER|INVOKER`;
/// * `TRIGGER name BEFORE|AFTER INSERT|UPDATE|DELETE ON table FOR EACH ROW [FOLLOWS|PRECEDES name] body`;
/// * `EVENT name ON SCHEDULE ... DO body`.
fn body_start(sql: &str, tokens: &[SqlToken], routine: Routine, at: usize) -> Option<usize> {
    let w = |at: usize| word(sql, tokens, at);
    let is = |at: usize, name: &str| w(at).as_deref() == Some(name);
    let mut at = at;
    if is(at, "IF") && is(at + 1, "NOT") && is(at + 2, "EXISTS") {
        at += 3;
    }
    at = after_name(sql, tokens, at)?;
    match routine {
        Routine::Procedure | Routine::Function => {
            at = after_parentheses(tokens, at)?;
            if routine == Routine::Function {
                if !is(at, "RETURNS") {
                    return None;
                }
                at += 1;
                let type_from = at;
                loop {
                    if w(at).is_some_and(|name| TYPE_WORDS.contains(&name.as_str())) {
                        at += 1;
                    } else if tokens.get(at).is_some_and(|token| token.kind == SqlTokenKind::Open) && at > type_from {
                        at = after_parentheses(tokens, at)?;
                    } else if is(at, "CHARSET") || is(at, "COLLATE") || (is(at, "CHARACTER") && is(at + 1, "SET")) {
                        at += if is(at, "CHARACTER") { 2 } else { 1 };
                        if !is_name(tokens, at) {
                            return None;
                        }
                        at += 1;
                    } else {
                        break;
                    }
                }
                if at == type_from {
                    return None;
                }
            }
            // The characteristics, in any order.
            loop {
                let step = if (is(at, "COMMENT") && tokens.get(at + 1).is_some_and(|token| token.kind == SqlTokenKind::Quoted))
                    || (is(at, "LANGUAGE") && is(at + 1, "SQL"))
                    || (is(at, "NOT") && is(at + 1, "DETERMINISTIC"))
                    || ((is(at, "CONTAINS") || is(at, "NO")) && is(at + 1, "SQL"))
                {
                    2
                } else if is(at, "DETERMINISTIC") {
                    1
                } else if ((is(at, "READS") || is(at, "MODIFIES")) && is(at + 1, "SQL") && is(at + 2, "DATA"))
                    || (is(at, "SQL") && is(at + 1, "SECURITY") && (is(at + 2, "DEFINER") || is(at + 2, "INVOKER")))
                {
                    3
                } else {
                    break;
                };
                at += step;
            }
            Some(at)
        }
        Routine::Trigger => {
            if !(is(at, "BEFORE") || is(at, "AFTER")) || !(is(at + 1, "INSERT") || is(at + 1, "UPDATE") || is(at + 1, "DELETE")) || !is(at + 2, "ON") {
                return None;
            }
            at = after_name(sql, tokens, at + 3)?;
            if !(is(at, "FOR") && is(at + 1, "EACH") && is(at + 2, "ROW")) {
                return None;
            }
            at += 3;
            if is(at, "FOLLOWS") || is(at, "PRECEDES") {
                at = after_name(sql, tokens, at + 1)?;
            }
            Some(at)
        }
        Routine::Event => {
            let mut depth = 0usize;
            (at..tokens.len()).find_map(|index| {
                match tokens[index].kind {
                    SqlTokenKind::Open => depth += 1,
                    SqlTokenKind::Close => depth = depth.saturating_sub(1),
                    _ => {}
                }
                (depth == 0 && is(index, "DO")).then_some(index + 1)
            })
        }
    }
}

/// Statements that hold no block: once one starts, nothing else in its piece opens a block (`SELECT
/// CASE WHEN 1 THEN begin ELSE 0 END` has a column named `begin`, not a block).
const SIMPLE_STARTS: &[&str] = &[
    "SELECT", "SET", "INSERT", "UPDATE", "DELETE", "REPLACE", "RETURN", "CALL", "DO", "SIGNAL", "RESIGNAL",
    "OPEN", "FETCH", "CLOSE", "LEAVE", "ITERATE", "GET", "WITH",
];

/// The statements a routine body may start a piece with. A piece that starts with anything else
/// (`COMMIT`, `USE`, `LOCK`, `SHUTDOWN`, `DROP`, ...) is not part of a body this crate merges: the
/// text is split as the driver does, so every such statement is judged on its own, and a text that
/// holds more than one is refused. Unknown means not merged.
const BODY_STARTS: &[&str] = &[
    "BEGIN", "END", "DECLARE", "SET", "SELECT", "INSERT", "UPDATE", "DELETE", "REPLACE", "IF", "ELSEIF", "ELSE",
    "CASE", "WHEN", "LOOP", "REPEAT", "UNTIL", "WHILE", "FOR", "LEAVE", "ITERATE", "RETURN", "CALL", "SIGNAL",
    "RESIGNAL", "GET", "OPEN", "FETCH", "CLOSE", "WITH", "DO",
];

/// Where the action of a `DECLARE { EXIT | CONTINUE | UNDO } HANDLER FOR condition [, ...] action`
/// of this piece starts: after the conditions (`SQLEXCEPTION`, `SQLWARNING`, `NOT FOUND`, `SQLSTATE
/// [VALUE] 'x'`, a number, a condition name).
fn handler_action(sql: &str, tokens: &[SqlToken]) -> Option<usize> {
    let w = |at: usize| word(sql, tokens, at);
    let handler = (2..tokens.len()).find(|&at| {
        w(at).as_deref() == Some("HANDLER")
            && matches!(w(at - 1).as_deref(), Some("EXIT" | "CONTINUE" | "UNDO"))
            && w(at - 2).as_deref() == Some("DECLARE")
            && w(at + 1).as_deref() == Some("FOR")
    })?;
    let mut at = handler + 2;
    loop {
        match w(at).as_deref() {
            Some("NOT") if w(at + 1).as_deref() == Some("FOUND") => at += 2,
            Some("SQLSTATE") => {
                at += 1;
                if w(at).as_deref() == Some("VALUE") {
                    at += 1;
                }
                at += 1;
            }
            Some(_) => at += 1,
            None if tokens.get(at).is_some_and(|token| token.kind == SqlTokenKind::Number) => at += 1,
            None => return None,
        }
        if tokens.get(at).is_some_and(|token| token.kind == SqlTokenKind::Comma) {
            at += 1;
        } else {
            return Some(at);
        }
    }
}

/// Whether the token at `at` of `piece` (one `;`-separated statement of a body) starts a statement:
/// the start of the piece (or of the body, `body`), after `THEN`, `ELSE`, `DO`, `LOOP`, `REPEAT`,
/// `BEGIN` (and a rule's `ALSO` / `INSTEAD`), after a label's colon, and the action of a handler.
fn starts_statement(sql: &str, piece: &[SqlToken], at: usize, body: Option<usize>, action: Option<usize>) -> bool {
    if at == 0 || body == Some(at) || action == Some(at) {
        return true;
    }
    let previous = at - 1;
    word(sql, piece, previous)
        .is_some_and(|prev| matches!(prev.as_str(), "THEN" | "ELSE" | "DO" | "LOOP" | "REPEAT" | "BEGIN" | "ALSO" | "INSTEAD"))
        || (symbol(sql, piece, previous, b':')
            && !symbol(sql, piece, at, b'=')
            && previous > 0
            && word(sql, piece, previous - 1).is_some())
}

/// How the block depth of a compound routine body changes over one statement of the driver's cut.
///
/// `first`: the statement is the routine's own, and `from` is where its body starts (see
/// [`body_start`]); otherwise `from` is 0. Block openers (`BEGIN`, `CASE`, `IF`, `LOOP`, `WHILE`,
/// `REPEAT`, `FOR`) count only where a statement starts ([`starts_statement`]), never in a
/// statement that holds no block ([`SIMPLE_STARTS`]), and an empty `BEGIN [NOT ATOMIC] END` opens
/// nothing. `END` closes only as the first token of a statement (or `END REPEAT`); an `END` in the
/// middle of a statement closes a `CASE` expression of that statement.
fn block_depth(sql: &str, tokens: &[SqlToken], from: usize, first: bool, mut depth: usize) -> usize {
    let w = |at: usize| word(sql, tokens, at);
    if !first && depth > 0 && w(0).as_deref() == Some("END") {
        return depth - 1;
    }
    let body = first.then_some(from);
    let action = handler_action(sql, tokens);
    let mut parentheses = 0usize;
    // `CASE` words that are not statements (an expression), and `CASE` statements counted here:
    // a bare `END` in the middle of a statement closes an expression first.
    let (mut case_expressions, mut case_here) = (0usize, 0usize);
    let mut simple = false;
    for at in from..tokens.len() {
        match tokens[at].kind {
            SqlTokenKind::Open => parentheses += 1,
            SqlTokenKind::Close => parentheses = parentheses.saturating_sub(1),
            _ => {}
        }
        let name = w(at);
        let name = name.as_deref();
        let starts = parentheses == 0 && starts_statement(sql, tokens, at, body, action);
        if starts && name.is_some_and(|name| SIMPLE_STARTS.contains(&name)) {
            simple = true;
        }
        if simple {
            continue;
        }
        let statement_end = |index: usize| matches!(w(index).as_deref(), Some("IF" | "LOOP" | "WHILE" | "REPEAT" | "CASE" | "FOR"));
        // `UNTIL cond END REPEAT` closes in the middle of a statement.
        if name == Some("END") && w(at + 1).as_deref() == Some("REPEAT") && at > from {
            depth = depth.saturating_sub(1);
            continue;
        }
        if name == Some("END") && at > from && !statement_end(at + 1) {
            if case_expressions > 0 {
                case_expressions -= 1;
            } else if case_here > 0 {
                case_here -= 1;
                depth = depth.saturating_sub(1);
            }
            continue;
        }
        if parentheses > 0 {
            continue;
        }
        if name == Some("CASE") && !starts {
            case_expressions += 1;
            continue;
        }
        let opens = match name {
            Some("BEGIN") => {
                // `BEGIN [NOT ATOMIC] END`: nothing in it.
                let next = if w(at + 1).as_deref() == Some("NOT") && w(at + 2).as_deref() == Some("ATOMIC") { at + 3 } else { at + 1 };
                starts && w(next).as_deref() != Some("END")
            }
            Some("CASE" | "LOOP" | "WHILE" | "REPEAT" | "FOR") => starts,
            Some("IF") => {
                starts
                    && tokens.get(at + 1).map(|token| token.kind) != Some(SqlTokenKind::Open)
                    && !matches!(w(at + 1).as_deref(), Some("NOT" | "EXISTS"))
            }
            _ => false,
        };
        if opens {
            if name == Some("CASE") {
                case_here += 1;
            }
            depth += 1;
        }
    }
    depth
}

/// The statements of a text, as byte ranges, and why a routine in it was not read as one.
pub struct Split {
    pub ranges: Vec<Range<usize>>,
    /// A routine whose body holds a statement that is not allowed there (see [`BODY_STARTS`]): the
    /// text is split as the driver does, and the reason is the refusal's words.
    pub refused: Option<String>,
}

/// The statements of `sql` as byte ranges, the way the drivers split them, except that on MySQL and
/// MariaDB the `;` inside the `BEGIN ... END` body of a `CREATE PROCEDURE|FUNCTION|TRIGGER|EVENT`
/// is not a split point (the server reads the whole text as one statement; the driver's splitter
/// does not know compound statements). The routine is recognised only by its header at the start of
/// a statement ([`mysql_header`]) and its body only where it starts ([`body_start`]), the blocks are
/// counted by [`block_depth`], and a piece is merged only if it starts with a statement a body may
/// start with ([`BODY_STARTS`]). A text that does not close cleanly, or holds anything else, is
/// split as the driver does.
pub fn split(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> Split {
    if kind == ConnectionKind::Firebird {
        // The one reader the driver and the app use: a PSQL block holds its `;`, `SET TERM` is a command of the script.
        let ranges = psql::units(sql, options).into_iter().map(|unit| unit.range).collect();
        return Split { ranges, refused: None };
    }
    let classification = classify(sql, options);
    let ranges: Vec<Range<usize>> = classification.statements.iter().map(|statement| statement.range.clone()).collect();
    if kind == ConnectionKind::Cassandra {
        return Split { ranges: cql_batches(sql, ranges, options), refused: None };
    }
    if !matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb)
        || ranges.len() < 2
        || !sql.to_ascii_lowercase().contains("begin")
    {
        return Split { ranges, refused: None };
    }
    let scan = tokens(sql, options);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    let mut depth = 0usize;
    for range in &ranges {
        let own = within(&scan.tokens, range);
        if depth == 0 {
            merged.push(range.clone());
            let Some((routine, after)) = mysql_header(sql, own) else { continue };
            // Only a body that starts with a block can hold a `;`.
            if let Some(mut start) = body_start(sql, own, routine, after) {
                // A label before the block: `lbl: BEGIN`.
                if word(sql, own, start).is_some() && symbol(sql, own, start + 1, b':') {
                    start += 2;
                }
                if matches!(word(sql, own, start).as_deref(), Some("BEGIN" | "CASE" | "IF" | "LOOP" | "WHILE" | "REPEAT" | "FOR")) {
                    depth = block_depth(sql, own, start, true, 0);
                }
            }
        } else {
            let labelled = word(sql, own, 0).is_some() && symbol(sql, own, 1, b':');
            let lead = word(sql, own, if labelled { 2 } else { 0 });
            if !labelled && !lead.as_deref().is_some_and(|lead| BODY_STARTS.contains(&lead)) {
                let shown = lead.unwrap_or_else(|| "a statement".to_owned());
                return Split {
                    ranges,
                    refused: Some(format!(
                        "routine body with a {shown} statement (a routine body may hold only SELECT, SET, INSERT, UPDATE, DELETE, REPLACE, CALL, blocks and flow control; COMMIT, ROLLBACK, START TRANSACTION, USE, LOCK, DDL and the like are not allowed there)"
                    )),
                };
            }
            if let Some(last) = merged.last_mut() {
                last.end = range.end;
            }
            depth = block_depth(sql, own, 0, false, depth);
        }
    }
    if depth == 0 {
        Split { ranges: merged, refused: None }
    } else {
        Split { ranges, refused: None }
    }
}

/// Cassandra: a `BEGIN [UNLOGGED | COUNTER] BATCH ... APPLY BATCH` is one statement (the driver runs it as one), so its `;` are
/// not split points. A batch that is never closed is left split.
fn cql_batches(sql: &str, ranges: Vec<Range<usize>>, options: &SqlLexOptions) -> Vec<Range<usize>> {
    let scan = tokens(sql, options);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    let mut open: Option<usize> = None;
    for (index, range) in ranges.iter().enumerate() {
        let own = within(&scan.tokens, range);
        let first = word(sql, own, 0);
        let second = word(sql, own, 1);
        let third = word(sql, own, 2);
        match open {
            None => {
                merged.push(range.clone());
                let batch = second.as_deref() == Some("BATCH") || (matches!(second.as_deref(), Some("UNLOGGED" | "COUNTER")) && third.as_deref() == Some("BATCH"));
                if first.as_deref() == Some("BEGIN") && batch {
                    open = Some(index);
                }
            }
            Some(_) => {
                if let Some(last) = merged.last_mut() {
                    last.end = range.end;
                }
                if first.as_deref() == Some("APPLY") && second.as_deref() == Some("BATCH") {
                    open = None;
                }
            }
        }
    }
    if open.is_some() {
        ranges
    } else {
        merged
    }
}

/// [`split`]'s ranges.
pub fn statement_ranges(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> Vec<Range<usize>> {
    split(sql, kind, options).ranges
}

/// Words that start a statement that [`classify_sql`] may call dangerous.
const DANGER_STARTS: &[&str] = &[
    "DROP", "TRUNCATE", "ALTER", "DELETE", "UPDATE", "GRANT", "REVOKE", "MERGE", "CREATE", "RENAME", "REASSIGN",
];

/// Whether the `DELETE`, `UPDATE` or `GRANT` at `at` of `piece` is part of another clause and not a
/// statement. Only exact shapes count (a word before it is not enough: `no`, `after` and `for`
/// can be names, as in `FOLLOWS no DELETE FROM items` or `HANDLER FOR after TRUNCATE t`):
/// * `ON DELETE|UPDATE` + `CASCADE`, `RESTRICT`, `SET`, `NO ACTION`, `CURRENT_TIMESTAMP`... (a
///   foreign key, a column's default), or `TO` (a PostgreSQL rule's event);
/// * `BEFORE|AFTER|OR|OF DELETE|UPDATE` + `ON`, `OR`, `OF` (the event of a trigger);
/// * `DUPLICATE KEY UPDATE`, `FOR [NO KEY] UPDATE` ending a `SELECT`, `WITH GRANT OPTION`;
/// * PostgreSQL `ON CONFLICT ... DO UPDATE SET`;
/// * `THEN UPDATE|DELETE` of a `MERGE` that starts a statement of the piece (judged as a whole).
fn part_of_a_clause(sql: &str, piece: &[SqlToken], at: usize, kind: ConnectionKind) -> bool {
    let w = |index: usize| word(sql, piece, index);
    let before = |back: usize| at.checked_sub(back).and_then(w);
    let name = w(at).unwrap_or_default();
    let next = w(at + 1);
    let next = next.as_deref();
    let before1 = before(1);
    match (name.as_str(), before1.as_deref()) {
        ("GRANT", Some("WITH")) => next == Some("OPTION"),
        ("DELETE" | "UPDATE", Some("ON")) => matches!(
            next,
            Some("CASCADE" | "RESTRICT" | "SET" | "NO" | "TO" | "CURRENT_TIMESTAMP" | "NOW" | "LOCALTIME" | "LOCALTIMESTAMP")
        ),
        ("DELETE" | "UPDATE", Some("BEFORE" | "AFTER" | "OR" | "OF")) => matches!(next, Some("ON" | "OR" | "OF")),
        ("UPDATE", Some("KEY")) => {
            before(2).as_deref() == Some("DUPLICATE") || (before(2).as_deref() == Some("NO") && before(3).as_deref() == Some("FOR"))
        }
        ("UPDATE", Some("FOR")) => matches!(next, None | Some("OF" | "NOWAIT" | "SKIP" | "WAIT")),
        ("UPDATE", Some("DO")) => {
            kind == ConnectionKind::PostgreSql && next == Some("SET") && (0..at).any(|index| w(index).as_deref() == Some("CONFLICT"))
        }
        // Only PostgreSQL has `MERGE`; elsewhere `merge` is a name (a label, a column) and a `THEN
        // UPDATE` is a statement.
        ("DELETE" | "UPDATE", Some("THEN")) if kind == ConnectionKind::PostgreSql => (0..at).any(|index| {
            w(index).as_deref() == Some("MERGE")
                && w(index + 1).as_deref() == Some("INTO")
                && (index == 0
                    || matches!(
                        index.checked_sub(1).and_then(w).as_deref(),
                        Some("BEGIN" | "THEN" | "ELSE" | "LOOP")
                    ))
        }),
        _ => false,
    }
}

/// Statements of a PostgreSQL body that administer the server or the files, judged at a statement
/// start by [`classify_sql`].
const PG_ADMIN_STARTS: &[&str] = &["LOAD", "SECURITY", "CHECKPOINT", "IMPORT"];

/// The first dangerous statement in `text`, the body of a routine or the action of a rule: every
/// `;`-separated piece is looked at from each word that can start a dangerous statement (so `BEGIN
/// DELETE FROM t`, `IF x THEN DROP TABLE t` and `LOOP TRUNCATE t` are found, not only a statement at
/// the start of a piece), and judged by [`classify_sql`] itself, the one rule for a statement at the
/// top level. On MySQL and MariaDB the statement that starts after `BEGIN`, `THEN`, `ELSE`, `DO`, a
/// label or a handler is judged whatever its first word is, so a verb that is not on the list of
/// plain ones (`FLUSH`, `KILL`, `SHUTDOWN`, ...) is found too. `skip`: tokens at the start that are
/// the header, not a statement; `body`: where the body of the first piece starts.
pub fn text_danger(text: &str, kind: ConnectionKind, options: &SqlLexOptions, skip: usize, body: Option<usize>) -> Option<String> {
    let mysql = matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb);
    let scan = tokens(text, options);
    let all = &scan.tokens;
    let mut from = 0;
    while from <= all.len() {
        let to = all[from..]
            .iter()
            .position(|token| token.kind == SqlTokenKind::Semicolon)
            .map_or(all.len(), |position| from + position);
        let piece = &all[from..to];
        let action = handler_action(text, piece);
        for (at, token) in piece.iter().enumerate() {
            if from + at < skip || token.kind != SqlTokenKind::Word {
                continue;
            }
            let name = text[token.range.clone()].to_ascii_uppercase();
            let starts = starts_statement(text, piece, at, body.filter(|_| from == 0), action);
            let labelled = symbol(text, piece, at + 1, b':');
            let candidate = (DANGER_STARTS.contains(&name.as_str()) && !part_of_a_clause(text, piece, at, kind))
                || (starts
                    && !labelled
                    && if mysql { !BODY_STARTS.contains(&name.as_str()) } else { PG_ADMIN_STARTS.contains(&name.as_str()) });
            if !candidate {
                continue;
            }
            let end = piece.last().map_or(token.range.end, |last| last.range.end);
            let suffix = &text[token.range.start..end];
            if !DANGER_STARTS.contains(&name.as_str()) {
                // Judged only for the verb it starts with.
                if verb_danger(suffix, kind, options).is_some() {
                    return Some(format!("`{name}` in a routine body is not an ordinary data or schema change"));
                }
                continue;
            }
            if let Some(reason) = classify_sql(suffix, kind, options).danger {
                return Some(reason);
            }
        }
        from = to + 1;
    }
    None
}

/// What a MySQL or MariaDB routine body may not hold, found where a statement starts: `COMMIT`,
/// `ROLLBACK`, `START TRANSACTION`, `SAVEPOINT`, `RELEASE`, `USE`, `LOCK`, `UNLOCK` and `XA` change
/// the session or the connection's transaction, which a statement at the top level may not do.
pub fn forbidden_in_body(sql: &str, options: &SqlLexOptions) -> Option<String> {
    let scan = tokens(sql, options);
    let all = &scan.tokens;
    let mut routine = None;
    let mut from = 0;
    while from <= all.len() {
        let to = all[from..]
            .iter()
            .position(|token| token.kind == SqlTokenKind::Semicolon)
            .map_or(all.len(), |position| from + position);
        let piece = &all[from..to];
        let mut body = None;
        if routine.is_none() {
            if let Some((kind, after)) = mysql_header(sql, piece) {
                routine = Some(kind);
                body = body_start(sql, piece, kind, after);
            }
        }
        if routine.is_some() {
            let action = handler_action(sql, piece);
            for at in 0..piece.len() {
                let Some(name) = word(sql, piece, at) else { continue };
                if matches!(
                    name.as_str(),
                    "COMMIT" | "ROLLBACK" | "START" | "SAVEPOINT" | "RELEASE" | "USE" | "LOCK" | "UNLOCK" | "XA"
                ) && at > 0
                    && starts_statement(sql, piece, at, body, action)
                {
                    return Some(format!("{name} in a routine body"));
                }
                // The first piece's own start is the header.
            }
            if body.is_none() && from > 0 {
                // A later piece: its first word is a statement start (`at == 0` above is not checked
                // for the header piece only).
                if let Some(name) = word(sql, piece, 0) {
                    if matches!(name.as_str(), "COMMIT" | "ROLLBACK" | "START" | "SAVEPOINT" | "RELEASE" | "USE" | "LOCK" | "UNLOCK" | "XA") {
                        return Some(format!("{name} in a routine body"));
                    }
                }
            }
        }
        from = to + 1;
    }
    None
}

/// `reason` as the verdict for a routine body: said once, even when the statement is itself a
/// routine that said it already.
pub fn in_body(what: &str, reason: String) -> String {
    if reason.contains("holds a dangerous statement") {
        reason
    } else {
        format!("the {what} body holds a dangerous statement: {reason}")
    }
}

/// Why `sql` is dangerous for what it makes fire or run later, if it is: a MySQL / MariaDB routine,
/// trigger or event (an event always is: it runs on a schedule of its own); a PostgreSQL event
/// trigger (it fires on its own on every DDL command), and a rule whose action is dangerous.
pub fn danger(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> Option<String> {
    let scan = tokens(sql, options);
    match kind {
        ConnectionKind::MySql | ConnectionKind::MariaDb => {
            for range in statement_ranges(sql, kind, options) {
                let own = within(&scan.tokens, &range);
                let Some((routine, _)) = mysql_header(sql, own) else { continue };
                if routine == Routine::Event {
                    return Some(
                        "CREATE EVENT runs on a schedule of its own, and nobody is asked each time it does".to_owned(),
                    );
                }
                // Where the body starts, so a statement that is the whole body is judged too.
                let own_range = within(&scan.tokens, &range);
                let body = mysql_header(sql, own_range).and_then(|(routine, after)| body_start(sql, own_range, routine, after));
                if let Some(reason) = text_danger(&sql[range.clone()], kind, options, 1, body) {
                    return Some(in_body(routine.name(), reason));
                }
            }
            None
        }
        ConnectionKind::PostgreSql => {
            for piece in scan.tokens.split(|token| token.kind == SqlTokenKind::Semicolon) {
                let w = |at: usize| word(sql, piece, at);
                let at = if w(1).as_deref() == Some("OR") && w(2).as_deref() == Some("REPLACE") { 3 } else { 1 };
                if w(0).as_deref() != Some("CREATE") {
                    continue;
                }
                match (w(at).as_deref(), w(at + 1).as_deref()) {
                    (Some("EVENT"), Some("TRIGGER")) => {
                        return Some("CREATE EVENT TRIGGER fires by itself on every DDL command, and nobody is asked each time".to_owned());
                    }
                    (Some("RULE"), _) => {
                        // `... DO [ALSO | INSTEAD] action | (action; action)`: the actions run on every
                        // statement on the table.
                        let mut depth = 0usize;
                        let action = piece.iter().enumerate().find_map(|(index, token)| {
                            match token.kind {
                                SqlTokenKind::Open => depth += 1,
                                SqlTokenKind::Close => depth = depth.saturating_sub(1),
                                _ => {}
                            }
                            (depth == 0 && w(index).as_deref() == Some("DO")).then_some(index + 1)
                        });
                        if let Some(first) = action.and_then(|index| piece.get(index)) {
                            let end = piece.last().map_or(first.range.end, |last| last.range.end);
                            if let Some(reason) = text_danger(&sql[first.range.start..end], kind, options, 0, None) {
                                return Some(format!("the rule's action is dangerous: {reason}"));
                            }
                        }
                    }
                    _ => {}
                }
            }
            crate::functions::routine_danger(sql, options)
        }
        ConnectionKind::Firebird => firebird_danger(sql, options),
        _ => None,
    }
}

/// Firebird: an `EXECUTE BLOCK` runs its body now, and a procedure, function, trigger or package with a body runs it later, when
/// it is called or fires. Either way the whole body is judged, every statement of it, as the top-level statement it is
/// ([`text_danger`]); the header (up to the `AS` that opens the body) is not a statement.
fn firebird_danger(sql: &str, options: &SqlLexOptions) -> Option<String> {
    for unit in psql::units(sql, options) {
        if !unit.compound {
            continue;
        }
        let text = &sql[unit.range];
        let scan = tokens(text, options);
        let mut parentheses = 0usize;
        let body = scan.tokens.iter().position(|token| {
            match token.kind {
                SqlTokenKind::Open => parentheses += 1,
                SqlTokenKind::Close => parentheses = parentheses.saturating_sub(1),
                _ => {}
            }
            parentheses == 0 && token.kind == SqlTokenKind::Word && text[token.range.clone()].eq_ignore_ascii_case("AS")
        });
        let Some(body) = body else { continue };
        if let Some(reason) = text_danger(text, ConnectionKind::Firebird, options, body + 1, None) {
            let what = if word(text, &scan.tokens, 0).as_deref() == Some("EXECUTE") { "block" } else { "routine" };
            return Some(in_body(what, reason));
        }
    }
    None
}

/// Verbs of MySQL / MariaDB that are plain writes, or that something else judges (the session and
/// transaction words are refused by their own rule, `DROP` and the like are dangerous by theirs).
const MYSQL_VERBS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "REPLACE", "CREATE", "ALTER", "DROP", "TRUNCATE", "GRANT", "REVOKE", "RENAME",
    "CALL", "WITH", "SELECT", "VALUES", "TABLE", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "ANALYZE", "OPTIMIZE",
    "CHECK", "REPAIR", "CHECKSUM", "BEGIN", "END", "DECLARE", "IF", "ELSEIF", "ELSE", "CASE", "WHEN", "LOOP",
    "REPEAT", "UNTIL", "WHILE", "FOR", "LEAVE", "ITERATE", "RETURN", "SIGNAL", "RESIGNAL", "GET", "OPEN",
    "FETCH", "CLOSE",
];

/// The same for PostgreSQL.
const PG_VERBS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "CREATE", "ALTER", "DROP", "TRUNCATE", "GRANT", "REVOKE", "COMMENT",
    "CALL", "WITH", "SELECT", "VALUES", "TABLE", "SHOW", "EXPLAIN", "COPY", "VACUUM", "ANALYZE", "ANALYSE",
    "REINDEX", "CLUSTER", "REFRESH", "NOTIFY", "REASSIGN",
];

/// What `CREATE` may make as a plain write.
const MYSQL_CREATES: &[&str] = &["TABLE", "INDEX", "VIEW", "TRIGGER", "PROCEDURE", "FUNCTION", "DATABASE", "SCHEMA", "SEQUENCE"];
const PG_CREATES: &[&str] = &[
    "TABLE", "INDEX", "VIEW", "MATERIALIZED", "SEQUENCE", "SCHEMA", "TYPE", "DOMAIN", "TRIGGER", "FUNCTION",
    "PROCEDURE", "RULE", "POLICY", "STATISTICS", "COLLATION", "FOREIGN", "DATABASE",
];
/// Words that may come between `CREATE` and what it makes.
const CREATE_MODIFIERS: &[&str] = &[
    "OR", "REPLACE", "TEMPORARY", "TEMP", "UNIQUE", "FULLTEXT", "SPATIAL", "UNLOGGED", "GLOBAL", "LOCAL", "RECURSIVE",
    "CONSTRAINT", "AGGREGATE", "TRUSTED", "PROCEDURAL", "ONLINE",
];

/// Whether the statement whose tokens are `own` (starting with the verb `verb`) is one an agent may
/// run as a plain write on `kind`. **An allowlist:** any verb that is not named is not plain.
fn verb_is_plain(kind: ConnectionKind, sql: &str, own: &[SqlToken], verb: &str) -> bool {
    let mysql = matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb);
    if crate::classify::SQL_SESSION_WORDS.contains(&verb) {
        return true;
    }
    if !(if mysql { MYSQL_VERBS } else { PG_VERBS }).contains(&verb) {
        return false;
    }
    if verb != "CREATE" {
        return true;
    }
    let creates = if mysql { MYSQL_CREATES } else { PG_CREATES };
    // A routine, trigger or event: an event is never plain.
    if mysql {
        if let Some((routine, _)) = mysql_header(sql, own) {
            return routine != Routine::Event;
        }
    }
    // What is made: the first word that is not a modifier (a view's `ALGORITHM = x`, `DEFINER = u@h`
    // and `SQL SECURITY x` are looked past; a name that is one of these words has to be quoted).
    let mut at = 1;
    loop {
        let Some(name) = word(sql, own, at) else { return false };
        if CREATE_MODIFIERS.contains(&name.as_str()) {
            at += 1;
        } else if mysql && name == "DEFINER" {
            let Some(next) = after_definer(sql, own, at) else { return false };
            at = next;
        } else if mysql
            && ((name == "ALGORITHM" && symbol(sql, own, at + 1, b'='))
                || (name == "SQL" && word(sql, own, at + 1).as_deref() == Some("SECURITY")))
        {
            at += 3;
        } else {
            break;
        }
    }
    let Some(object) = word(sql, own, at) else { return false };
    if object == "FOREIGN" {
        // A foreign table (judged further for `file_fdw`), not a data wrapper.
        return word(sql, own, at + 1).as_deref() == Some("TABLE");
    }
    if !mysql && object == "TYPE" {
        // `AS ENUM (...)` and `AS (...)` name no function; a base type (`(INPUT = f, ...)`) and `AS
        // RANGE (SUBTYPE_DIFF = f)` do, and the server calls them with its own rights.
        return after_name(sql, own, at + 1)
            .is_some_and(|index| word(sql, own, index).as_deref() == Some("AS") && word(sql, own, index + 1).as_deref() != Some("RANGE"));
    }
    creates.contains(&object.as_str())
}

/// The verb of a statement that is not on the list of plain ones, as a danger: on MySQL, MariaDB
/// and PostgreSQL a write is plain only when its first word is `INSERT`, `UPDATE`, `DELETE`, `CREATE`
/// of a table, view, index, trigger, routine, ... and the other statements of ordinary work (see
/// [`MYSQL_VERBS`], [`PG_VERBS`]). `SHUTDOWN`, `KILL`, `FLUSH`, `PURGE`, `INSTALL`, `CHANGE MASTER`,
/// `XA`, `HANDLER`, `LOAD`, `CREATE USER|ROLE|SERVER|EXTENSION|...` and everything unknown are
/// dangerous (the server, the files or the accounts are not an agent's to change unasked).
pub fn verb_danger(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> Option<String> {
    if !matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb | ConnectionKind::PostgreSql) {
        return None;
    }
    let classification = classify(sql, options);
    let scan = tokens(sql, options);
    for range in statement_ranges(sql, kind, options) {
        let Some(driver) = classification.statements.iter().find(|statement| statement.range.start == range.start) else {
            continue;
        };
        if driver.read_only || driver.wraps_statement {
            continue;
        }
        let own = within(&scan.tokens, &range);
        let Some(verb) = word(sql, own, 0) else { continue };
        if !verb_is_plain(kind, sql, own, &verb) {
            return Some(if verb == "CREATE" {
                "this CREATE makes something that is not a table, view, index, trigger, routine or the like: an account, extension, server, operator, aggregate, type with functions or other server-wide object".to_owned()
            } else {
                format!("`{verb}` is not an ordinary data or schema change (it administers the server, files or accounts)")
            });
        }
        if let Some(reason) = system_target(kind, sql, own, &verb) {
            return Some(reason);
        }
        if matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb) {
            if let Some(reason) = table_option(sql, own, &verb) {
                return Some(reason);
            }
        }
    }
    None
}

/// Schemas whose tables are the server's own.
fn system_schemas(kind: ConnectionKind) -> &'static [&'static str] {
    if kind == ConnectionKind::PostgreSql {
        &["pg_catalog", "information_schema", "pg_toast"]
    } else {
        &["mysql", "sys", "performance_schema", "information_schema"]
    }
}

/// The lower-cased name a token spells, unquoted.
fn name_text(sql: &str, tokens: &[SqlToken], at: usize) -> Option<String> {
    let token = tokens.get(at)?;
    let text = &sql[token.range.clone()];
    match token.kind {
        SqlTokenKind::Word => Some(text.to_ascii_lowercase()),
        SqlTokenKind::Quoted if text.starts_with(['"', '`', '[']) => {
            Some(text.trim_matches(['"', '`', '[', ']']).to_ascii_lowercase())
        }
        _ => None,
    }
}

/// Words between a verb and the name it writes to.
const TARGET_SKIP: &[&str] = &[
    "INTO", "FROM", "TABLE", "IF", "EXISTS", "ONLY", "LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE", "QUICK",
    "TEMPORARY", "UNIQUE", "INDEX", "CONCURRENTLY", "VIEW", "MATERIALIZED", "OR", "REPLACE", "TRIGGER", "NOT",
];

/// A write whose target is a table of the server's own (`pg_catalog`, `information_schema`, MySQL's
/// `mysql`, `sys`, `performance_schema`): the privileges, the settings, the code of the server live
/// there. **Every** write of the statement is looked at, wherever it is (`WITH x AS (UPDATE pg_authid
/// ...) SELECT 1`, `WITH x AS (SELECT 1) UPDATE mysql.user ...`, `MERGE INTO pg_authid ...`, a
/// `THEN DELETE FROM`): each `INSERT`, `REPLACE`, `UPDATE`, `DELETE` and `MERGE` that is not part of
/// another clause, and the verb the statement starts with. For each, every qualified name up to the
/// clause that starts the values or the condition is a target (a join can write through the other
/// table), and on PostgreSQL an unqualified name that starts with `pg_` is a catalog table too
/// (`pg_catalog` is always on the search path, and an agent cannot change the path). What a write
/// merely reads (`INSERT ... SELECT FROM information_schema.tables`) is not a target.
fn system_target(kind: ConnectionKind, sql: &str, own: &[SqlToken], _verb: &str) -> Option<String> {
    let schemas = system_schemas(kind);
    let is_system = |name: &str| schemas.contains(&name);
    for start in 0..own.len() {
        let Some(verb) = word(sql, own, start) else { continue };
        let dml = matches!(verb.as_str(), "INSERT" | "REPLACE" | "UPDATE" | "DELETE" | "MERGE");
        let ddl = matches!(verb.as_str(), "TRUNCATE" | "ALTER" | "DROP" | "CREATE");
        if !(dml || (ddl && start == 0)) {
            continue;
        }
        if start > 0 {
            let before = word(sql, own, start - 1);
            // A clause (`ON DELETE`, `FOR UPDATE`, ...), `CREATE OR REPLACE`, `REPLACE(...)`, `INSERT (...)`.
            if part_of_a_clause(sql, own, start, kind)
                || before.as_deref() == Some("OR")
                || (matches!(verb.as_str(), "INSERT" | "REPLACE") && own.get(start + 1).is_some_and(|token| token.kind == SqlTokenKind::Open))
            {
                continue;
            }
        }
        // The names the verb writes to: up to the clause that starts the values or the condition.
        let mut depth = 0usize;
        let mut target_seen = false;
        for at in start + 1..own.len() {
            let token = &own[at];
            match token.kind {
                SqlTokenKind::Close if depth == 0 => break,
                SqlTokenKind::Close => depth -= 1,
                SqlTokenKind::Open => {
                    if depth == 0 && !matches!(verb.as_str(), "UPDATE" | "DELETE") {
                        break;
                    }
                    depth += 1;
                }
                _ => {}
            }
            if depth > 0 || token.kind == SqlTokenKind::Open {
                continue;
            }
            if let Some(stop) = word(sql, own, at) {
                let stops = match verb.as_str() {
                    "UPDATE" => stop == "SET",
                    "DELETE" => matches!(stop.as_str(), "WHERE" | "RETURNING" | "ORDER" | "LIMIT"),
                    "MERGE" => stop == "USING",
                    "CREATE" => matches!(stop.as_str(), "AS" | "BEGIN" | "FOR" | "DO"),
                    _ => matches!(stop.as_str(), "SET" | "SELECT" | "VALUES" | "VALUE" | "WITH"),
                };
                if stops {
                    break;
                }
            }
            // `schema . name`
            if symbol(sql, own, at + 1, b'.')
                && name_text(sql, own, at).is_some_and(|schema| is_system(&schema))
                && is_name(own, at + 2)
            {
                return Some("a statement that writes to a table of the server itself (a system schema)".to_owned());
            }
            if target_seen {
                continue;
            }
            let Some(name) = name_text(sql, own, at) else { continue };
            if TARGET_SKIP.contains(&name.to_ascii_uppercase().as_str()) && own[at].kind == SqlTokenKind::Word {
                continue;
            }
            target_seen = true;
            if kind == ConnectionKind::PostgreSql && verb != "CREATE" && name.starts_with("pg_") && !symbol(sql, own, at + 1, b'.') {
                return Some("a statement that writes to a catalog table of the server (pg_...)".to_owned());
            }
        }
    }
    None
}

/// The engine a `ENGINE [=] value` of `tokens` names, upper-cased and unquoted (`FEDERATED`,
/// `'federated'`, `` `Federated` ``, `"federated"`).
pub fn engine_value(sql: &str, tokens: &[SqlToken]) -> Option<String> {
    let at = (0..tokens.len()).find(|&at| word(sql, tokens, at).as_deref() == Some("ENGINE"))?;
    let value = if symbol(sql, tokens, at + 1, b'=') { at + 2 } else { at + 1 };
    let token = tokens.get(value)?;
    (matches!(token.kind, SqlTokenKind::Word | SqlTokenKind::Quoted))
        .then(|| sql[token.range.clone()].trim_matches(['\'', '"', '`']).to_ascii_uppercase())
}

/// A MySQL / MariaDB table option that reaches outside the server's own storage: a `FEDERATED` or
/// `CONNECT` engine, `CONNECTION`, `FILE_NAME`, `DATA DIRECTORY` and `INDEX DIRECTORY`, and the `USE_FRM`
/// of `REPAIR`.
fn table_option(sql: &str, own: &[SqlToken], verb: &str) -> Option<String> {
    let w = |at: usize| word(sql, own, at);
    let is = |at: usize, name: &str| w(at).as_deref() == Some(name);
    match verb {
        "REPAIR" if (0..own.len()).any(|at| is(at, "USE_FRM")) => {
            return Some("REPAIR ... USE_FRM rebuilds a table from its definition file".to_owned());
        }
        "CREATE" | "ALTER" => {}
        _ => return None,
    }
    for at in 0..own.len() {
        let option = if is(at, "ENGINE") {
            matches!(engine_value(sql, own).as_deref(), Some("FEDERATED" | "FEDERATEDX" | "CONNECT" | "SPIDER"))
        } else if is(at, "CONNECTION") || is(at, "FILE_NAME") {
            symbol(sql, own, at + 1, b'=') || own.get(at + 1).is_some_and(|token| token.kind == SqlTokenKind::Quoted)
        } else {
            (is(at, "DATA") || is(at, "INDEX")) && is(at + 1, "DIRECTORY")
        };
        if option {
            return Some("a table option that reaches outside the server's own storage (FEDERATED or CONNECT engine, CONNECTION, FILE_NAME, DATA or INDEX DIRECTORY)".to_owned());
        }
    }
    None
}
