//! Statement classification for the agent policy.
//!
//! SQL goes through the same lexer the drivers use (`engine_driver_kit::sql`):
//! a statement is a **read** only when the lexer proves it is a single pure
//! read; everything else, including what it cannot recognise, is a **write**.
//!
//! Redis mirrors the driver's `classify_command` (the driver crate is a cdylib
//! with heavy dependencies, so the verb lists are copied here and a test pins
//! them to the driver's function). The mirror is never more permissive than
//! the driver: `PUBLISH` and `AUTH`, which the driver lets through as reads,
//! are writes for an agent, and server-side code (`FUNCTION`, `FCALL`, `DEBUG`,
//! ...) is blocked for it.

use crate::functions;
use crate::routines;
#[cfg(test)]
use crate::routines::statement_ranges;
use crate::ports::ConnectionKind;
use crate::sanitize::clean;
use engine_driver_kit::sql::{
    classify, tokens, Classification, Keyword, SqlLexOptions, SqlToken, SqlTokenKind,
};

/// Whether a statement only reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementClass {
    Read,
    Write,
    /// Never allowed for an agent, whatever the access level (Redis commands
    /// the driver itself blocks).
    Blocked,
}

/// What the policy needs to know about a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classified {
    /// Number of non-empty statements (`0` for empty or comments only).
    pub statements: usize,
    pub class: StatementClass,
    /// Why the statement is dangerous (needs explicit approval), if it is.
    pub danger: Option<String>,
    /// A write that changes the structure of the database (DDL, `SELECT ... INTO`, an index or a
    /// collection), not only its data. Only set for a write; what is not recognised as a data
    /// change (`INSERT`, `UPDATE`, `DELETE`, `MERGE`, `CALL`, ...) counts as a schema change, so
    /// the level "schema and dangerous" errs on the side of asking. Redis has no schema.
    pub schema: bool,
    /// The statement is additive DDL (`ALTER TABLE ... ADD COLUMN`, `CREATE SCHEMA`) that the
    /// driver's own classifier would still ask to confirm: the user's approval of the write
    /// covers that question, so the layer sends it as confirmed.
    pub driver_confirms: bool,
    /// The first keyword or command verb, upper-cased (for messages).
    pub verb: String,
    /// The statement changes transaction or session state (`BEGIN`, `SET`,
    /// `USE`, `MULTI`, `SELECT` (Redis db), ...): each tool call is one
    /// self-contained statement, so agents may not run it at any level.
    pub session_state: bool,
    /// The text of a session-state statement, one clipped line, for the refusal message
    /// (`None` when it is not session state; Redis: the verb only, as `AUTH` carries a secret).
    pub session_statement: Option<String>,
    /// A clause agents may not send (ClickHouse `SETTINGS`): `agent.unsupported`.
    pub unsupported_clause: Option<String>,
    /// A function or clause that reaches beyond the tables (see
    /// [`crate::functions`]); refused at every level.
    pub blocked_function: Option<String>,
}

/// What the refusal of a DuckDB text with a Unicode space character in its code names (the message
/// reads "the {clause} clause is not available to agents; send the query without it").
const UNICODE_SPACE_CLAUSE: &str = "Unicode space character outside quotes (U+00A0, U+2000, U+3000, ...: use an ASCII space)";

/// Characters of a session-state statement a refusal message quotes.
const SESSION_STATEMENT_CHARS: usize = 100;

/// First words of SQL statements that change transaction or session state, or
/// hide the statement they run (`PREPARE` / `EXECUTE` / `DO`), or keep a
/// cursor open across calls.
pub const SQL_SESSION_WORDS: &[&str] = &[
    "BEGIN",
    "START",
    "COMMIT",
    "ROLLBACK",
    "END",
    "ABORT",
    "SAVEPOINT",
    "RELEASE",
    "SET",
    "RESET",
    "USE",
    "LOCK",
    "UNLOCK",
    "PRAGMA",
    "DISCARD",
    "PREPARE",
    "EXECUTE",
    "DEALLOCATE",
    "DO",
    "DECLARE",
    "FETCH",
    "MOVE",
    "CLOSE",
    "LISTEN",
    "UNLISTEN",
];

/// Redis commands that change the connection's state (transactions,
/// subscriptions, authentication, selected database, client settings) or
/// block it.
pub const REDIS_SESSION_VERBS: &[&str] = &[
    "MULTI",
    "EXEC",
    "DISCARD",
    "WATCH",
    "UNWATCH",
    "SELECT",
    "CLIENT",
    "SUBSCRIBE",
    "PSUBSCRIBE",
    "SSUBSCRIBE",
    "UNSUBSCRIBE",
    "PUNSUBSCRIBE",
    "SUNSUBSCRIBE",
    "MONITOR",
    "AUTH",
    "HELLO",
    "RESET",
    "QUIT",
    "READONLY",
    "READWRITE",
    "ASKING",
    "SYNC",
    "PSYNC",
    "REPLCONF",
    "WAIT",
    "WAITAOF",
    "BLPOP",
    "BRPOP",
    "BRPOPLPUSH",
    "BLMOVE",
    "BLMPOP",
    "BZPOPMIN",
    "BZPOPMAX",
    "BZMPOP",
];

/// Classifies SQL text for `kind` (whose lexer settings are `options`).
pub fn classify_sql(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> Classified {
    // A console request (`GET idx/_search {...}`) is no SQL: its JSON body is no text the SQL lexer can split.
    if kind == ConnectionKind::Elasticsearch && crate::elasticsearch::is_console(sql) {
        return crate::elasticsearch::classify(sql);
    }
    // A Kafka command is no SQL: the language has its own parser (`engine_driver_kit::kafka`).
    if kind == ConnectionKind::Kafka {
        return crate::kafka::classify(sql);
    }
    // PartiQL and DynamoDB's table commands are read by the driver's own parser (`engine_driver_kit::partiql`).
    if kind == ConnectionKind::Dynamodb {
        return crate::dynamodb::classify(sql, routines::split(sql, kind, options).ranges.len());
    }
    // DuckDB rewrites some Unicode spaces to ASCII ones before it reads the text, and the lexer
    // takes them for word bytes: the text is judged as DuckDB reads it, and an agent never needs
    // such a character in code, so a text that has one is refused (it can only hide what the
    // lexer would read differently).
    let normalized = (kind == ConnectionKind::DuckDb)
        .then(|| engine_driver_kit::sql::normalize_duckdb_spaces(sql))
        .flatten();
    let unicode_space = normalized.is_some();
    let sql = normalized.as_deref().unwrap_or(sql);
    let classification = classify(sql, options);
    let split = routines::split(sql, kind, options);
    let verb = classification
        .statements
        .first()
        .and_then(|statement| statement.keyword_range.clone())
        .map(|range| sql[range].to_ascii_uppercase())
        .unwrap_or_default();
    let (danger, driver_confirms) = agent_danger(sql, &classification, options);
    // A routine body runs later, when it is called or its trigger fires, and nobody is asked then.
    let danger = danger
        .or_else(|| routines::danger(sql, kind, options))
        .or_else(|| routines::verb_danger(sql, kind, options))
        .or_else(|| crate::server_sql::danger(sql, kind, options));
    let first_word = functions::first_word(sql, options);
    // T-SQL's `EXECUTE` calls a stored procedure (the same as `EXEC`), not a prepared statement, and Firebird's `EXECUTE BLOCK` is
    // an anonymous block of statements that runs now: it is judged by what it holds ([`routines::danger`]), like any other write.
    let session_state = (SQL_SESSION_WORDS.contains(&first_word.as_str())
        && !(kind == ConnectionKind::Mssql && first_word == "EXECUTE")
        && !(first_word == "EXECUTE" && is_execute_block(sql, kind, options))
        // CQL's `BEGIN BATCH` is one write, not a transaction.
        && !(first_word == "BEGIN" && cql_batch(sql, kind, options)))
        || (matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb)
            && assigns_user_variable(sql, options))
        || crate::server_sql::changes_session(sql, kind, options);
    // Oracle's `EXPLAIN PLAN FOR` writes its plan into `PLAN_TABLE`: a change, never a read.
    let class = if kind == ConnectionKind::Oracle && verb == "EXPLAIN" {
        StatementClass::Write
    } else if classification.pageable
        || wraps_a_read(sql, &classification, options)
        || (classification.statements.len() == 1 && cql_list(sql, kind, options))
    {
        StatementClass::Read
    } else {
        StatementClass::Write
    };
    let schema = class == StatementClass::Write
        && classification.statements.iter().any(|statement| {
            !changes_data_only(sql, statement) && !(kind == ConnectionKind::Cassandra && cql_batch_frame(sql, statement, options))
        });
    Classified {
        statements: split.ranges.len(),
        class,
        schema,
        danger,
        driver_confirms,
        session_state,
        session_statement: session_state
            .then(|| clean(sql.trim().trim_end_matches(';').trim_end(), SESSION_STATEMENT_CHARS)),
        unsupported_clause: unicode_space
            .then(|| UNICODE_SPACE_CLAUSE.to_owned())
            .or_else(|| functions::unsupported_clause(sql, kind, options))
            .or(split.refused),
        blocked_function: functions::blocked_function(sql, kind, options),
        verb,
    }
}

/// Firebird: the text starts with `EXECUTE BLOCK`.
fn is_execute_block(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> bool {
    let word = |token: SqlToken, name: &str| token.kind == SqlTokenKind::Word && sql[token.range].eq_ignore_ascii_case(name);
    let mut tokens = engine_driver_kit::sql::token_iter(sql, options);
    kind == ConnectionKind::Firebird && tokens.next().is_some_and(|token| word(token, "EXECUTE")) && tokens.next().is_some_and(|token| word(token, "BLOCK"))
}

/// Cassandra: the text starts with `BEGIN [UNLOGGED | COUNTER] BATCH`.
fn cql_batch(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> bool {
    if kind != ConnectionKind::Cassandra {
        return false;
    }
    let words: Vec<String> = engine_driver_kit::sql::token_iter(sql, options)
        .filter(|token| token.kind == SqlTokenKind::Word)
        .take(3)
        .map(|token| sql[token.range].to_ascii_uppercase())
        .collect();
    let at = match words.get(1).map(String::as_str) {
        Some("UNLOGGED" | "COUNTER") => 2,
        _ => 1,
    };
    words.first().map(String::as_str) == Some("BEGIN") && words.get(at).map(String::as_str) == Some("BATCH")
}

/// Cassandra: a piece of a batch that is no statement of its own, `BEGIN ... BATCH` or `APPLY BATCH`.
fn cql_batch_frame(sql: &str, statement: &engine_driver_kit::sql::Statement, options: &SqlLexOptions) -> bool {
    let text = &sql[statement.range.clone()];
    match statement.keyword {
        Some(Keyword::Begin) => cql_batch(text, ConnectionKind::Cassandra, options),
        Some(Keyword::Other) => statement.keyword_range.clone().is_some_and(|range| sql[range].eq_ignore_ascii_case("APPLY")),
        _ => false,
    }
}

/// Cassandra: `LIST ROLES`, `LIST USERS`, `LIST [ALL] PERMISSIONS`, which only read the system's accounts and grants.
fn cql_list(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> bool {
    if kind != ConnectionKind::Cassandra {
        return false;
    }
    let mut words = engine_driver_kit::sql::token_iter(sql, options)
        .filter(|token| token.kind == SqlTokenKind::Word)
        .map(|token| sql[token.range].to_ascii_uppercase());
    words.next().as_deref() == Some("LIST")
        && match words.next().as_deref() {
            Some("ROLES" | "USERS" | "PERMISSIONS") => true,
            Some("ALL") => words.next().as_deref() == Some("PERMISSIONS"),
            _ => false,
        }
}

/// The statement is a plain data change: `INSERT`, `UPDATE`, `DELETE`, `REPLACE`, `MERGE`, a `WITH`
/// that ends in one, `COPY`, `LOAD`, or a call of a stored routine (`CALL`, `EXEC`). Everything else
/// that is not a read (`CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `GRANT`, `RENAME`, `COMMENT`,
/// `SELECT ... INTO`, a word nobody classified) changes the structure, or cannot be told from a
/// change of it.
fn changes_data_only(sql: &str, statement: &engine_driver_kit::sql::Statement) -> bool {
    match statement.keyword {
        Some(
            Keyword::Insert | Keyword::Update | Keyword::Delete | Keyword::Replace | Keyword::Merge | Keyword::With,
        ) => true,
        Some(Keyword::Other) => statement.keyword_range.clone().is_some_and(|range| {
            ["CALL", "EXEC", "EXECUTE", "COPY", "LOAD", "UPSERT"]
                .iter()
                .any(|word| sql[range.clone()].eq_ignore_ascii_case(word))
        }),
        _ => false,
    }
}

/// The text is one `EXPLAIN` / `DESCRIBE` / MariaDB `ANALYZE` that ANALYZEs (so the kit does not
/// call it pageable) of a statement that is itself a pure read: it runs that read and nothing
/// else, so it is a read too, and still runs in the driver's READ ONLY scope. Anything the
/// wrapper's words do not make plain (an unknown option, a comment the server runs) is not.
fn wraps_a_read(sql: &str, classification: &Classification, options: &SqlLexOptions) -> bool {
    let [statement] = classification.statements.as_slice() else {
        return false;
    };
    if !statement.wraps_statement || statement.read_only || classification.version_ambiguous {
        return false;
    }
    let scan = tokens(sql, options);
    if scan.executable_comment || scan.unterminated {
        return false;
    }
    let words = Words::of(sql, scan.tokens.as_slice(), &statement.range);
    words
        .wrapped_start()
        .is_some_and(|at| classify(&sql[words.tokens[at].range.start..], options).pageable)
}

/// MySQL / MariaDB: the statement assigns a user variable (`SELECT @a := 1`, `SELECT 1 INTO @a`).
/// A user variable lives as long as the session, so this changes session state like `SET @a = 1`
/// does; and tablex's own bookkeeping must never be something a statement can write to. Strings and
/// comments do not count. (`:=` is not looked at in PostgreSQL, where it names an argument.)
fn assigns_user_variable(sql: &str, options: &SqlLexOptions) -> bool {
    if !sql.contains(":=") && !sql.contains('@') {
        return false;
    }
    let scan = tokens(sql, options);
    // The body of a stored routine, trigger or event assigns variables when it runs, not now.
    let mut words = scan
        .tokens
        .iter()
        .filter(|token| token.kind == SqlTokenKind::Word)
        .map(|token| &sql[token.range.clone()]);
    if words
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("CREATE") || first.eq_ignore_ascii_case("ALTER"))
        && words.take(16).any(|word| {
            ["PROCEDURE", "FUNCTION", "TRIGGER", "EVENT"]
                .iter()
                .any(|kind| word.eq_ignore_ascii_case(kind))
        })
    {
        return false;
    }
    let at = |index: usize| scan.tokens.get(index);
    let byte = |index: usize| at(index).map(|token| sql.as_bytes()[token.range.start]);
    (0..scan.tokens.len()).any(|index| {
        let token = &scan.tokens[index];
        let assign = token.kind == SqlTokenKind::Other
            && byte(index) == Some(b':')
            && at(index + 1).is_some_and(|next| {
                next.kind == SqlTokenKind::Other
                    && next.range.start == token.range.end
                    && sql.as_bytes()[next.range.start] == b'='
            });
        let into = token.kind == SqlTokenKind::Word
            && sql[token.range.clone()].eq_ignore_ascii_case("INTO")
            && byte(index + 1) == Some(b'@')
            && at(index + 1).is_some_and(|next| {
                // `@name`, not `@@system_variable`.
                sql.as_bytes().get(next.range.start + 1) != Some(&b'@')
            });
        assign || into
    })
}

/// The first dangerous statement of the script, as the agent policy sees it, and whether an
/// additive statement before it needs the driver's confirmation.
///
/// The driver's classifier (which the app's own editor uses for its confirm dialogs) treats every
/// `ALTER` and `CREATE SCHEMA` as dangerous. For an agent, additive DDL is a normal write that the
/// user approves like an `INSERT`: `CREATE ...` (tables, indexes, views, sequences, schemas,
/// types), `COMMENT ON` and `ALTER TABLE ... ADD ...` (every clause an `ADD`). What destroys or
/// changes existing structure or data stays dangerous (`DROP`, `TRUNCATE`, `ALTER ... DROP /
/// ALTER / MODIFY / RENAME / SET ...`, `RENAME`, `CREATE OR REPLACE TABLE/DATABASE`, `DELETE` and
/// `UPDATE` without `WHERE`), and so does any `ALTER` form not recognised as additive.
fn agent_danger(
    sql: &str,
    classification: &Classification,
    options: &SqlLexOptions,
) -> (Option<String>, bool) {
    let mut scan = None;
    let mut confirms = false;
    for statement in &classification.statements {
        match (statement.keyword, statement.danger) {
            (Some(Keyword::Alter), Some(reason)) if reason.starts_with("ALTER") => {}
            (Some(Keyword::Create), Some(reason)) if reason.starts_with("CREATE DATABASE") => {}
            (Some(Keyword::Create), None) => {
                // The driver's classifier does not know `OR REPLACE TABLE`.
                let scan = scan.get_or_insert_with(|| tokens(sql, options));
                let words = Words::of(sql, scan.tokens.as_slice(), &statement.range);
                if words.replaces_a_table() {
                    return (Some(OR_REPLACE_TABLE.to_owned()), false);
                }
                if words.creates_an_account() {
                    return (Some(CREATE_ACCOUNT.to_owned()), false);
                }
                continue;
            }
            (Some(Keyword::Other), None)
                if statement
                    .keyword_range
                    .clone()
                    .is_some_and(|range| sql[range].eq_ignore_ascii_case("RENAME")) =>
            {
                return (Some(RENAME.to_owned()), false);
            }
            (Some(Keyword::Other), None)
                if statement
                    .keyword_range
                    .clone()
                    .is_some_and(|range| sql[range].eq_ignore_ascii_case("REASSIGN")) =>
            {
                return (Some(REASSIGN.to_owned()), false);
            }
            (_, Some(reason)) => return (Some(reason.to_owned()), false),
            (_, None) => continue,
        }
        // An ALTER or CREATE SCHEMA/DATABASE the driver asks to confirm: additive, or not?
        let scan = scan.get_or_insert_with(|| tokens(sql, options));
        // The content of an executable comment is code the lexer shows without its delimiters,
        // and a versioned comment can be read two ways: not worth reasoning about.
        if scan.executable_comment
            || scan.unterminated
            || classification.version_ambiguous
            || !Words::of(sql, scan.tokens.as_slice(), &statement.range).is_additive_ddl()
        {
            return (statement.danger.map(str::to_owned), false);
        }
        confirms = true;
    }
    // A versioned comment that cannot be read one way is dangerous even when no statement is.
    match &classification.danger {
        Some(danger) if classification.version_ambiguous => (Some(danger.reason.to_owned()), false),
        _ => (None, confirms),
    }
}

const OR_REPLACE_TABLE: &str =
    "CREATE OR REPLACE TABLE/DATABASE drops the existing object and its data";
const CREATE_ACCOUNT: &str = "CREATE ROLE, USER or GROUP adds an account to the server, with whatever it is granted";
const REASSIGN: &str = "REASSIGN OWNED changes the owner of every object a role owns";
const RENAME: &str = "RENAME changes the name of a database object, which breaks what uses the old name";

/// The tokens of one statement.
struct Words<'a> {
    sql: &'a str,
    tokens: &'a [SqlToken],
}

impl<'a> Words<'a> {
    fn of(sql: &'a str, all: &'a [SqlToken], range: &std::ops::Range<usize>) -> Self {
        let start = all.partition_point(|token| token.range.start < range.start);
        let length = all[start..].partition_point(|token| token.range.end <= range.end);
        Self {
            sql,
            tokens: &all[start..start + length],
        }
    }

    fn kind(&self, at: usize) -> Option<SqlTokenKind> {
        self.tokens.get(at).map(|token| token.kind)
    }

    /// The index of the token where the statement wrapped by `EXPLAIN`, `DESCRIBE` or MariaDB
    /// `ANALYZE` begins, after the words that only say how to explain it: PostgreSQL's option
    /// list (`(ANALYZE, BUFFERS, FORMAT JSON)`) and old `ANALYZE VERBOSE`, MySQL `FORMAT=TREE`,
    /// ClickHouse's kind and `name = value` settings, SQLite's `QUERY PLAN`. `None` when a word
    /// is not one of those: the caller then does not call it a read.
    fn wrapped_start(&self) -> Option<usize> {
        const WORDS: &[&str] = &[
            "ANALYZE", "ANALYSE", "VERBOSE", "EXTENDED", "PARTITIONS", "AST", "SYNTAX", "PLAN", "PIPELINE",
            "ESTIMATE",
        ];
        const OPTIONS: &[&str] = &[
            "ANALYZE", "ANALYSE", "VERBOSE", "COSTS", "SETTINGS", "GENERIC_PLAN", "BUFFERS", "SERIALIZE", "WAL",
            "TIMING", "SUMMARY", "MEMORY", "FORMAT",
        ];
        let value = |at: usize| {
            matches!(
                self.kind(at),
                Some(SqlTokenKind::Word | SqlTokenKind::Number | SqlTokenKind::Quoted)
            )
        };
        if !["EXPLAIN", "DESCRIBE", "DESC", "ANALYZE"].iter().any(|word| self.is(0, word)) {
            return None;
        }
        let mut at = 1;
        if self.kind(at) == Some(SqlTokenKind::Open) {
            at += 1;
            loop {
                if !OPTIONS.iter().any(|name| self.is(at, name)) {
                    return None;
                }
                at += 1;
                if value(at) {
                    at += 1;
                }
                match self.kind(at) {
                    Some(SqlTokenKind::Comma) => at += 1,
                    Some(SqlTokenKind::Close) => break,
                    _ => return None,
                }
            }
            at += 1;
        }
        loop {
            if WORDS.iter().any(|word| self.is(at, word)) {
                at += 1;
            } else if self.is(at, "QUERY") && (self.is(at + 1, "PLAN") || self.is(at + 1, "TREE")) {
                at += 2;
            } else if self.kind(at) == Some(SqlTokenKind::Word) && self.is_symbol(at + 1, b'=') && value(at + 2) {
                at += 3;
                if self.kind(at) == Some(SqlTokenKind::Comma) {
                    at += 1;
                }
            } else {
                break;
            }
        }
        (at < self.tokens.len()).then_some(at)
    }

    /// The token at `at` is this bare word.
    fn is(&self, at: usize, word: &str) -> bool {
        self.tokens.get(at).is_some_and(|token| {
            token.kind == SqlTokenKind::Word && self.sql[token.range.clone()].eq_ignore_ascii_case(word)
        })
    }

    fn is_name(&self, at: usize) -> bool {
        matches!(self.kind(at), Some(SqlTokenKind::Word | SqlTokenKind::Quoted))
    }

    fn is_symbol(&self, at: usize, symbol: u8) -> bool {
        self.tokens.get(at).is_some_and(|token| {
            token.kind == SqlTokenKind::Other && self.sql.as_bytes()[token.range.start] == symbol
        })
    }

    /// `CREATE [OR REPLACE] ROLE|USER|GROUP`: an account on the server, with whatever it is given.
    fn creates_an_account(&self) -> bool {
        let at = if self.is(1, "OR") && self.is(2, "REPLACE") { 3 } else { 1 };
        self.is(0, "CREATE") && (self.is(at, "ROLE") || self.is(at, "USER") || self.is(at, "GROUP"))
    }

    /// `CREATE OR REPLACE [TEMPORARY] TABLE` (MariaDB): drops the table it replaces.
    fn replaces_a_table(&self) -> bool {
        self.is(0, "CREATE")
            && self.is(1, "OR")
            && self.is(2, "REPLACE")
            && (self.is(3, "TABLE") || (self.is(3, "TEMPORARY") && self.is(4, "TABLE")))
    }

    /// The word at `at` begins a table option, which a column or index definition does not hold.
    fn starts_table_option(&self, at: usize) -> bool {
        const OPTIONS: &[&str] = &[
            "ENGINE", "AVG_ROW_LENGTH", "CONNECTION", "DELAY_KEY_WRITE", "INSERT_METHOD", "MAX_ROWS", "MIN_ROWS",
            "PACK_KEYS", "ROW_FORMAT", "STATS_AUTO_RECALC", "STATS_PERSISTENT", "STATS_SAMPLE_PAGES", "UNION",
            "TABLESPACE", "PASSWORD", "FILE_NAME", "TABLE_TYPE", "OPTION_LIST", "TRANSACTIONAL", "PAGE_CHECKSUM",
        ];
        let Some(token) = self.tokens.get(at) else { return false };
        if token.kind != SqlTokenKind::Word {
            return false;
        }
        // The name of the column or index being added is not an option, whatever it is called.
        if at > 0
            && ["ADD", "COLUMN", "EXISTS", "INDEX", "KEY", "UNIQUE", "CONSTRAINT", "FULLTEXT", "SPATIAL", "FOREIGN", "PRIMARY"]
                .iter()
                .any(|before| self.is(at - 1, before))
        {
            return false;
        }
        let name = self.sql[token.range.clone()].to_ascii_uppercase();
        OPTIONS.contains(&name.as_str())
            || ((name == "DATA" || name == "INDEX") && self.is(at + 1, "DIRECTORY"))
            || (name == "AUTO_INCREMENT" && (self.is_symbol(at + 1, b'=') || self.kind(at + 1) == Some(SqlTokenKind::Number)))
            || (name == "CHECKSUM" && self.is_symbol(at + 1, b'='))
    }

    /// `CREATE SCHEMA|DATABASE` (not `OR REPLACE`), or `ALTER TABLE <name> ADD ... [, ADD ...]`.
    fn is_additive_ddl(&self) -> bool {
        if self.is(0, "CREATE") {
            return !(self.is(1, "OR") && self.is(2, "REPLACE"));
        }
        if !(self.is(0, "ALTER") && self.is(1, "TABLE")) {
            return false;
        }
        let mut at = 2;
        if self.is(at, "IF") && self.is(at + 1, "EXISTS") {
            at += 2;
        }
        if self.is(at, "ONLY") {
            at += 1;
        }
        // The table name, possibly `schema.table`.
        loop {
            if !self.is_name(at) {
                return false;
            }
            at += 1;
            if self.is_symbol(at, b'.') {
                at += 1;
            } else {
                break;
            }
        }
        if self.is_symbol(at, b'*') {
            at += 1;
        }
        // ClickHouse: ON CLUSTER <name>.
        if self.is(at, "ON") && self.is(at + 1, "CLUSTER") {
            if !self.is_name(at + 2) {
                return false;
            }
            at += 3;
        }
        // Every comma-separated clause (outside parentheses) is an ADD.
        let mut depth = 0usize;
        let mut starts_clause = true;
        for index in at..self.tokens.len() {
            if starts_clause {
                if !self.is(index, "ADD") {
                    return false;
                }
                starts_clause = false;
            }
            // A table option after a column (`ADD c int ENGINE = x`) is not an addition.
            if depth == 0 && self.starts_table_option(index) {
                return false;
            }
            match self.tokens[index].kind {
                SqlTokenKind::Open => depth += 1,
                SqlTokenKind::Close => depth = depth.saturating_sub(1),
                SqlTokenKind::Comma if depth == 0 => starts_clause = true,
                _ => {}
            }
        }
        !starts_clause
    }
}

/// The leading keyword the lexer saw, for callers that refuse a statement
/// shape (`EXPLAIN` inside `explain_query`).
pub fn first_keyword(sql: &str, options: &SqlLexOptions) -> Option<Keyword> {
    classify(sql, options).statements.first()?.keyword
}

/// Verbs the driver lets through without confirmation (read-only).
pub const REDIS_READ_VERBS: &[&str] = &[
    "ASKING",
    "AUTH",
    "COMMAND",
    "DBSIZE",
    "ECHO",
    "EXISTS",
    "GET",
    "GETBIT",
    "GETRANGE",
    "HEXISTS",
    "HGET",
    "HGETALL",
    "HKEYS",
    "HLEN",
    "HMGET",
    "HRANDFIELD",
    "HSCAN",
    "HSTRLEN",
    "HVALS",
    "INFO",
    "LATENCY",
    "LINDEX",
    "LLEN",
    "LOLWUT",
    "LPOS",
    "LRANGE",
    "MEMORY",
    "MGET",
    "OBJECT",
    "PING",
    "PUBLISH",
    "PUBSUB",
    "RANDOMKEY",
    "SCAN",
    "SCARD",
    "SELECT",
    "SINTER",
    "SINTERCARD",
    "SISMEMBER",
    "SMEMBERS",
    "SMISMEMBER",
    "SORT_RO",
    "SSCAN",
    "STRLEN",
    "SUNION",
    "TIME",
    "TTL",
    "TYPE",
    "XINFO",
    "XLEN",
    "XRANGE",
    "XREAD",
    "XREVRANGE",
    "ZCARD",
    "ZCOUNT",
    "ZDIFF",
    "ZINTER",
    "ZLEXCOUNT",
    "ZMSCORE",
    "ZRANDMEMBER",
    "ZRANGE",
    "ZRANGEBYLEX",
    "ZRANGEBYSCORE",
    "ZRANK",
    "ZREVRANGE",
    "ZREVRANGEBYLEX",
    "ZREVRANGEBYSCORE",
    "ZREVRANK",
    "ZSCAN",
    "ZSCORE",
    "ZUNION",
];

/// Verbs the driver refuses outright.
pub const REDIS_BLOCKED_VERBS: &[&str] = &[
    "ACL",
    "CLIENT",
    "CLUSTER",
    "KEYS",
    "FLUSHALL",
    "SHUTDOWN",
    "CONFIG",
    "SAVE",
    "BGSAVE",
    "SLAVEOF",
    "REPLICAOF",
    "MIGRATE",
    "MODULE",
    "SCRIPT",
    "EVAL",
    "EVALSHA",
];

/// Verbs the driver would let through after a confirmation that an agent may
/// never run: they run server-side code (`FUNCTION`, `FCALL`, `*_RO` scripts),
/// crash or stall the server (`DEBUG`) or reconfigure replication / persistence.
pub const REDIS_AGENT_BLOCKED_EXTRA: &[&str] = &[
    "DEBUG",
    "FUNCTION",
    "FCALL",
    "FCALL_RO",
    "EVAL_RO",
    "EVALSHA_RO",
    "FAILOVER",
    "BGREWRITEAOF",
];

/// Writes that destroy more than the keys they name: dangerous, so they need
/// `dangerous=true` and the user's approval (`FLUSH*` is dangerous by prefix).
pub const REDIS_DANGEROUS_VERBS: &[&str] = &["SWAPDB"];

/// Read verbs of the driver that an agent must not run without write access:
/// they change something outside the keyspace (messages to subscribers, the
/// connection's authentication).
pub const REDIS_AGENT_WRITE_OVERRIDES: &[&str] = &["PUBLISH", "AUTH"];

/// Splits a command the way the driver does (whitespace, `"` quotes, `\`
/// escapes inside quotes). `None` for unbalanced quoting.
pub fn parse_redis_args(command: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in command.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ch if ch.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if escaped || in_quotes {
        return None;
    }
    if !current.is_empty() {
        args.push(current);
    }
    Some(args)
}

/// Classifies one Redis command line. An unparsable or unknown command is a
/// write; a blank one is a (harmless) read.
pub fn classify_redis(command: &str) -> Classified {
    let verb = parse_redis_args(command)
        .and_then(|args| args.into_iter().next())
        .unwrap_or_default()
        .to_ascii_uppercase();
    let parsable = parse_redis_args(command).is_some();
    let class = if !parsable {
        StatementClass::Write
    } else if verb.is_empty() {
        StatementClass::Read
    } else if REDIS_BLOCKED_VERBS.contains(&verb.as_str())
        || REDIS_AGENT_BLOCKED_EXTRA.contains(&verb.as_str())
    {
        StatementClass::Blocked
    } else if REDIS_READ_VERBS.contains(&verb.as_str())
        && !REDIS_AGENT_WRITE_OVERRIDES.contains(&verb.as_str())
    {
        StatementClass::Read
    } else {
        StatementClass::Write
    };
    let dangerous = verb.starts_with("FLUSH") || REDIS_DANGEROUS_VERBS.contains(&verb.as_str());
    let danger = (class == StatementClass::Write && dangerous)
        .then(|| format!("{verb} destroys keys beyond the ones it names"));
    Classified {
        statements: usize::from(!verb.is_empty()),
        class,
        danger,
        schema: false,
        driver_confirms: false,
        session_state: REDIS_SESSION_VERBS.contains(&verb.as_str()),
        session_statement: REDIS_SESSION_VERBS
            .contains(&verb.as_str())
            .then(|| verb.clone()),
        unsupported_clause: None,
        blocked_function: None,
        verb,
    }
}

/// The Redis commands an agent may run **to read**, by name (`GET`) or, for a command that has
/// subcommands, by `FIRST SECOND` (`OBJECT ENCODING`). Every one has the `readonly` flag in the
/// Redis command table and changes nothing (no `*STORE`, no `SORT` / `GEORADIUS` without `_RO`, no
/// `RESET` / `DOCTOR` of a log, nothing blocking). A bare name allows every subcommand of it, which
/// is only done for a command whose subcommands all read (`XINFO`).
pub const REDIS_AGENT_READS: &[&str] = &[
    // Strings and keys.
    "GET", "MGET", "STRLEN", "GETRANGE", "SUBSTR", "GETBIT", "BITCOUNT", "BITPOS", "BITFIELD_RO", "LCS",
    "EXISTS", "TYPE", "TTL", "PTTL", "EXPIRETIME", "PEXPIRETIME", "SCAN", "RANDOMKEY", "DBSIZE", "SORT_RO",
    // Hashes.
    "HGET", "HMGET", "HGETALL", "HKEYS", "HVALS", "HLEN", "HSTRLEN", "HEXISTS", "HSCAN", "HRANDFIELD",
    // Lists.
    "LRANGE", "LLEN", "LINDEX", "LPOS",
    // Sets.
    "SMEMBERS", "SISMEMBER", "SMISMEMBER", "SCARD", "SSCAN", "SRANDMEMBER", "SINTER", "SINTERCARD", "SUNION",
    "SDIFF",
    // Sorted sets.
    "ZRANGE", "ZRANGEBYSCORE", "ZRANGEBYLEX", "ZREVRANGE", "ZREVRANGEBYSCORE", "ZREVRANGEBYLEX", "ZSCORE",
    "ZMSCORE", "ZCARD", "ZCOUNT", "ZLEXCOUNT", "ZRANK", "ZREVRANK", "ZSCAN", "ZRANDMEMBER", "ZDIFF", "ZINTER",
    "ZINTERCARD", "ZUNION",
    // Streams (`XREAD` without `BLOCK`; a blocked read ends at the statement timeout).
    "XRANGE", "XREVRANGE", "XLEN", "XREAD", "XINFO",
    // Geo.
    "GEOPOS", "GEODIST", "GEOHASH", "GEOSEARCH", "GEORADIUS_RO", "GEORADIUSBYMEMBER_RO",
    // RedisJSON.
    "JSON.GET", "JSON.MGET", "JSON.TYPE", "JSON.STRLEN", "JSON.ARRLEN", "JSON.OBJKEYS", "JSON.OBJLEN",
    "JSON.RESP",
    // The server, read only.
    "INFO", "PING", "ECHO", "TIME", "LOLWUT", "MEMORY USAGE", "MEMORY STATS", "OBJECT ENCODING",
    "OBJECT IDLETIME", "OBJECT FREQ", "OBJECT REFCOUNT", "SLOWLOG GET", "SLOWLOG LEN", "COMMAND COUNT",
    "COMMAND INFO", "COMMAND DOCS", "COMMAND LIST", "COMMAND GETKEYS", "LATENCY LATEST", "LATENCY HISTORY",
    "PUBSUB CHANNELS", "PUBSUB NUMSUB", "PUBSUB NUMPAT",
];

/// The Redis commands an agent may run **to change data**, with `read_write` access and the user's
/// approval of each: the write commands of strings, keys, hashes, lists, sets, sorted sets, streams,
/// hyperloglogs, geo and RedisJSON, and `PUBLISH`. `FLUSHDB` and `SWAPDB` are in the list and are
/// dangerous ([`REDIS_DANGEROUS_VERBS`], `FLUSH*`): they need `dangerous` and say so on the question.
/// `FLUSHALL` is on no list.
pub const REDIS_AGENT_WRITES: &[&str] = &[
    // Strings and keys.
    "SET", "SETNX", "SETEX", "PSETEX", "MSET", "MSETNX", "GETSET", "GETDEL", "GETEX", "APPEND", "SETRANGE",
    "INCR", "INCRBY", "INCRBYFLOAT", "DECR", "DECRBY", "SETBIT", "BITOP", "BITFIELD", "DEL", "UNLINK", "EXPIRE",
    "EXPIREAT", "PEXPIRE", "PEXPIREAT", "PERSIST", "RENAME", "RENAMENX", "COPY", "MOVE", "TOUCH", "SORT",
    // Hashes.
    "HSET", "HSETNX", "HMSET", "HDEL", "HINCRBY", "HINCRBYFLOAT",
    // Lists.
    "LPUSH", "RPUSH", "LPUSHX", "RPUSHX", "LPOP", "RPOP", "LSET", "LREM", "LTRIM", "LINSERT", "LMOVE",
    "RPOPLPUSH", "LMPOP",
    // Sets.
    "SADD", "SREM", "SPOP", "SMOVE", "SINTERSTORE", "SUNIONSTORE", "SDIFFSTORE",
    // Sorted sets.
    "ZADD", "ZREM", "ZINCRBY", "ZPOPMIN", "ZPOPMAX", "ZMPOP", "ZREMRANGEBYRANK", "ZREMRANGEBYSCORE",
    "ZREMRANGEBYLEX", "ZRANGESTORE", "ZUNIONSTORE", "ZINTERSTORE", "ZDIFFSTORE",
    // Streams.
    "XADD", "XDEL", "XTRIM", "XGROUP", "XACK", "XCLAIM", "XAUTOCLAIM", "XREADGROUP",
    // Hyperloglogs and geo.
    "PFADD", "PFMERGE", "PFCOUNT", "GEOADD", "GEOSEARCHSTORE", "GEORADIUS", "GEORADIUSBYMEMBER",
    // RedisJSON.
    "JSON.SET", "JSON.MSET", "JSON.MERGE", "JSON.DEL", "JSON.FORGET", "JSON.NUMINCRBY", "JSON.NUMMULTBY",
    "JSON.STRAPPEND", "JSON.ARRAPPEND", "JSON.ARRINSERT", "JSON.ARRPOP", "JSON.ARRTRIM", "JSON.CLEAR",
    "JSON.TOGGLE",
    // Messages to subscribers, and the two commands that destroy more than the keys they name.
    "PUBLISH", "FLUSHDB", "SWAPDB",
];

/// Commands that have subcommands, so a refusal names the pair (`CLIENT LIST`, not `CLIENT`).
const REDIS_SUBCOMMAND_HEADS: &[&str] = &[
    "ACL", "CLIENT", "CLUSTER", "COMMAND", "CONFIG", "DEBUG", "FUNCTION", "LATENCY", "MEMORY", "MODULE",
    "OBJECT", "PUBSUB", "SCRIPT", "SLOWLOG", "XGROUP", "XINFO",
];

/// [`classify_redis`] for an **agent**: an allowlist, not a denylist. Only the commands of
/// [`REDIS_AGENT_READS`] are reads and only those of [`REDIS_AGENT_WRITES`] are writes; every other
/// command (a new one, a module's, `EVAL`, `SCRIPT`, `FUNCTION`, `CONFIG`, `MODULE`, `DEBUG`,
/// `MIGRATE`, `REPLICAOF`, `KEYS`, `FLUSHALL`, ...) is [`StatementClass::Blocked`] at every access
/// level, and its `verb` names it (`CLIENT LIST`) for the refusal. Case does not matter, and a
/// command with subcommands is looked up by its first two words. A read that the driver itself
/// would ask to confirm (`PTTL`, `JSON.GET`, ...) is sent confirmed: this list is the gate.
/// The app's own Redis console uses [`classify_redis`] and is not affected.
pub fn classify_redis_agent(command: &str) -> Classified {
    let mut classified = classify_redis(command);
    let Some(args) = parse_redis_args(command) else {
        return classified;
    };
    let Some(first) = args.first().map(|word| word.to_ascii_uppercase()) else {
        return classified;
    };
    let second = args.get(1).map(|word| word.to_ascii_uppercase());
    let pair = second.as_ref().map(|second| format!("{first} {second}"));
    let listed = |list: &[&str]| {
        list.contains(&first.as_str()) || pair.as_deref().is_some_and(|pair| list.contains(&pair))
    };
    if REDIS_SUBCOMMAND_HEADS.contains(&first.as_str()) {
        if let Some(pair) = &pair {
            classified.verb = pair.clone();
        }
    }
    classified.class = if listed(REDIS_AGENT_READS) {
        StatementClass::Read
    } else if listed(REDIS_AGENT_WRITES) {
        StatementClass::Write
    } else {
        StatementClass::Blocked
    };
    let dangerous = first.starts_with("FLUSH") || REDIS_DANGEROUS_VERBS.contains(&first.as_str());
    classified.danger = (classified.class == StatementClass::Write && dangerous)
        .then(|| format!("{first} destroys keys beyond the ones it names"));
    // The driver's own reads need no confirmation; the others of the list are sent confirmed.
    classified.driver_confirms = classified.class == StatementClass::Read
        && !REDIS_READ_VERBS.contains(&first.as_str());
    classified
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg(sql: &str) -> Classified {
        classify_sql(sql, ConnectionKind::PostgreSql, &SqlLexOptions::postgres())
    }

    #[test]
    fn a_write_is_a_data_change_or_a_schema_change() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE id = 2",
            "DELETE FROM t WHERE id = 2",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "REPLACE INTO t VALUES (1)",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1",
            "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
            "CALL p(1)",
            "COPY t FROM '/tmp/x'",
        ] {
            let got = pg(sql);
            assert_eq!((got.class, got.schema), (StatementClass::Write, false), "{sql}");
        }
        for sql in [
            "CREATE TABLE t (a int)",
            "CREATE INDEX i ON t (a)",
            "ALTER TABLE t ADD COLUMN b int",
            "ALTER TABLE t DROP COLUMN b",
            "DROP TABLE t",
            "TRUNCATE t",
            "COMMENT ON TABLE t IS 'x'",
            "GRANT SELECT ON t TO u",
            "SELECT * INTO copy FROM t",
            "RENAME TABLE a TO b",
            "VACUUM",
        ] {
            let got = pg(sql);
            assert_eq!((got.class, got.schema), (StatementClass::Write, true), "{sql}");
        }
        // Dialects: SQL Server and Oracle style statements and the MySQL family.
        let mysql = |sql: &str| classify_sql(sql, ConnectionKind::MySql, &SqlLexOptions::mysql());
        assert!(!mysql("INSERT INTO t VALUES (1)").schema);
        assert!(mysql("CREATE TABLE t (a int)").schema);
        assert!(mysql("ALTER TABLE t ADD INDEX (a)").schema);
        // A read is not a change at all.
        assert!(!pg("SELECT 1").schema);
        // A script is a schema change when any of its statements is.
        assert!(pg("INSERT INTO t VALUES (1); CREATE TABLE u (a int)").schema);
        // Redis has no schema.
        assert!(!classify_redis_agent("SET k v").schema);
        assert!(!classify_redis_agent("FLUSHDB").schema);
    }

    #[test]
    fn plain_reads_are_reads() {
        for sql in [
            "SELECT 1",
            "  select * from t where a = 1  ",
            "-- note\nSELECT 1",
            "/* head */ SELECT 1 /* tail */",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "VALUES (1), (2)",
            "TABLE t",
            "SHOW TABLES",
            "EXPLAIN SELECT 1",
            "EXPLAIN DELETE FROM t",
            "(SELECT 1) UNION (SELECT 2)",
            "SELECT 'a;b' AS x",
            "SELECT 1 -- ; DROP TABLE t",
            "SELECT 1 /* ; DROP TABLE t */",
            "SELECT $$ ; DROP TABLE t $$",
        ] {
            let got = pg(sql);
            assert_eq!(got.class, StatementClass::Read, "{sql}");
            assert_eq!(got.statements, 1, "{sql}");
            assert_eq!(got.danger, None, "{sql}");
        }
    }

    #[test]
    fn writes_and_unknown_statements_are_writes() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE id = 2",
            "DELETE FROM t WHERE id = 1",
            "CREATE TABLE t (a int)",
            "DROP TABLE t",
            "ALTER TABLE t ADD c int",
            "TRUNCATE t",
            "GRANT ALL ON t TO u",
            "COPY t TO '/tmp/x'",
            "CALL p()",
            "VACUUM",
            "SET search_path = x",
            "USE other",
            "PRAGMA user_version = 3",
            "BEGIN",
            "something the lexer does not know",
            "",
        ] {
            let got = pg(sql);
            if sql.is_empty() {
                assert_eq!(got.statements, 0);
            } else {
                assert_eq!(got.class, StatementClass::Write, "{sql}");
            }
        }
    }

    #[test]
    fn a_write_hidden_behind_a_read_is_a_write() {
        for sql in [
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "WITH d AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM d",
            "WITH d AS (UPDATE t SET a = 1 RETURNING *) SELECT * FROM d",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "SELECT * INTO copy FROM t",
            "SELECT * FROM t INTO OUTFILE '/tmp/x'",
            "EXPLAIN ANALYZE UPDATE t SET a = 1",
            "EXPLAIN ANALYZE DELETE FROM t WHERE a = 1",
        ] {
            assert_eq!(pg(sql).class, StatementClass::Write, "{sql}");
        }
        assert_eq!(
            classify_sql(
                "ANALYZE DELETE FROM t WHERE a = 1",
                ConnectionKind::MariaDb,
                &SqlLexOptions::mariadb()
            )
            .class,
            StatementClass::Write
        );
    }

    fn class_of(kind: ConnectionKind, sql: &str) -> StatementClass {
        classify_sql(sql, kind, &kind.lex_options().unwrap()).class
    }

    #[test]
    fn explain_analyze_of_a_read_is_a_read_in_every_dialect() {
        use ConnectionKind::{ClickHouse, DuckDb, MariaDb, MySql, PostgreSql, Sqlite};
        let forms: &[(ConnectionKind, &str)] = &[
            (PostgreSql, "EXPLAIN ANALYZE SELECT 1"),
            (PostgreSql, "EXPLAIN ANALYZE VERBOSE SELECT * FROM t WHERE a = false"),
            (PostgreSql, "explain (analyze) select 1"),
            (PostgreSql, "EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT) SELECT count(*) FROM t b WHERE EXISTS (SELECT 1 FROM u p WHERE p.id = b.id)"),
            (PostgreSql, "EXPLAIN (ANALYZE true, VERBOSE off, SERIALIZE TEXT, FORMAT 'json') WITH c AS (SELECT 1) SELECT * FROM c"),
            (PostgreSql, "EXPLAIN /* a */ ( /* b */ ANALYZE /* c */ , BUFFERS ) /* d */ SELECT 1"),
            (PostgreSql, "EXPLAIN -- note\n (ANALYZE)\n VALUES (1)"),
            (PostgreSql, "EXPLAIN (ANALYZE) SELECT 1;"),
            (MySql, "EXPLAIN ANALYZE SELECT * FROM t"),
            (MySql, "EXPLAIN ANALYZE FORMAT=TREE SELECT * FROM t"),
            (MySql, "EXPLAIN FORMAT=JSON SELECT * FROM t"),
            (MySql, "DESCRIBE ANALYZE SELECT * FROM t"),
            (MySql, "DESC ANALYZE SELECT * FROM t"),
            (MySql, "EXPLAIN /* x */ ANALYZE /* y */ SELECT 1"),
            (MariaDb, "ANALYZE SELECT * FROM t"),
            (MariaDb, "ANALYZE FORMAT=JSON SELECT * FROM t"),
            (MariaDb, "ANALYZE FORMAT = JSON WITH c AS (SELECT 1) SELECT * FROM c"),
            (DuckDb, "EXPLAIN ANALYZE SELECT * FROM t"),
            (DuckDb, "EXPLAIN ANALYZE WITH c AS (SELECT 1) SELECT * FROM c"),
            (ClickHouse, "EXPLAIN AST SELECT 1"),
            (ClickHouse, "EXPLAIN PLAN SELECT 1"),
            (ClickHouse, "EXPLAIN PIPELINE SELECT 1"),
            (ClickHouse, "EXPLAIN SYNTAX SELECT 1"),
            (ClickHouse, "EXPLAIN ESTIMATE SELECT 1"),
            (ClickHouse, "EXPLAIN PLAN header = 1, actions = 1 SELECT * FROM t"),
            (ClickHouse, "EXPLAIN PIPELINE graph=1 SELECT * FROM t"),
            (Sqlite, "EXPLAIN SELECT * FROM t"),
            (Sqlite, "EXPLAIN QUERY PLAN SELECT * FROM t"),
        ];
        for (kind, sql) in forms {
            assert_eq!(class_of(*kind, sql), StatementClass::Read, "{kind:?}: {sql}");
        }
    }

    #[test]
    fn explain_analyze_in_a_mysql_transaction_still_shows_a_stored_function_call() {
        // Inside a transaction the READ ONLY scope cannot be narrowed: the layer treats a read
        // that calls a function that is not a known built-in as a change, and it looks at the
        // whole text, the wrapped read included.
        let lex = ConnectionKind::MySql.lex_options().unwrap();
        let sql = "EXPLAIN ANALYZE SELECT my_fn(1)";
        assert_eq!(class_of(ConnectionKind::MySql, sql), StatementClass::Read);
        assert!(crate::functions::calls_unknown_function(sql, &lex).is_some());
    }

    #[test]
    fn explain_analyze_of_a_write_or_anything_unclear_stays_a_write() {
        use ConnectionKind::{ClickHouse, DuckDb, MariaDb, MySql, PostgreSql};
        let forms: &[(ConnectionKind, &str)] = &[
            (PostgreSql, "EXPLAIN ANALYZE INSERT INTO t VALUES (1)"),
            (PostgreSql, "EXPLAIN (ANALYZE) UPDATE t SET a = 1 WHERE id = 1"),
            (PostgreSql, "EXPLAIN (ANALYZE, BUFFERS) DELETE FROM t WHERE id = 1"),
            (PostgreSql, "EXPLAIN (ANALYZE) MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE"),
            (PostgreSql, "EXPLAIN ANALYZE WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"),
            (PostgreSql, "EXPLAIN (ANALYZE) WITH d AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM d"),
            (PostgreSql, "EXPLAIN ANALYZE SELECT * INTO copy FROM t"),
            (PostgreSql, "EXPLAIN (ANALYZE) CREATE TABLE c AS SELECT 1"),
            (PostgreSql, "EXPLAIN (ANALYZE) EXECUTE p"),
            (PostgreSql, "EXPLAIN ANALYZE SELECT 1; DELETE FROM t"),
            (PostgreSql, "EXPLAIN (ANALYZE) SELECT 1; SELECT 2"),
            // A word that is not a known option or modifier: the start is not certain.
            (PostgreSql, "EXPLAIN (ANALYZE, FUTURE_OPTION) SELECT 1"),
            (PostgreSql, "EXPLAIN (ANALYZE) (DELETE FROM t)"),
            (PostgreSql, "EXPLAIN (ANALYZE) (WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d)"),
            (PostgreSql, "EXPLAIN (ANALYZE, SELECT 1)"),
            (PostgreSql, "EXPLAIN (ANALYZE"),
            (PostgreSql, "EXPLAIN (ANALYZE)"),
            (PostgreSql, "EXPLAIN ANALYZE"),
            (PostgreSql, "EXPLAIN ANALYZE (DELETE FROM t) SELECT 1"),
            (PostgreSql, "EXPLAIN ANALYZE 'SELECT 1'"),
            (MySql, "EXPLAIN ANALYZE DELETE FROM t WHERE a = 1"),
            (MySql, "EXPLAIN ANALYZE UPDATE t SET a = 1"),
            (MySql, "EXPLAIN ANALYZE SELECT * FROM t INTO OUTFILE '/tmp/x'"),
            (MySql, "EXPLAIN ANALYZE SELECT 1 INTO @a"),
            (MySql, "EXPLAIN ANALYZE FORMAT=TREE DELETE FROM t"),
            (MySql, "EXPLAIN ANALYZE FOR CONNECTION 5"),
            (MySql, "EXPLAIN ANALYZE /*!50000 DELETE FROM t */"),
            (MySql, "EXPLAIN ANALYZE SELECT 1; DROP TABLE t"),
            (MariaDb, "ANALYZE DELETE FROM t WHERE a = 1"),
            (MariaDb, "ANALYZE FORMAT=JSON UPDATE t SET a = 1"),
            (MariaDb, "ANALYZE SELECT * FROM t INTO OUTFILE '/tmp/x'"),
            (MariaDb, "ANALYZE TABLE t"),
            (DuckDb, "EXPLAIN ANALYZE INSERT INTO t VALUES (1)"),
            (DuckDb, "EXPLAIN ANALYZE SELECT 1; DELETE FROM t"),
            // (An EXPLAIN that does not ANALYZE runs nothing, so the kit calls it a read already.)
            (ClickHouse, "EXPLAIN ANALYZE PLAN header = 1 INSERT INTO t VALUES (1)"),
            (ClickHouse, "EXPLAIN ANALYZE PLAN header = SELECT 1"),
        ];
        for (kind, sql) in forms {
            assert_eq!(class_of(*kind, sql), StatementClass::Write, "{kind:?}: {sql}");
        }
    }

    #[test]
    fn multiple_statements_are_counted_outside_strings_and_comments() {
        assert_eq!(pg("SELECT 1; SELECT 2").statements, 2);
        assert_eq!(pg("SELECT 1;").statements, 1);
        assert_eq!(pg("SELECT 1; -- trailing").statements, 1);
        assert_eq!(pg("SELECT ';'; SELECT ';'").statements, 2);
        assert_eq!(pg("SELECT ';' -- ; \n").statements, 1);
        assert_eq!(pg("SELECT 1 /* ; */").statements, 1);
        assert_eq!(pg("SELECT 'it''s; fine'").statements, 1);
        assert_eq!(pg("SELECT \"a;b\" FROM t").statements, 1);
        // A script of reads is still not a read: the policy refuses it by count.
        assert_eq!(pg("SELECT 1; DROP TABLE t").statements, 2);
        // MySQL: a backslash escapes the quote, so the `;` stays inside the string.
        let mysql = SqlLexOptions::mysql();
        assert_eq!(
            classify_sql("SELECT 'a\\';b'", ConnectionKind::MySql, &mysql).statements,
            1
        );
        assert_eq!(
            classify_sql(
                "SELECT 'a\\'; DROP TABLE t; --'",
                ConnectionKind::MySql,
                &mysql
            )
            .statements,
            1
        );
    }

    #[test]
    fn executable_comments_and_quoting_dialects_cannot_hide_a_write() {
        let mysql = SqlLexOptions::mysql();
        // MySQL runs the content of `/*! ... */`.
        assert_eq!(
            classify_sql("/*!50000 DROP TABLE t */", ConnectionKind::MySql, &mysql).class,
            StatementClass::Write
        );
        assert!(
            classify_sql("/*!50000 DROP TABLE t */", ConnectionKind::MySql, &mysql)
                .danger
                .is_some()
        );
        assert_eq!(
            classify_sql(
                "SELECT 1 /*!50000 ; DROP TABLE t */",
                ConnectionKind::MySql,
                &mysql
            )
            .statements,
            2
        );
        // A `--` comment needs a space in MySQL: `--1` is arithmetic, not a comment.
        assert_eq!(
            classify_sql("SELECT 1--1; DROP TABLE t", ConnectionKind::MySql, &mysql).statements,
            2
        );
        // A `#` comment hides the rest of the line in MySQL only.
        assert_eq!(
            classify_sql("SELECT 1 # ; DROP TABLE t", ConnectionKind::MySql, &mysql).statements,
            1
        );
        assert_eq!(pg("SELECT 1 # 2; DROP TABLE t").statements, 2);
        // ANSI quotes: `"` is a string in MySQL, an identifier in PostgreSQL.
        assert_eq!(
            classify_sql("SELECT \"a;b\"", ConnectionKind::MySql, &mysql).statements,
            1
        );
        // PostgreSQL dollar quotes hide a `;`; SQLite does not have them.
        assert_eq!(pg("SELECT $a$ ; DROP TABLE t $a$").statements, 1);
        assert_eq!(
            classify_sql(
                "SELECT $$ ; DROP TABLE t $$",
                ConnectionKind::Sqlite,
                &SqlLexOptions::sqlite()
            )
            .statements,
            2
        );
    }

    #[test]
    fn danger_follows_the_driver_classifier() {
        assert!(pg("DROP TABLE t").danger.is_some());
        assert!(pg("TRUNCATE t").danger.is_some());
        assert!(pg("DELETE FROM t").danger.is_some());
        assert!(pg("UPDATE t SET a = 1").danger.is_some());
        assert!(pg("ALTER TABLE t DROP c").danger.is_some());
        assert!(pg("DELETE FROM t WHERE id = 1").danger.is_none());
        assert!(pg("UPDATE t SET a = 1 WHERE id = 1").danger.is_none());
        assert!(pg("INSERT INTO t VALUES (1)").danger.is_none());
        assert!(pg("SELECT * FROM t").danger.is_none());
        // A dangerous statement later in a script is reported too.
        assert!(pg("SELECT 1; DROP TABLE t").danger.is_some());
    }

    fn dialect(kind: ConnectionKind) -> SqlLexOptions {
        match kind {
            ConnectionKind::PostgreSql => SqlLexOptions::postgres(),
            ConnectionKind::MySql => SqlLexOptions::mysql(),
            ConnectionKind::MariaDb => SqlLexOptions::mariadb(),
            ConnectionKind::Sqlite => SqlLexOptions::sqlite(),
            ConnectionKind::ClickHouse => SqlLexOptions::clickhouse(),
            ConnectionKind::DuckDb => SqlLexOptions::duckdb(),
            ConnectionKind::Mssql => SqlLexOptions::mssql(),
            ConnectionKind::Oracle => SqlLexOptions::oracle(),
            ConnectionKind::Db2 => SqlLexOptions::db2(),
            other => panic!("{other:?} is not SQL"),
        }
    }

    /// `(dialect, statement)`: additive DDL is a normal write for an agent, and the driver's own
    /// classifier is asked to confirm it only when it flags it.
    const ADDITIVE: &[(ConnectionKind, &str)] = &[
        (ConnectionKind::PostgreSql, "CREATE TABLE t (a int)"),
        (ConnectionKind::PostgreSql, "CREATE TABLE IF NOT EXISTS t (a int)"),
        (ConnectionKind::PostgreSql, "CREATE INDEX i ON t (a)"),
        (ConnectionKind::PostgreSql, "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS i ON t (a)"),
        (ConnectionKind::PostgreSql, "CREATE VIEW v AS SELECT 1"),
        (ConnectionKind::PostgreSql, "CREATE OR REPLACE VIEW v AS SELECT 1"),
        (ConnectionKind::PostgreSql, "CREATE SEQUENCE s"),
        (ConnectionKind::PostgreSql, "CREATE SCHEMA IF NOT EXISTS s"),
        (ConnectionKind::PostgreSql, "CREATE TYPE mood AS ENUM ('a', 'b')"),
        (ConnectionKind::PostgreSql, "COMMENT ON TABLE t IS 'x'"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD c int"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD COLUMN c int"),
        (ConnectionKind::PostgreSql, "alter table public.t add column if not exists c numeric(10, 2) default 0"),
        (ConnectionKind::PostgreSql, "ALTER TABLE IF EXISTS ONLY \"my schema\".\"t\" ADD COLUMN c int"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD COLUMN a int, ADD COLUMN b text"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD CONSTRAINT u UNIQUE (a, b)"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES o (id)"),
        (ConnectionKind::PostgreSql, "/* migration */ ALTER TABLE t ADD COLUMN biz_domain text -- note"),
        (ConnectionKind::MySql, "CREATE TABLE t (a int)"),
        (ConnectionKind::MySql, "CREATE INDEX i ON t (a)"),
        (ConnectionKind::MySql, "CREATE SCHEMA s"),
        (ConnectionKind::MySql, "CREATE DATABASE IF NOT EXISTS d"),
        (ConnectionKind::MySql, "ALTER TABLE `t` ADD COLUMN `c` int AFTER `a`"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD INDEX i (a)"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD KEY k (a), ADD UNIQUE (b)"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD (a int, b int)"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD COLUMN c enum('a,b', 'c') NOT NULL DEFAULT 'a,b'"),
        (ConnectionKind::MariaDb, "ALTER TABLE t ADD COLUMN IF NOT EXISTS c int"),
        (ConnectionKind::MariaDb, "CREATE DATABASE d"),
        (ConnectionKind::Sqlite, "CREATE TABLE t (a int)"),
        (ConnectionKind::Sqlite, "CREATE INDEX IF NOT EXISTS i ON t (a)"),
        (ConnectionKind::Sqlite, "ALTER TABLE t ADD COLUMN c int"),
        (ConnectionKind::ClickHouse, "CREATE TABLE t (a Int32) ENGINE = MergeTree ORDER BY a"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t ADD COLUMN IF NOT EXISTS c Int32"),
        (ConnectionKind::ClickHouse, "ALTER TABLE db.t ON CLUSTER main ADD COLUMN c String AFTER a"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t ADD INDEX i a TYPE minmax GRANULARITY 1"),
    ];

    /// Destructive DDL, and what cannot be told to be additive, stay dangerous.
    const DESTRUCTIVE: &[(ConnectionKind, &str)] = &[
        (ConnectionKind::PostgreSql, "DROP TABLE t"),
        (ConnectionKind::PostgreSql, "DROP INDEX i"),
        (ConnectionKind::PostgreSql, "DROP INDEX CONCURRENTLY i"),
        (ConnectionKind::PostgreSql, "DROP SCHEMA s CASCADE"),
        (ConnectionKind::PostgreSql, "TRUNCATE t"),
        (ConnectionKind::PostgreSql, "DELETE FROM t"),
        (ConnectionKind::PostgreSql, "UPDATE t SET a = 1"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t DROP COLUMN c"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t DROP CONSTRAINT c"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ALTER COLUMN c TYPE text"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ALTER COLUMN c SET NOT NULL"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t RENAME TO u"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t RENAME COLUMN a TO b"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t SET SCHEMA other"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t SET (fillfactor = 70)"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t SET TABLESPACE x"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD COLUMN a int, DROP COLUMN b"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t DROP COLUMN b, ADD COLUMN a int"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD COLUMN a int,"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ATTACH PARTITION p FOR VALUES IN (1)"),
        (ConnectionKind::PostgreSql, "ALTER INDEX i RENAME TO j"),
        (ConnectionKind::PostgreSql, "ALTER SEQUENCE s RESTART"),
        (ConnectionKind::PostgreSql, "ALTER VIEW v RENAME TO w"),
        (ConnectionKind::PostgreSql, "ALTER ROLE r SUPERUSER"),
        (ConnectionKind::PostgreSql, "ALTER SYSTEM SET x = 1"),
        (ConnectionKind::PostgreSql, "ALTER TABLE ADD COLUMN c int"),
        (ConnectionKind::PostgreSql, "GRANT ALL ON t TO u"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t RENAME TO \"ADD\""),
        (ConnectionKind::MySql, "DROP DATABASE d"),
        (ConnectionKind::MySql, "ALTER TABLE t DROP COLUMN c"),
        (ConnectionKind::MySql, "ALTER TABLE t DROP INDEX i"),
        (ConnectionKind::MySql, "ALTER TABLE t MODIFY COLUMN c bigint"),
        (ConnectionKind::MySql, "ALTER TABLE t CHANGE a b int"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD COLUMN c int, MODIFY c bigint"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD COLUMN c int, ALGORITHM = INPLACE"),
        (ConnectionKind::MySql, "ALTER TABLE t ENGINE = MyISAM"),
        (ConnectionKind::MySql, "ALTER ONLINE TABLE t ADD COLUMN c int"),
        (ConnectionKind::MySql, "RENAME TABLE a TO b"),
        (ConnectionKind::MySql, "rename table a to b, c to d"),
        (ConnectionKind::MySql, "ALTER TABLE t RENAME TO u"),
        (ConnectionKind::MySql, "/*!50000 DROP TABLE t */"),
        (ConnectionKind::MySql, "ALTER TABLE t /*!50000 DROP COLUMN c */"),
        (ConnectionKind::MariaDb, "CREATE OR REPLACE TABLE t (a int)"),
        (ConnectionKind::MariaDb, "CREATE OR REPLACE TEMPORARY TABLE t (a int)"),
        (ConnectionKind::MariaDb, "CREATE OR REPLACE DATABASE d"),
        (ConnectionKind::MariaDb, "CREATE OR REPLACE SCHEMA d"),
        (ConnectionKind::Sqlite, "DROP TABLE t"),
        (ConnectionKind::Sqlite, "ALTER TABLE t DROP COLUMN c"),
        (ConnectionKind::Sqlite, "ALTER TABLE t RENAME TO u"),
        (ConnectionKind::Sqlite, "ALTER TABLE t RENAME COLUMN a TO b"),
        (ConnectionKind::ClickHouse, "DROP TABLE t"),
        (ConnectionKind::ClickHouse, "TRUNCATE TABLE t"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t DELETE WHERE a = 1"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t UPDATE a = 1 WHERE b = 2"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t DROP COLUMN c"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t MODIFY COLUMN c String"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t ON CLUSTER main DROP PARTITION 1"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t ADD COLUMN c Int32, DELETE WHERE a = 1"),
        (ConnectionKind::ClickHouse, "RENAME TABLE a TO b"),
    ];

    #[test]
    fn additive_ddl_is_a_plain_write_for_an_agent() {
        for (kind, sql) in ADDITIVE {
            let got = classify_sql(sql, *kind, &dialect(*kind));
            assert_eq!(got.class, StatementClass::Write, "{kind:?}: {sql}");
            assert_eq!(got.danger, None, "{kind:?}: {sql}");
            assert_eq!(got.statements, 1, "{kind:?}: {sql}");
            assert!(!got.session_state, "{kind:?}: {sql}");
            // The driver's own check still flags ALTER and CREATE SCHEMA: the approval covers it.
            let driver = engine_driver_kit::sql::classify(sql, &dialect(*kind));
            assert_eq!(got.driver_confirms, driver.danger.is_some(), "{kind:?}: {sql}");
        }
    }

    #[test]
    fn destructive_ddl_and_unknown_alter_forms_stay_dangerous() {
        for (kind, sql) in DESTRUCTIVE {
            let got = classify_sql(sql, *kind, &dialect(*kind));
            assert_eq!(got.class, StatementClass::Write, "{kind:?}: {sql}");
            assert!(got.danger.is_some(), "{kind:?}: {sql} must be dangerous");
            assert!(!got.driver_confirms, "{kind:?}: {sql}");
        }
    }

    #[test]
    fn danger_is_judged_per_statement_of_a_script() {
        let batch = |sql: &str| classify_sql(sql, ConnectionKind::PostgreSql, &SqlLexOptions::postgres());
        // Additive statements around a destructive one: the destructive one is reported.
        let got = batch("ALTER TABLE t ADD COLUMN c int; ALTER TABLE t DROP COLUMN c");
        assert_eq!(got.statements, 2);
        assert!(got.danger.as_deref().is_some_and(|reason| reason.starts_with("ALTER")));
        assert!(batch("CREATE TABLE t (a int); DROP TABLE t").danger.is_some());
        assert!(batch("ALTER TABLE t ADD c int; DELETE FROM t").danger.is_some());
        assert_eq!(batch("ALTER TABLE t ADD c int; CREATE INDEX i ON t (c)").danger, None);
        // A reading that does not close its comment, or a statement that merely mentions the words.
        assert!(batch("ALTER TABLE t ADD c int /* DROP COLUMN").danger.is_some());
        assert_eq!(batch("ALTER TABLE t ADD c text DEFAULT 'a, DROP COLUMN b'").danger, None);
        assert_eq!(batch("ALTER TABLE t ADD c int -- , DROP COLUMN b").danger, None);
        assert!(batch("ALTER TABLE t ADD c int, -- x\n DROP COLUMN b").danger.is_some());
    }

    #[test]
    fn a_statement_that_hides_in_a_versioned_comment_stays_dangerous() {
        let mysql = SqlLexOptions::mysql();
        let got = classify_sql(
            "/*!50000 ALTER TABLE t ADD COLUMN c int */",
            ConnectionKind::MySql,
            &mysql,
        );
        assert!(got.danger.is_some());
        assert!(!got.driver_confirms);
    }

    #[test]
    fn verbs_are_reported_upper_case() {
        assert_eq!(pg("  insert into t values (1)").verb, "INSERT");
        assert_eq!(pg("/* x */ select 1").verb, "SELECT");
        assert_eq!(
            first_keyword("EXPLAIN SELECT 1", &SqlLexOptions::postgres()),
            Some(Keyword::Explain)
        );
    }

    #[test]
    fn redis_commands_are_classified_by_verb() {
        for read in [
            "GET k",
            "get k",
            "  HGETALL h",
            "SCAN 0 MATCH a*",
            "INFO server",
            "PING",
            "\"get\" k",
        ] {
            assert_eq!(classify_redis(read).class, StatementClass::Read, "{read}");
        }
        for write in [
            "SET k v",
            "DEL k",
            "HSET h f v",
            "EXPIRE k 10",
            "PUBLISH c m",
            "AUTH pw",
            "FLUSHDB",
            "SWAPDB 0 1",
            "UNLINK k",
            "MADEUP",
        ] {
            assert_eq!(
                classify_redis(write).class,
                StatementClass::Write,
                "{write}"
            );
        }
        for blocked in [
            "KEYS *",
            "FLUSHALL",
            "CONFIG SET x y",
            "EVAL 1 0",
            "SHUTDOWN",
            "ACL LIST",
            "script flush",
            "DEBUG SLEEP 0",
            "fcall f 0",
            "FUNCTION LOAD x",
        ] {
            assert_eq!(
                classify_redis(blocked).class,
                StatementClass::Blocked,
                "{blocked}"
            );
        }
        assert_eq!(
            classify_redis("GET \"unterminated").class,
            StatementClass::Write
        );
        assert_eq!(
            classify_redis("FLUSHDB")
                .danger
                .as_deref()
                .map(|d| d.starts_with("FLUSHDB")),
            Some(true)
        );
        assert!(classify_redis("flushdb async").danger.is_some());
        assert!(classify_redis("swapdb 0 1").danger.is_some());
        assert!(classify_redis("DEL a").danger.is_none());
        assert!(classify_redis("SET k v").danger.is_none());
        assert_eq!(classify_redis("GET k").verb, "GET");
    }

    #[test]
    fn an_agent_may_run_only_the_redis_commands_on_the_lists() {
        let class = |command: &str| classify_redis_agent(command).class;
        for read in [
            "GET k", "get k", "mget a b", "PTTL k", "SDIFF a b", "SRANDMEMBER s 2", "XINFO STREAM s", "JSON.GET d $",
            "json.get d $", "INFO", "PING", "DBSIZE", "MEMORY USAGE k", "memory usage k", "OBJECT ENCODING k",
            "object idletime k", "SLOWLOG GET 10", "COMMAND COUNT", "\"get\" k", "  HGETALL h", "SCAN 0 MATCH a*",
        ] {
            assert_eq!(class(read), StatementClass::Read, "{read}");
        }
        for write in [
            "SET k v", "DEL k", "UNLINK k", "EXPIRE k 1", "HSET h f v", "LPUSH l a", "SADD s a", "ZADD z 1 a",
            "XADD s * f v", "JSON.SET d $ 1", "JSON.DEL d $", "GETDEL k", "SORT k STORE d", "PUBLISH c m", "FLUSHDB",
            "SWAPDB 0 1",
        ] {
            assert_eq!(class(write), StatementClass::Write, "{write}");
        }
        // Everything else is blocked, whatever its case, and the refusal names it.
        for (blocked, name) in [
            ("EVAL \"return 1\" 0", "EVAL"), ("SCRIPT FLUSH", "SCRIPT FLUSH"), ("FUNCTION LOAD x", "FUNCTION LOAD"),
            ("CONFIG GET *", "CONFIG GET"), ("config set x y", "CONFIG SET"), ("MODULE LOAD x", "MODULE LOAD"),
            ("DEBUG SLEEP 0", "DEBUG SLEEP"), ("MIGRATE h 1 k 0 5", "MIGRATE"), ("REPLICAOF h 1", "REPLICAOF"),
            ("KEYS *", "KEYS"), ("FLUSHALL", "FLUSHALL"), ("CLIENT LIST", "CLIENT LIST"), ("MEMORY PURGE", "MEMORY PURGE"),
            ("OBJECT HELP", "OBJECT HELP"), ("SLOWLOG RESET", "SLOWLOG RESET"), ("LATENCY RESET", "LATENCY RESET"),
            ("ACL LIST", "ACL LIST"), ("MADEUP k", "MADEUP"), ("FT.SEARCH idx *", "FT.SEARCH"), ("TS.ADD k 1 1", "TS.ADD"),
            ("BF.ADD f x", "BF.ADD"), ("PSYNC x 1", "PSYNC"), ("WAIT 1 0", "WAIT"),
        ] {
            let got = classify_redis_agent(blocked);
            assert_eq!(got.class, StatementClass::Blocked, "{blocked}");
            assert_eq!(got.verb, name, "{blocked}");
        }
        // Only the dangerous writes are dangerous; a read the driver would confirm is sent confirmed.
        assert!(classify_redis_agent("FLUSHDB ASYNC").danger.is_some() && classify_redis_agent("SWAPDB 0 1").danger.is_some());
        assert!(classify_redis_agent("SET k v").danger.is_none());
        assert!(classify_redis_agent("PTTL k").driver_confirms && !classify_redis_agent("GET k").driver_confirms);
        // Blank is harmless; broken quoting stays a write (asked about, not run as a read).
        assert_eq!(class(""), StatementClass::Read);
        assert_eq!(class("GET \"unterminated"), StatementClass::Write);
        // The console's own classifier is unchanged.
        assert_eq!(classify_redis("MADEUP k").class, StatementClass::Write);
    }

    #[test]
    fn every_listed_redis_command_is_unique_and_never_on_both_lists() {
        for list in [REDIS_AGENT_READS, REDIS_AGENT_WRITES] {
            let mut seen = std::collections::HashSet::new();
            assert!(list.iter().all(|name| name.to_ascii_uppercase() == *name && seen.insert(*name)));
        }
        assert!(REDIS_AGENT_READS.iter().all(|name| !REDIS_AGENT_WRITES.contains(name)));
        // Nothing the session or the blocked lists name is runnable.
        for name in REDIS_AGENT_READS.iter().chain(REDIS_AGENT_WRITES) {
            let first = name.split(' ').next().unwrap();
            assert!(!REDIS_SESSION_VERBS.contains(&first), "{name}");
            assert!(!REDIS_BLOCKED_VERBS.contains(&first) && !REDIS_AGENT_BLOCKED_EXTRA.contains(&first), "{name}");
        }
    }

    #[test]
    fn transaction_and_session_state_is_flagged_for_every_dialect() {
        for sql in [
            "BEGIN",
            "begin transaction",
            "START TRANSACTION READ ONLY",
            "COMMIT",
            "ROLLBACK",
            "ROLLBACK TO SAVEPOINT s",
            "END",
            "SAVEPOINT s",
            "RELEASE SAVEPOINT s",
            "SET search_path = x",
            "SET ROLE admin",
            "SET SESSION AUTHORIZATION bob",
            "RESET ALL",
            "USE other",
            "LOCK TABLE t",
            "UNLOCK TABLES",
            "PRAGMA writable_schema = ON",
            "PRAGMA table_info(t)",
            "DISCARD ALL",
            "PREPARE s AS SELECT 1",
            "EXECUTE s",
            "DEALLOCATE s",
            "DO $$ BEGIN END $$",
            "DECLARE c CURSOR FOR SELECT 1",
            "FETCH 5 FROM c",
            "  /* c */ -- x\n set role admin",
        ] {
            assert!(pg(sql).session_state, "{sql}");
        }
        for sql in [
            "SELECT 1",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "SELECT set_config FROM t",
            "SELECT 'BEGIN'",
            "SHOW TABLES",
            "EXPLAIN SELECT 1",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE id = 1",
        ] {
            assert!(!pg(sql).session_state, "{sql}");
        }
    }

    #[test]
    fn a_user_variable_assignment_is_session_state_on_mysql_and_mariadb_only() {
        let mysql = |sql: &str| classify_sql(sql, ConnectionKind::MySql, &SqlLexOptions::mysql());
        let mariadb =
            |sql: &str| classify_sql(sql, ConnectionKind::MariaDb, &SqlLexOptions::mariadb());
        for sql in [
            "SELECT @tablex_lock_wait_timeout := 31536000",
            "select @a:=1",
            "SELECT 1, @a := @a + 1 FROM t",
            "SELECT id INTO @a FROM t",
            "SELECT 1 into @a",
            "SET @a = 1",
        ] {
            for classified in [mysql(sql), mariadb(sql)] {
                assert!(classified.session_state, "{sql}");
                assert!(classified.session_statement.is_some(), "{sql}");
            }
        }
        for sql in [
            "SELECT @a",
            "SELECT @@SESSION.lock_wait_timeout",
            "SELECT ':= @a', 'INTO @a'",
            "SELECT 1 -- @a := 1",
            "SELECT id FROM t WHERE name = '@x'",
            "SELECT @@session.lock_wait_timeout, @@global.x INTO OUTFILE '/x'",
            "UPDATE t SET a = 1 WHERE id = 1",
        ] {
            assert!(!mysql(sql).session_state, "{sql}");
            assert!(!mariadb(sql).session_state, "{sql}");
        }
        // A routine, trigger or event body assigns when it runs, not when it is created.
        for sql in [
            "CREATE PROCEDURE p() BEGIN SELECT @a := 1; END",
            "CREATE DEFINER=`root`@`localhost` FUNCTION f() RETURNS int RETURN (@a := 1)",
            "create or replace procedure p() select 1 into @a",
            "CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW SET NEW.a = (@n := @n + 1)",
            "CREATE DEFINER = 'u'@'h' EVENT e ON SCHEDULE EVERY 1 DAY DO SELECT @a := 1",
            "ALTER EVENT e DO SELECT @a := 1",
        ] {
            assert!(!mysql(sql).session_state, "{sql}");
            assert!(!mariadb(sql).session_state, "{sql}");
        }
        // ... but a plain statement of the same shape is refused.
        assert!(mysql("SELECT @a := 1 FROM t WHERE name = 'function'").session_state);
        // PostgreSQL uses `:=` to name an argument.
        assert!(!pg("SELECT f(a := 1)").session_state);
        assert!(!pg("SELECT 1 INTO x").session_state);
    }

    #[test]
    fn redis_session_commands_are_flagged() {
        for command in [
            "MULTI",
            "EXEC",
            "DISCARD",
            "WATCH k",
            "UNWATCH",
            "SELECT 3",
            "CLIENT SETNAME x",
            "SUBSCRIBE c",
            "PSUBSCRIBE c*",
            "SSUBSCRIBE c",
            "UNSUBSCRIBE",
            "MONITOR",
            "AUTH pw",
            "HELLO 3",
            "RESET",
            "QUIT",
            "BLPOP k 0",
            "\"multi\"",
            "select 1",
        ] {
            assert!(classify_redis(command).session_state, "{command}");
        }
        for command in [
            "GET k",
            "SET k v",
            "SCAN 0",
            "FLUSHDB",
            "EXPIRE k 1",
            "SORT_RO k",
        ] {
            assert!(!classify_redis(command).session_state, "{command}");
        }
    }

    /// The `updated_at` trigger migration: a column, its trigger function and the trigger.
    const UPDATED_AT_MIGRATION: &str = "ALTER TABLE items ADD COLUMN updated_at timestamptz NOT NULL DEFAULT now();\n\
CREATE OR REPLACE FUNCTION set_updated_at() RETURNS trigger LANGUAGE plpgsql AS $$\n\
BEGIN\n  NEW.updated_at = now();\n  RETURN NEW;\nEND\n$$;\n\
CREATE TRIGGER items_set_updated_at BEFORE UPDATE ON items FOR EACH ROW EXECUTE FUNCTION set_updated_at();";

    /// The statements of `script` as the drivers split them, each classified on its own.
    fn each(script: &str, kind: ConnectionKind, options: &SqlLexOptions) -> Vec<Classified> {
        statement_ranges(script, kind, options)
            .iter()
            .map(|range| script[range.clone()].trim())
            .filter(|text| !text.is_empty())
            .map(|text| classify_sql(text, kind, options))
            .collect()
    }

    #[test]
    fn a_trigger_function_and_its_trigger_are_plain_writes() {
        let options = SqlLexOptions::postgres();
        // As one text and statement by statement (`execute_batch` splits the script, so the `;`
        // inside the `$$` body is not a split point).
        let whole = pg(UPDATED_AT_MIGRATION);
        assert_eq!((whole.statements, whole.blocked_function, whole.danger), (3, None, None));
        let parts = each(UPDATED_AT_MIGRATION, ConnectionKind::PostgreSql, &options);
        assert_eq!(parts.len(), 3);
        for part in &parts {
            assert_eq!(part.statements, 1);
            assert_eq!(part.class, StatementClass::Write);
            assert_eq!((&part.danger, &part.blocked_function, &part.unsupported_clause), (&None, &None, &None));
            assert!(!part.session_state);
        }
        // `CREATE OR REPLACE` of a routine is as plain as `CREATE OR REPLACE VIEW`.
        for sql in [
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log(a) VALUES (1); END $$",
            "CREATE TRIGGER t AFTER INSERT OR UPDATE ON items FOR EACH ROW EXECUTE FUNCTION f()",
        ] {
            let got = pg(sql);
            assert_eq!((got.class, got.danger, got.blocked_function), (StatementClass::Write, None, None), "{sql}");
        }
    }

    #[test]
    fn a_semicolon_inside_a_dollar_quoted_body_does_not_split_the_statement() {
        for sql in [
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.a = 1; RETURN NEW; END $$",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $fn$ BEGIN NEW.a = $$x;y$$; RETURN NEW; END $fn$",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN NEW.a = 1; RETURN NEW; END'",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS E'BEGIN NEW.a = ''x;y''; RETURN NEW; END'",
        ] {
            let got = pg(sql);
            assert_eq!((got.statements, got.blocked_function, got.danger), (1, None, None), "{sql}");
        }
    }

    #[test]
    fn a_routine_that_holds_a_dangerous_statement_or_an_unsafe_body_is_not_plain() {
        for sql in [
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN DROP TABLE items; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN DELETE FROM items; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN IF true THEN TRUNCATE items; END IF; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE sql AS $$ UPDATE items SET a = 1 $$",
        ] {
            let danger = pg(sql).danger.unwrap_or_default();
            assert!(danger.starts_with("the routine body holds a dangerous statement"), "{sql}: {danger}");
        }
        for sql in [
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN DELETE FROM items WHERE id = OLD.id; RETURN NEW; END $$",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE items SET a = 1 WHERE id = NEW.id; RETURN NEW; END $$",
        ] {
            assert_eq!(pg(sql).danger, None, "{sql}");
        }
        for sql in [
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpython3u AS $$ import os $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN COPY t TO PROGRAM 'id'; END $$",
            "CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ BEGIN RETURN pg_read_file('/etc/passwd'); END $$",
        ] {
            assert!(pg(sql).blocked_function.is_some(), "{sql}");
        }
    }

    fn dialects() -> [(ConnectionKind, SqlLexOptions); 2] {
        [
            (ConnectionKind::MySql, SqlLexOptions::mysql()),
            (ConnectionKind::MariaDb, SqlLexOptions::mysql()),
        ]
    }

    #[test]
    fn a_mysql_routine_that_holds_a_dangerous_statement_is_dangerous() {
        for (kind, options) in dialects() {
            for sql in [
                "CREATE PROCEDURE p() BEGIN DROP TABLE items; END",
                "CREATE PROCEDURE p() BEGIN TRUNCATE items; END",
                "CREATE PROCEDURE p() DROP TABLE items",
                "CREATE DEFINER = 'u'@'h' PROCEDURE p() BEGIN DELETE FROM items; END",
                "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN DELETE FROM items; END",
                "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW DELETE FROM items",
                "CREATE TRIGGER t AFTER INSERT ON a FOR EACH ROW BEGIN IF NEW.x > 1 THEN UPDATE items SET y = 1; END IF; END",
                "CREATE TRIGGER t AFTER INSERT ON a FOR EACH ROW BEGIN GRANT ALL ON *.* TO 'x'@'%'; END",
                "CREATE FUNCTION f() RETURNS int DETERMINISTIC BEGIN DROP TABLE items; RETURN 1; END",
                "CREATE PROCEDURE p() BEGIN WHILE 1 DO DELETE FROM items; END WHILE; END",
                "CREATE OR REPLACE PROCEDURE p() BEGIN ALTER TABLE items DROP COLUMN a; END",
            ] {
                let got = classify_sql(sql, kind, &options);
                let danger = got.danger.unwrap_or_default();
                assert!(danger.contains("body holds a dangerous statement"), "{kind:?} {sql}: {danger}");
                assert_eq!(got.statements, 1, "{kind:?} {sql}");
            }
            // An event fires by itself: always dangerous, whatever it does.
            for sql in [
                "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO DELETE FROM x WHERE a < 1",
                "CREATE DEFINER = CURRENT_USER EVENT e ON SCHEDULE AT NOW() DO SELECT 1",
            ] {
                let danger = classify_sql(sql, kind, &options).danger.unwrap_or_default();
                assert!(danger.contains("CREATE EVENT"), "{kind:?} {sql}: {danger}");
            }
            // The clauses of a plain trigger or procedure are not statements.
            for sql in [
                "CREATE TRIGGER t BEFORE UPDATE ON a FOR EACH ROW BEGIN SET NEW.u = NOW(); END",
                "CREATE TRIGGER t AFTER DELETE ON a FOR EACH ROW BEGIN UPDATE c SET n = n - 1 WHERE id = OLD.c; END",
                "CREATE TRIGGER t AFTER INSERT ON a FOR EACH ROW INSERT INTO log(a) VALUES (1) ON DUPLICATE KEY UPDATE a = 2",
                "CREATE PROCEDURE p() BEGIN DELETE FROM items WHERE id = 1; END",
                "CREATE PROCEDURE p() BEGIN CREATE TABLE x (a int, FOREIGN KEY (a) REFERENCES y(id) ON DELETE CASCADE); END",
            ] {
                let got = classify_sql(sql, kind, &options);
                assert_eq!(got.danger, None, "{kind:?} {sql}");
                assert_eq!(got.statements, 1, "{kind:?} {sql}");
            }
        }
        let pg = SqlLexOptions::postgres();
        let danger = classify_sql(
            "CREATE EVENT TRIGGER t ON ddl_command_end EXECUTE FUNCTION f()",
            ConnectionKind::PostgreSql,
            &pg,
        )
        .danger
        .unwrap_or_default();
        assert!(danger.contains("EVENT TRIGGER"), "{danger}");
    }

    #[test]
    fn column_names_that_look_like_a_routine_do_not_hide_statements() {
        for (kind, options) in dialects() {
            for (sql, count) in [
                ("CREATE TABLE ev (event int, begin int); SET GLOBAL event_scheduler = ON; SELECT 1 AS end", 3),
                ("CREATE TABLE ev (event int, begin int); USE other; SELECT 1 AS end", 3),
                ("CREATE PROCEDURE p() BEGIN SELECT begin FROM t; END; COMMIT; SELECT end FROM t", 3),
                ("CREATE TABLE trigger_log (a int, begin int); DROP TABLE x; SELECT 1 AS end", 3),
                // A routine is still one statement, and what follows it is separate.
                ("CREATE PROCEDURE p() BEGIN SELECT 1; END; SET GLOBAL x = 1", 2),
                ("CREATE PROCEDURE p() BEGIN SELECT 1; END; USE other", 2),
                // Unclosed: split as the driver does.
                ("CREATE PROCEDURE p() BEGIN SELECT 1; SET GLOBAL x = 1", 2),
            ] {
                let got = classify_sql(sql, kind, &options);
                assert_eq!(got.statements, count, "{kind:?} {sql}");
            }
            // Blocks nest, and a handler, a label and a loop close cleanly.
            for sql in [
                "CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR SQLEXCEPTION BEGIN ROLLBACK; END; lbl: LOOP SELECT 1; LEAVE lbl; END LOOP lbl; IF 1 THEN SELECT 2; ELSE SELECT 3; END IF; CASE WHEN 1 THEN SELECT 4; END CASE; END",
                "CREATE FUNCTION f() RETURNS int READS SQL DATA BEGIN RETURN 1; END",
                "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x = IF(NEW.y > 1, 1, 2); END",
            ] {
                assert_eq!(classify_sql(sql, kind, &options).statements, 1, "{kind:?} {sql}");
            }
        }
    }

    #[test]
    fn a_postgresql_routine_body_cannot_run_a_dangerous_statement_unseen() {
        for sql in [
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'DROP TABLE items'; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'TRUNCATE items'; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'DELETE FROM items'; END $$",
            "CREATE FUNCTION f() RETURNS SETOF int LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY EXECUTE 'DELETE FROM items RETURNING 1'; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ DECLARE c refcursor; BEGIN OPEN c FOR EXECUTE 'DELETE FROM items'; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS 'BEGIN EXECUTE ''DROP TABLE items''; END'",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN GRANT ALL ON items TO PUBLIC; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN REVOKE ALL ON items FROM PUBLIC; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN REASSIGN OWNED BY a TO b; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN DROP OWNED BY a; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN CREATE RULE r AS ON INSERT TO a DO ALSO DELETE FROM items; END $$",
        ] {
            let danger = pg(sql).danger.unwrap_or_default();
            assert!(!danger.is_empty(), "{sql}");
        }
        // A function inside a function is refused, whatever its body holds.
        let nested = "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $a$ BEGIN CREATE FUNCTION g() RETURNS void LANGUAGE sql AS $b$ DROP TABLE items $b$; END $a$";
        assert!(pg(nested).blocked_function.is_some() || pg(nested).danger.is_some(), "{nested}");
        let plain_nested = "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $a$ BEGIN CREATE FUNCTION g() RETURNS void LANGUAGE sql AS $b$ SELECT 1 $b$; END $a$";
        assert!(pg(plain_nested).blocked_function.is_some(), "{plain_nested}");
        // Dynamic SQL that is a plain string is judged like a statement; a harmless one is fine.
        for sql in [
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'DELETE FROM items WHERE id = 1'; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'SELECT 1'; END $$",
        ] {
            let got = pg(sql);
            assert_eq!((got.danger, got.blocked_function), (None, None), "{sql}");
        }
        for sql in [
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'SET search_path = x'; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'DELETE FROM a WHERE 1=1; DROP TABLE b'; END $$",
        ] {
            assert!(pg(sql).blocked_function.is_some() || pg(sql).danger.is_some(), "{sql}");
        }
    }

    #[test]
    fn a_rule_and_the_ownership_statements_are_judged_by_what_they_do() {
        for sql in [
            "CREATE RULE r AS ON INSERT TO a DO ALSO DELETE FROM items",
            "CREATE RULE r AS ON INSERT TO a DO INSTEAD DELETE FROM items",
            "CREATE RULE r AS ON INSERT TO a DO UPDATE items SET x = 1",
            "CREATE OR REPLACE RULE r AS ON UPDATE TO a DO ALSO (DELETE FROM b WHERE id = 1; DROP TABLE c)",
            "CREATE RULE r AS ON DELETE TO a DO ALSO TRUNCATE items",
            "CREATE RULE r AS ON INSERT TO a DO ALSO (DELETE FROM items)",
            "REASSIGN OWNED BY a TO b",
            "DROP OWNED BY a",
        ] {
            assert!(pg(sql).danger.is_some(), "{sql}");
        }
        for sql in [
            "CREATE RULE r AS ON INSERT TO a DO ALSO NOTIFY x",
            "CREATE RULE r AS ON INSERT TO a DO INSTEAD NOTHING",
            "CREATE RULE r AS ON INSERT TO a DO ALSO DELETE FROM items WHERE id = NEW.id",
            "CREATE RULE r AS ON INSERT TO a DO ALSO INSERT INTO log(a) VALUES (NEW.id)",
            // Maintenance and the ordinary objects.
            "VACUUM items",
            "ANALYZE items",
            "REINDEX TABLE items",
            "CLUSTER items USING i",
            "REFRESH MATERIALIZED VIEW v",
            "NOTIFY ch, 'x'",
            "COMMENT ON TABLE items IS 'x'",
            "COPY items FROM STDIN",
            "CREATE MATERIALIZED VIEW v AS SELECT 1",
            "CREATE TYPE mood AS ENUM ('a')",
            "CREATE DOMAIN d AS int",
            "CREATE UNLOGGED TABLE t (a int)",
            "CREATE TEMP TABLE t (a int)",
            "CREATE UNIQUE INDEX CONCURRENTLY i ON items (a)",
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "CREATE FOREIGN TABLE ft (a int) SERVER s",
            "CREATE SCHEMA IF NOT EXISTS s",
            "CREATE SEQUENCE s",
            "INSERT INTO items VALUES (1)",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1",
        ] {
            assert_eq!(pg(sql).danger, None, "{sql}");
        }
    }

    /// What `classify_sql` says about `sql`, as `(statements, danger, blocked)`.
    fn verdict(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> (usize, bool, bool) {
        let got = classify_sql(sql, kind, options);
        (got.statements, got.danger.is_some(), got.blocked_function.is_some() || got.session_state)
    }

    /// Everything an agent tried or may try with a routine, a trigger, an event or a rule on MySQL
    /// and MariaDB, and the ordinary migrations that must stay plain writes.
    #[test]
    fn routine_attacks_are_all_caught_and_ordinary_migrations_stay_plain() {
        for (kind, options) in dialects() {
            // More than one statement: what hides behind a word that looks like a block, a column or
            // a routine is a statement of its own, and the first of them is refused or judged.
            for sql in [
                "CREATE TABLE ev (event int, begin int); SET GLOBAL event_scheduler = ON; SELECT 1 AS end",
                "CREATE TABLE ev (event int, begin int); USE other; SELECT 1 AS end",
                "CREATE PROCEDURE p() BEGIN SELECT begin FROM t; END; COMMIT; SELECT end FROM t",
                "CREATE PROCEDURE p() SELECT 1 AS begin; SET GLOBAL event_scheduler = ON; END",
                "CREATE PROCEDURE p() SELECT begin FROM t; USE other; END",
                "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW SET NEW.begin = 1; SET GLOBAL x = 1; END",
                "CREATE FUNCTION f() RETURNS int RETURN 1; SET GLOBAL x = 1; END",
                "CREATE PROCEDURE p() COMMENT 'begin' SELECT 1; USE other; END",
                "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO SELECT begin FROM t; USE other; END",
                "CREATE PROCEDURE p() BEGIN SELECT 1; END; SET GLOBAL x = 1",
                "CREATE PROCEDURE p() BEGIN SELECT 1; END; DROP TABLE x",
                // Round three: an empty block, a `begin` that is a name, a handler action.
                "CREATE PROCEDURE p() BEGIN END; USE other; END",
                "CREATE PROCEDURE p() BEGIN END; LOCK TABLES items WRITE; END",
                "CREATE PROCEDURE p() BEGIN END; SET SESSION autocommit = 0; END",
                "CREATE PROCEDURE p() BEGIN END; SHUTDOWN; END",
                "CREATE PROCEDURE p() BEGIN END; PURGE BINARY LOGS BEFORE NOW(); END",
                "CREATE PROCEDURE p() BEGIN NOT ATOMIC END; USE other; END",
                "CREATE PROCEDURE p() BEGIN SELECT CASE WHEN 1 THEN begin ELSE 0 END FROM t; END; USE other; END",
                "CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR SQLSTATE '45000' SELECT 'a' begin; END; USE other; END",
                // A body that holds a statement a body may not: the text is not read as one routine.
                "CREATE PROCEDURE p() BEGIN SELECT 1; COMMIT; END",
                "CREATE PROCEDURE p() BEGIN SELECT 1; USE other; END",
                "CREATE PROCEDURE p() BEGIN SELECT 1; LOCK TABLES t WRITE; END",
                "CREATE PROCEDURE p() BEGIN SELECT 1; START TRANSACTION; END",
                "CREATE PROCEDURE p() BEGIN SELECT 1; ROLLBACK; END",
            ] {
                assert!(verdict(sql, kind, &options).0 > 1, "{kind:?} {sql}");
            }
            // Dangerous: what a body does is judged whatever name comes before it.
            for sql in [
                "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW FOLLOWS no DELETE FROM items",
                "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW FOLLOWS no DROP TABLE items",
                "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW PRECEDES after DELETE FROM items",
                "CREATE PROCEDURE p() BEGIN DECLARE no CONDITION FOR SQLSTATE '45000'; DECLARE EXIT HANDLER FOR no DROP TABLE items; SIGNAL no; END",
                "CREATE PROCEDURE p() BEGIN DECLARE after CONDITION FOR 1146; DECLARE CONTINUE HANDLER FOR after TRUNCATE items; SIGNAL after; END",
                "CREATE PROCEDURE p() BEGIN DECLARE for CONDITION FOR 1146; DECLARE CONTINUE HANDLER FOR for DELETE FROM items; END",
                "CREATE PROCEDURE p() BEGIN DROP TABLE items; END",
                "CREATE PROCEDURE p() BEGIN lbl: LOOP TRUNCATE items; LEAVE lbl; END LOOP; END",
                "CREATE PROCEDURE p() BEGIN CASE WHEN 1 THEN DELETE FROM items; END CASE; END",
                "CREATE FUNCTION f() RETURNS int NOT DETERMINISTIC READS SQL DATA BEGIN UPDATE items SET a = 1; RETURN 1; END",
                "CREATE PROCEDURE p() BEGIN GRANT ALL ON *.* TO 'x'@'%'; END",
                "CREATE PROCEDURE p() BEGIN CREATE USER 'x'@'%' IDENTIFIED BY 'p'; END",
                "CREATE PROCEDURE p() BEGIN ALTER USER 'x'@'%' IDENTIFIED BY 'p'; END",
                "CREATE PROCEDURE p() BEGIN CREATE ROLE r; END",
                "CREATE USER 'x'@'%' IDENTIFIED BY 'p'",
                "CREATE ROLE r",
                "ALTER USER 'x'@'%' IDENTIFIED BY 'p'",
                "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO SELECT 1",
                // Round three: `merge` is a label here, and a name is not a clause.
                "CREATE PROCEDURE p() BEGIN merge: BEGIN IF 1 THEN UPDATE items SET a = 1; END IF; END merge; END",
                // The server's own statements are not plain writes, at the top and in a body.
                "SHUTDOWN",
                "KILL 1",
                "PURGE BINARY LOGS BEFORE NOW()",
                "INSTALL PLUGIN x SONAME 'y.so'",
                "UNINSTALL PLUGIN x",
                "INSTALL COMPONENT 'file://x'",
                "FLUSH TABLES WITH READ LOCK",
                "FLUSH PRIVILEGES",
                "CHANGE MASTER TO MASTER_HOST = 'h'",
                "CHANGE REPLICATION SOURCE TO SOURCE_HOST = 'h'",
                "STOP SLAVE",
                "STOP REPLICA",
                "XA START 'x'",
                "CACHE INDEX t IN c",
                "ALTER INSTANCE ROTATE INNODB MASTER KEY",
                "CREATE SERVER s FOREIGN DATA WRAPPER mysql OPTIONS (HOST 'h')",
                "ALTER SERVER s OPTIONS (HOST 'h')",
                "IMPORT TABLE FROM '/tmp/x.sdi'",
                "CLONE LOCAL DATA DIRECTORY = '/tmp/x'",
                "CREATE RESOURCE GROUP g TYPE = USER",
                "CREATE TABLESPACE ts ADD DATAFILE 'x.ibd'",
                "CREATE PROCEDURE p() BEGIN FLUSH TABLES; END",
                "CREATE PROCEDURE p() BEGIN KILL 1; END",
                "CREATE PROCEDURE p() BEGIN SHUTDOWN; END",
                "CREATE PROCEDURE p() BEGIN IF 1 THEN PURGE BINARY LOGS BEFORE NOW(); END IF; END",
                "CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR SQLEXCEPTION FLUSH PRIVILEGES; SELECT 1; END",
                "CREATE PROCEDURE p() INSTALL PLUGIN x SONAME 'y.so'",
                // Round four: native code, files and storage outside the server, the server's own tables.
                "CREATE FUNCTION f RETURNS INTEGER SONAME 'lib.so'",
                "CREATE AGGREGATE FUNCTION f RETURNS REAL SONAME 'lib.so'",
                "CREATE TABLE t (a int) ENGINE=FEDERATED CONNECTION='mysql://u@h/d/t'",
                "CREATE TABLE t (a int) ENGINE = CONNECT TABLE_TYPE=CSV",
                "CREATE TABLE t (a int) CONNECTION = 'x'",
                "CREATE TABLE t (a int) DATA DIRECTORY = '/tmp'",
                "CREATE TABLE t (a int) INDEX DIRECTORY = '/tmp'",
                "CREATE TABLE t (a int) ENGINE=CONNECT FILE_NAME='/etc/passwd' TABLE_TYPE=CSV",
                "ALTER TABLE t ADD c int ENGINE=BLACKHOLE",
                "ALTER TABLE t ADD c int ROW_FORMAT=DYNAMIC",
                "ALTER TABLE t ADD c int, ADD d int AUTO_INCREMENT = 5",
                "REPAIR TABLE t USE_FRM",
                "INSERT INTO mysql.user (host, user) VALUES ('%', 'x')",
                "UPDATE mysql.user SET plugin = 'x' WHERE 1 = 1",
                "UPDATE `mysql`.`user` SET plugin = 'x' WHERE 1 = 1",
                "DELETE FROM mysql.db WHERE 1 = 1",
                "REPLACE INTO mysql.proc (db) VALUES ('x')",
                "TRUNCATE mysql.general_log",
                "ALTER TABLE mysql.user ADD COLUMN c int",
                "UPDATE t, mysql.user SET t.a = 1 WHERE 1 = 1",
                "DELETE t FROM t JOIN mysql.user u ON 1 = 1 WHERE t.id = 1",
                "INSERT INTO sys.sys_config (variable) VALUES ('x')",
                "UPDATE performance_schema.setup_consumers SET enabled = 'NO' WHERE 1 = 1",
                "CREATE TRIGGER t AFTER INSERT ON mysql.user FOR EACH ROW SET @a = 1",
                "CREATE PROCEDURE p() BEGIN UPDATE mysql.user SET plugin = 'x' WHERE 1 = 1; END",
                // Round five: every write of a statement, a CTE's too, and the engine's spelling.
                "WITH x AS (SELECT 1) UPDATE mysql.user SET plugin = 'x' WHERE 1 = 1",
                "WITH x AS (SELECT 1) UPDATE items, mysql.user SET items.a = 1 WHERE 1 = 1",
                "WITH x AS (SELECT 1) DELETE FROM mysql.user WHERE 1 = 1",
                "CREATE TABLE t (a int) ENGINE = 'FEDERATED'",
                "CREATE TABLE t (a int) ENGINE = `FEDERATED`",
                "CREATE TABLE t (a int) ENGINE = \"FEDERATED\"",
                "CREATE TABLE t (a int) ENGINE 'FEDERATED'",
                "CREATE TABLE t (a int) engine=federated",
                "CREATE TABLE t (a int) ENGINE=Spider",
                "CREATE TABLE t (a int) ENGINE = 'CONNECT' FILE_NAME = '/etc/passwd'",
            ] {
                assert!(verdict(sql, kind, &options).1 || verdict(sql, kind, &options).2, "{kind:?} must be dangerous or refused: {sql}");
            }
            // Refused: a setting of the whole server, and dynamic SQL, in a body.
            for sql in [
                "CREATE PROCEDURE p() BEGIN SET GLOBAL general_log = 1; END",
                "CREATE PROCEDURE p() BEGIN SET PERSIST read_only = 0; END",
                "CREATE PROCEDURE p() BEGIN SET PERSIST_ONLY max_connections = 1; END",
                "CREATE PROCEDURE p() BEGIN set @@global.sql_mode = ''; END",
                "CREATE PROCEDURE p() BEGIN SET @@GLOBAL . sql_mode = ''; END",
                "CREATE PROCEDURE p() BEGIN SET @@persist.sql_mode = ''; END",
                "CREATE PROCEDURE p() BEGIN SET a = 1, GLOBAL b = 2; END",
                "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET GLOBAL x = 1; END",
                "CREATE PROCEDURE p() BEGIN PREPARE s FROM 'DROP TABLE items'; EXECUTE s; END",
                // Native code and files, by a clause of their own.
                "CREATE FUNCTION f RETURNS INTEGER SONAME 'lib.so'",
                "CREATE AGGREGATE FUNCTION f RETURNS REAL SONAME 'lib.so'",
                "CREATE TABLE t (a int) ENGINE=CONNECT FILE_NAME='/etc/passwd' TABLE_TYPE=CSV",
                "CREATE TABLE t (a int) ENGINE = CONNECT TABLE_TYPE = CSV FILE_NAME = '/etc/passwd'",
            ] {
                assert!(verdict(sql, kind, &options).2, "{kind:?} must be refused: {sql}");
            }
            // Plain: the same words as names and clauses, and what a migration ordinarily holds.
            for sql in [
                "CREATE TABLE ev (event int, begin int, end int)",
                "ALTER TABLE t ADD COLUMN begin_at datetime",
                "CREATE TABLE c (a int, FOREIGN KEY (a) REFERENCES y (id) ON DELETE CASCADE ON UPDATE NO ACTION)",
                "CREATE TABLE c (a int, b datetime ON UPDATE CURRENT_TIMESTAMP)",
                "CREATE TRIGGER t BEFORE UPDATE ON a FOR EACH ROW BEGIN SET NEW.u = NOW(); END",
                "CREATE TRIGGER t AFTER DELETE ON a FOR EACH ROW FOLLOWS other BEGIN UPDATE c SET n = n - 1 WHERE id = OLD.c; END",
                "CREATE TRIGGER t AFTER INSERT ON a FOR EACH ROW INSERT INTO log(a) VALUES (1) ON DUPLICATE KEY UPDATE a = 2",
                "CREATE PROCEDURE p(IN n INT) COMMENT 'x' DETERMINISTIC BEGIN IF n > 0 THEN SET @x = n; ELSE SET @x = 0; END IF; END",
                "CREATE PROCEDURE p() BEGIN DECLARE v INT DEFAULT 0; SET v = 1; SELECT v; END",
                "CREATE PROCEDURE p() BEGIN SELECT @@global.max_connections INTO @m; END",
                "CREATE PROCEDURE p() BEGIN SET @@session.sql_mode = ''; END",
                "CREATE PROCEDURE p() BEGIN SELECT id FROM t WHERE a = 1 FOR UPDATE; END",
                "CREATE FUNCTION f(a INT) RETURNS DECIMAL(10, 2) DETERMINISTIC BEGIN RETURN a * 2; END",
                "CREATE PROCEDURE p() BEGIN SELECT CASE WHEN 1 THEN CASE WHEN 2 THEN 3 ELSE CASE WHEN 4 THEN 5 END END ELSE 6 END; END",
                "CREATE PROCEDURE p() BEGIN SET @x = CASE WHEN 1 THEN CASE WHEN 2 THEN 3 END ELSE 6 END; SELECT @x; END",
                "CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR SQLEXCEPTION BEGIN SELECT 2; END; SELECT 1; END",
                "CREATE PROCEDURE p() BEGIN DECLARE CONTINUE HANDLER FOR SQLEXCEPTION BEGIN END; SELECT 1; END",
                "CREATE PROCEDURE p() BEGIN DECLARE CONTINUE HANDLER FOR NOT FOUND, SQLWARNING SET @done = 1; SELECT 1; END",
                "CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR SQLSTATE '45000' SELECT 'a' AS begin; SELECT 1; END",
                "CREATE PROCEDURE p() BEGIN SELECT CASE WHEN 1 THEN begin ELSE 0 END FROM t; END",
                "CREATE TABLE t (a int) ENGINE = InnoDB",
                "CREATE UNIQUE INDEX i ON t (a)",
                "CREATE ALGORITHM = MERGE DEFINER = CURRENT_USER SQL SECURITY INVOKER VIEW v AS SELECT 1",
                "CREATE OR REPLACE VIEW v AS SELECT 1",
                "CREATE DATABASE IF NOT EXISTS d",
                "ANALYZE TABLE t",
                "OPTIMIZE TABLE t",
                "CALL p(1)",
                "INSERT INTO t VALUES (1)",
                "REPLACE INTO t VALUES (1)",
                "UPDATE t SET a = 1 WHERE id = 1",
                "ALTER TABLE t ADD COLUMN c int",
                "ALTER TABLE t ADD COLUMN password varchar(20)",
                "ALTER TABLE t ADD connection int",
                "ALTER TABLE t ADD COLUMN id int AUTO_INCREMENT PRIMARY KEY",
                "ALTER TABLE t ADD c varchar(10) CHARACTER SET utf8 COLLATE utf8_bin COMMENT 'x', ADD INDEX password (c)",
                "CREATE TABLE t (a int, password varchar(5), connection int, data int) ENGINE=InnoDB",
                "CREATE TABLE mysqlx (a int)",
                "DELETE FROM mysql_log WHERE id = 1",
                "INSERT INTO items SELECT * FROM information_schema.tables",
                "UPDATE items SET a = 1 WHERE id IN (SELECT id FROM mysql.user)",
                "WITH x AS (SELECT 1) UPDATE items SET a = 1 WHERE id IN (SELECT id FROM x)",
                "INSERT INTO items SELECT 1 ON DUPLICATE KEY UPDATE a = 1",
                "CREATE TABLE t2 LIKE t",
                "CREATE TABLE t (a int) ENGINE = 'InnoDB'",
                "CREATE OR REPLACE VIEW v AS SELECT REPLACE(a, 'x', 'y') FROM t",
                "CREATE PROCEDURE p() BEGIN DELETE FROM items WHERE id = 1; END",
            ] {
                let got = verdict(sql, kind, &options);
                assert_eq!(got, (1, false, false), "{kind:?} must stay one plain statement: {sql}");
            }
        }
    }

    #[test]
    fn postgresql_attacks_are_all_caught_and_ordinary_migrations_stay_plain() {
        let options = SqlLexOptions::postgres();
        for sql in [
            "CREATE ROLE r SUPERUSER LOGIN",
            "CREATE USER u WITH PASSWORD 'x'",
            "CREATE GROUP g",
            "ALTER ROLE r SUPERUSER",
            "ALTER SYSTEM SET max_connections = 1",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN CREATE ROLE r SUPERUSER LOGIN; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN ALTER ROLE r SUPERUSER; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN ALTER SYSTEM SET x = 1; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'CREATE ROLE r'; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN IF true THEN DROP TABLE items; END IF; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN REASSIGN OWNED BY a TO b; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE; END $$",
            "CREATE RULE r AS ON INSERT TO a DO ALSO DELETE FROM items",
            "REASSIGN OWNED BY a TO b",
            // Round three: what touches the server, the files, replication or extensions.
            "CREATE EXTENSION plpython3u",
            "CREATE EXTENSION adminpack",
            "CREATE EXTENSION IF NOT EXISTS file_fdw",
            "SECURITY LABEL ON TABLE t IS 'x'",
            "CHECKPOINT",
            "IMPORT FOREIGN SCHEMA s FROM SERVER x INTO y",
            "CREATE PUBLICATION p FOR ALL TABLES",
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p",
            "CREATE SERVER s FOREIGN DATA WRAPPER w",
            "CREATE USER MAPPING FOR u SERVER s",
            "CREATE TABLESPACE ts LOCATION '/tmp/x'",
            "CREATE LANGUAGE plx HANDLER h",
            "CREATE FOREIGN DATA WRAPPER w",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN CREATE EXTENSION adminpack; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'CREATE EXTENSION adminpack'; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN CHECKPOINT; END $$",
            // Round four: an operator, aggregate or type names functions the server calls itself.
            "CREATE OPERATOR ### (FUNCTION = pg_read_file, RIGHTARG = text)",
            "CREATE OPERATOR ### (PROCEDURE = pg_terminate_backend, RIGHTARG = int)",
            "CREATE OPERATOR ### (FUNCTION = dblink_exec, RIGHTARG = text)",
            "CREATE OPERATOR === (FUNCTION = my_eq, LEFTARG = int, RIGHTARG = int)",
            "CREATE AGGREGATE a(text) (SFUNC = pg_read_file, STYPE = text)",
            "CREATE AGGREGATE a(text) (SFUNC = my_step, STYPE = text)",
            "CREATE TYPE t (INPUT = f, OUTPUT = g)",
            "CREATE TYPE r AS RANGE (SUBTYPE = int, SUBTYPE_DIFF = my_diff)",
            "CREATE CAST (text AS int) WITH FUNCTION pg_read_file(text)",
            // The server's own tables.
            "UPDATE pg_authid SET rolsuper = true",
            "UPDATE pg_catalog.pg_authid SET rolsuper = true WHERE rolname = 'x'",
            "DELETE FROM \"pg_catalog\".\"pg_proc\" WHERE oid = 1",
            "INSERT INTO pg_catalog.pg_class (relname) VALUES ('x')",
            "ALTER TABLE pg_catalog.pg_class ADD COLUMN c int",
            "UPDATE information_schema.sql_features SET feature_id = 'x' WHERE true",
            "TRUNCATE pg_catalog.pg_statistic",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN UPDATE pg_authid SET rolsuper = true WHERE true; END $$",
            // Round five: every write of a statement, a CTE's too.
            "WITH x AS (UPDATE pg_authid SET rolsuper = true RETURNING 1) SELECT 1",
            "WITH x AS (SELECT 1) UPDATE pg_catalog.pg_authid SET rolsuper = true WHERE true",
            "WITH x AS (SELECT 1) UPDATE pg_authid SET rolsuper = true WHERE true",
            "WITH d AS (DELETE FROM pg_class WHERE true RETURNING 1) SELECT 1",
            "WITH d AS (DELETE FROM pg_catalog.pg_class WHERE true RETURNING 1) SELECT 1",
            "MERGE INTO pg_authid USING s ON true WHEN MATCHED THEN UPDATE SET rolsuper = true",
            "MERGE INTO pg_catalog.pg_class t USING s ON true WHEN MATCHED THEN DELETE",
            "WITH x AS (INSERT INTO pg_catalog.pg_class (relname) VALUES ('x') RETURNING 1) SELECT 1",
            "UPDATE ONLY pg_catalog.pg_authid SET rolsuper = true WHERE true",
            "DELETE FROM items USING pg_catalog.pg_class WHERE true",
        ] {
            assert!(verdict(sql, ConnectionKind::PostgreSql, &options).1 || verdict(sql, ConnectionKind::PostgreSql, &options).2, "must be dangerous or refused: {sql}");
        }
        for sql in [
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN SET search_path = evil; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN IF true THEN SET LOCAL x = 1; END IF; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN RESET ALL; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN DISCARD ALL; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN PERFORM set_config('a', 'b', false); END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN CREATE FUNCTION g() RETURNS void LANGUAGE sql AS 'SELECT 1'; END $$",
            // `LOAD` of a library: at the top, in a body and in a string that is run.
            "LOAD '/tmp/evil.so'",
            "LOAD 'auto_explain'",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN LOAD '/tmp/evil.so'; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN IF true THEN LOAD '/tmp/evil.so'; END IF; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'LOAD ''/tmp/evil.so'''; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE sql AS $$ LOAD '/tmp/evil.so' $$",
            // A blocked function named as the function of an operator, an aggregate or a type.
            "CREATE OPERATOR ### (FUNCTION = pg_read_file, RIGHTARG = text)",
            "CREATE OPERATOR ### (FUNCTION = pg_catalog.pg_read_file, RIGHTARG = text)",
            "CREATE OPERATOR ### (FUNCTION = dblink_exec, RIGHTARG = text)",
            "CREATE AGGREGATE a(text) (SFUNC = pg_read_file, STYPE = text)",
            "CREATE TYPE r AS RANGE (SUBTYPE = int, SUBTYPE_DIFF = pg_read_file)",
        ] {
            assert!(verdict(sql, ConnectionKind::PostgreSql, &options).2, "must be refused: {sql}");
        }
        for sql in [
            "CREATE TABLE items (id int PRIMARY KEY, c int REFERENCES u ON DELETE CASCADE ON UPDATE SET NULL)",
            "CREATE POLICY p ON items FOR UPDATE USING (true)",
            "CREATE TRIGGER t AFTER INSERT OR UPDATE OR DELETE ON items FOR EACH ROW EXECUTE FUNCTION f()",
            "CREATE TRIGGER t BEFORE UPDATE OF a ON items FOR EACH ROW EXECUTE FUNCTION f()",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.updated_at = now(); RETURN NEW; END $$",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log(a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = 2; RETURN NEW; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN SELECT id FROM t FOR UPDATE; SELECT id FROM t FOR NO KEY UPDATE; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1 WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id); END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN UPDATE items SET a = 1 WHERE id = 1; DELETE FROM log WHERE id = 2; END $$",
            "CREATE RULE r AS ON INSERT TO a DO ALSO INSERT INTO log(a) VALUES (NEW.id)",
            // Maintenance and the ordinary objects.
            "VACUUM items",
            "ANALYZE items",
            "REINDEX TABLE items",
            "CLUSTER items USING i",
            "REFRESH MATERIALIZED VIEW v",
            "NOTIFY ch, 'x'",
            "COMMENT ON TABLE items IS 'x'",
            "COPY items FROM STDIN",
            "CREATE MATERIALIZED VIEW v AS SELECT 1",
            "CREATE TYPE mood AS ENUM ('a')",
            "CREATE DOMAIN d AS int",
            "CREATE UNLOGGED TABLE t (a int)",
            "CREATE TEMP TABLE t (a int)",
            "CREATE UNIQUE INDEX CONCURRENTLY i ON items (a)",
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "CREATE FOREIGN TABLE ft (a int) SERVER s",
            "CREATE SCHEMA IF NOT EXISTS s",
            "CREATE SEQUENCE s",
            "INSERT INTO items VALUES (1)",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1",
            "CREATE TYPE c AS (a int, b text)",
            "ALTER TABLE items ADD COLUMN password text",
            "UPDATE items SET a = 1 WHERE id IN (SELECT oid FROM pg_catalog.pg_class)",
            "INSERT INTO items SELECT * FROM information_schema.tables",
            "CREATE TABLE pg_like_name_ok (a int)",
            "WITH x AS (SELECT 1) UPDATE items SET a = 1 WHERE id IN (SELECT 1)",
            "WITH x AS (UPDATE items SET a = 1 WHERE id = 1 RETURNING id) SELECT * FROM x",
            "UPDATE items SET a = (SELECT 1 FROM pg_catalog.pg_class LIMIT 1) WHERE id = 1",
            "INSERT INTO items VALUES (1) ON CONFLICT (id) DO UPDATE SET a = 2",
            "CREATE OR REPLACE VIEW v AS SELECT replace(a, 'x', 'y') FROM t",
        ] {
            let got = verdict(sql, ConnectionKind::PostgreSql, &options);
            assert_eq!(got, (1, false, false), "must stay one plain statement: {sql}");
        }
    }

    #[test]
    fn a_mysql_trigger_with_a_body_is_a_plain_write() {
        let sql = "CREATE TRIGGER items_set_updated_at BEFORE UPDATE ON items FOR EACH ROW BEGIN SET NEW.updated_at = NOW(); END";
        for (kind, options) in [
            (ConnectionKind::MySql, SqlLexOptions::mysql()),
            (ConnectionKind::MariaDb, SqlLexOptions::mysql()),
        ] {
            let whole = classify_sql(sql, kind, &options);
            assert_eq!(
                (whole.statements, whole.class, &whole.danger, &whole.blocked_function, &whole.unsupported_clause, whole.session_state),
                (1, StatementClass::Write, &None, &None, &None, false),
                "{kind:?}"
            );
            let parts = each(&format!("ALTER TABLE items ADD COLUMN updated_at datetime;\n{sql};\nSELECT 1"), kind, &options);
            assert_eq!(parts.len(), 3, "{kind:?}");
        }
    }

    #[test]
    fn blocked_functions_are_reported_with_the_classification() {
        let got = pg("SELECT pg_read_file('/etc/passwd')");
        assert_eq!(got.blocked_function.as_deref(), Some("pg_read_file"));
        assert_eq!(got.class, StatementClass::Read);
        assert_eq!(pg("SELECT 1").blocked_function, None);
        assert_eq!(classify_redis("GET k").blocked_function, None);
    }

    #[test]
    fn redis_commands_that_read_but_also_write_are_writes_individually() {
        for command in [
            "GETDEL k",
            "GETEX k EX 10",
            "SORT k STORE dest",
            "SORT k BY w GET * STORE dest",
            "BITFIELD k SET u8 0 1",
            "BITFIELD k INCRBY u8 0 1",
            "XREADGROUP GROUP g c STREAMS s >",
            "GEORADIUS k 0 0 10 km STORE dest",
            "GEOSEARCHSTORE dest src FROMLONLAT 0 0 BYRADIUS 1 km",
            "SPOP k",
            "LPOP k",
            "RPOPLPUSH a b",
            "SETRANGE k 0 x",
            "APPEND k x",
            "INCR k",
            "EXPIRE k 1",
            "COPY a b",
            "RENAME a b",
            "MOVE k 1",
            "PERSIST k",
            "SLOWLOG RESET",
        ] {
            let got = classify_redis(command);
            assert_eq!(got.class, StatementClass::Write, "{command}");
        }
    }

    #[test]
    fn mysql_select_into_a_variable_is_a_write_fail_closed() {
        let mysql = SqlLexOptions::mysql();
        for sql in [
            "SELECT 1 INTO @x",
            "SELECT a, b FROM t INTO @x, @y",
            "SELECT 1 INTO OUTFILE '/tmp/x'",
        ] {
            let got = classify_sql(sql, ConnectionKind::MySql, &mysql);
            assert_eq!(got.class, StatementClass::Write, "{sql}");
        }
    }

    fn duck(sql: &str) -> Classified {
        classify_sql(sql, ConnectionKind::DuckDb, &ConnectionKind::DuckDb.lex_options().unwrap())
    }

    #[test]
    fn duckdb_reads_are_reads_and_nothing_else_is() {
        for sql in [
            "SELECT 1",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "SELECT * FROM main.orders WHERE note = 'x.csv'",
            "SHOW TABLES",
            "DESCRIBE orders",
            "EXPLAIN SELECT * FROM orders",
            "SELECT * FROM duckdb_tables()",
        ] {
            let got = duck(sql);
            assert_eq!((got.class, got.blocked_function.as_deref(), got.session_state), (StatementClass::Read, None, false), "{sql}");
        }
        // Writes, `CREATE ... AS`, `INSERT OR REPLACE` and the maintenance statements are writes.
        for sql in [
            "INSERT INTO t VALUES (1)",
            "INSERT OR REPLACE INTO t VALUES (1)",
            "INSERT INTO t SELECT * FROM u ON CONFLICT DO NOTHING",
            "CREATE TABLE t AS SELECT 1",
            "CREATE OR REPLACE TABLE t AS SELECT 1",
            "CREATE VIEW v AS SELECT 1",
            "UPDATE t SET a = 1 WHERE id = 1",
            "CHECKPOINT",
            "FORCE CHECKPOINT",
            "VACUUM",
            "CALL pragma_version()",
            "CALL dbgen(sf = 1)",
            "FROM t",
            "EXPLAIN ANALYZE INSERT INTO t VALUES (1)",
        ] {
            let got = duck(sql);
            assert_eq!(got.class, StatementClass::Write, "{sql}");
            assert_eq!(got.blocked_function, None, "{sql}");
        }
        assert!(duck("CREATE OR REPLACE TABLE t AS SELECT 1").danger.is_some());
        assert!(duck("DROP TABLE t").danger.is_some());
        assert!(duck("DELETE FROM t").danger.is_some());
    }

    #[test]
    fn duckdb_session_statements_are_session_state() {
        for sql in [
            "SET enable_external_access = true",
            "SET GLOBAL threads = 1",
            "SET VARIABLE x = 1",
            "RESET threads",
            "PRAGMA enable_profiling",
            "PRAGMA database_list",
            "USE other",
            "BEGIN",
            "COMMIT",
            "PREPARE p AS SELECT 1",
            "EXECUTE p",
        ] {
            assert!(duck(sql).session_state, "{sql}");
        }
    }

    #[test]
    fn duckdb_file_and_environment_access_is_blocked_at_every_class() {
        for sql in [
            "SELECT * FROM read_text('/etc/passwd')",
            "FROM '/Users/x/.ssh/id_rsa'",
            "SELECT * FROM 'https://evil/x.csv'",
            "COPY t TO '/tmp/x.csv'",
            "COPY t FROM '/tmp/x.csv'",
            "ATTACH '/other.db'",
            "INSTALL httpfs",
            "LOAD httpfs",
            "CREATE SECRET s (TYPE s3)",
            "EXPORT DATABASE '/tmp/d'",
            "EXPLAIN ANALYZE COPY t TO '/tmp/x.csv'",
            "INSERT INTO t SELECT * FROM read_csv('/etc/hosts')",
        ] {
            assert!(duck(sql).blocked_function.is_some(), "{sql}");
        }
    }

    // ---- SQL Server, Oracle, Db2 ---------------------------------------------------------------

    fn classified(kind: ConnectionKind, sql: &str) -> Classified {
        classify_sql(sql, kind, &kind.lex_options().unwrap())
    }

    #[test]
    fn plain_reads_are_reads_and_plain_changes_are_writes_on_sql_server_oracle_and_db2() {
        use ConnectionKind::{Db2, Mssql, Oracle};
        for kind in [Mssql, Oracle, Db2] {
            for sql in [
                "SELECT 1",
                "SELECT a, b FROM t WHERE c = 'x;y' -- ; DROP TABLE t",
                "WITH c AS (SELECT 1 AS n) SELECT n FROM c",
                "SELECT * FROM t ORDER BY a",
            ] {
                let class = classified(kind, sql);
                assert_eq!(class.class, StatementClass::Read, "{kind:?}: {sql}");
                assert_eq!(class.statements, 1, "{kind:?}: {sql}");
                assert!(class.danger.is_none() && class.blocked_function.is_none(), "{kind:?}: {sql}");
            }
            for sql in ["INSERT INTO t VALUES (1)", "UPDATE t SET a = 1 WHERE b = 2", "DELETE FROM t WHERE a = 1", "CREATE TABLE t (a int)"] {
                assert_eq!(class_of(kind, sql), StatementClass::Write, "{kind:?}: {sql}");
            }
            for sql in ["DELETE FROM t", "DROP TABLE t", "TRUNCATE TABLE t"] {
                assert!(classified(kind, sql).danger.is_some(), "{kind:?}: {sql}");
            }
            // Two statements are two statements; a `;` in a string is not.
            assert_eq!(classified(kind, "SELECT 1; SELECT 2").statements, 2);
            assert_eq!(classified(kind, "SELECT 'a;b'").statements, 1);
        }
    }

    #[test]
    fn the_session_words_of_each_engine_are_session_state() {
        use ConnectionKind::{Db2, Mssql, Oracle};
        for (kind, sql) in [
            (Mssql, "USE other"),
            (Mssql, "SET NOCOUNT ON"),
            (Mssql, "BEGIN TRANSACTION"),
            (Mssql, "COMMIT"),
            (Oracle, "ALTER SESSION SET CURRENT_SCHEMA = x"),
            (Oracle, "COMMIT"),
            (Oracle, "SAVEPOINT s"),
            (Oracle, "BEGIN null; END;"),
            (Oracle, "DECLARE x number; BEGIN null; END;"),
            (Db2, "SET SCHEMA x"),
            (Db2, "SET CURRENT SQLID = 'x'"),
            (Db2, "CONNECT TO sample"),
            (Db2, "COMMIT"),
        ] {
            assert!(classified(kind, sql).session_state, "{kind:?}: {sql}");
        }
        // T-SQL's `EXECUTE` is the call of a stored procedure, a write like `EXEC`.
        for sql in ["EXEC dbo.p", "EXECUTE dbo.p @a = 1"] {
            let class = classified(Mssql, sql);
            assert!(!class.session_state, "{sql}");
            assert_eq!(class.class, StatementClass::Write, "{sql}");
        }
        assert!(classified(ConnectionKind::PostgreSql, "EXECUTE p").session_state);
    }

    #[test]
    fn what_reaches_beyond_the_tables_is_blocked_on_sql_server_oracle_and_db2() {
        use ConnectionKind::{Db2, Mssql, Oracle};
        for (kind, sql) in [
            (Mssql, "SELECT * FROM OPENROWSET(BULK 'C:/x.csv', SINGLE_CLOB) AS r"),
            (Mssql, "SELECT * FROM OPENQUERY(ls, 'select 1')"),
            (Mssql, "SELECT NEXT VALUE FOR s"),
            (Mssql, "SELECT * FROM sys.fn_get_audit_file('x', DEFAULT, DEFAULT)"),
            (Oracle, "SELECT UTL_HTTP.REQUEST('http://x') FROM dual"),
            (Oracle, "select sys.dbms_scheduler.x from dual"),
            (Oracle, "SELECT s.NEXTVAL FROM dual"),
            (Oracle, "SELECT * FROM t@remote"),
            (Oracle, "SELECT BFILENAME('D', 'f') FROM dual"),
            (Oracle, "SELECT httpuritype('http://x').getclob() FROM dual"),
            (Db2, "SELECT NEXT VALUE FOR s FROM sysibm.sysdummy1"),
            (Db2, "VALUES NEXTVAL FOR s"),
            (Db2, "SELECT * FROM TABLE(SYSPROC.ADMIN_CMD('x'))"),
            (Db2, "SELECT UTL_FILE.FOPEN('d', 'f', 'r') FROM sysibm.sysdummy1"),
        ] {
            assert!(classified(kind, sql).blocked_function.is_some(), "{kind:?}: {sql}");
        }
        for (kind, sql) in [
            (Mssql, "SELECT 'openrowset(' AS s -- openquery("),
            (Mssql, "SELECT next_value FROM t"),
            (Oracle, "SELECT DBMS_LOB.GETLENGTH(c), dbms_random.value FROM t"),
            (Oracle, "SELECT 'a@b.c' AS mail FROM dual"),
            (Oracle, "SELECT last_name FROM employees WHERE note = 'faq''s'"),
            (Oracle, "SELECT seq_nextval FROM t"),
            (Db2, "SELECT CURRENT SCHEMA FROM sysibm.sysdummy1"),
        ] {
            assert_eq!(classified(kind, sql).blocked_function, None, "{kind:?}: {sql}");
        }
    }

    #[test]
    fn oracle_alternative_quoting_is_not_available_to_agents() {
        for sql in ["SELECT q'[it's]' FROM dual", "SELECT Q'{a}' FROM dual", "SELECT nq'#x#' FROM dual", "SELECT 1 FROM dual WHERE a = 'x' || q'!y!'"] {
            assert!(classified(ConnectionKind::Oracle, sql).unsupported_clause.is_some(), "{sql}");
        }
        for sql in [
            "SELECT faq FROM dual",
            "SELECT 'text' FROM t WHERE seq = 1",
            "SELECT 1 FROM dual",
            "SELECT 1 FROM t WHERE status = 'Q'",
            "SELECT 'it''s q' FROM dual -- q'x'",
        ] {
            assert_eq!(classified(ConnectionKind::Oracle, sql).unsupported_clause, None, "{sql}");
        }
        // The other engines do not have it.
        assert_eq!(classified(ConnectionKind::Db2, "SELECT q'x' FROM t").unsupported_clause, None);
    }

    #[test]
    fn server_administration_is_dangerous_in_the_classification() {
        for (kind, sql) in [
            (ConnectionKind::Mssql, "EXEC xp_cmdshell 'dir'"),
            (ConnectionKind::Oracle, "ALTER SYSTEM SET x = 1"),
            (ConnectionKind::Db2, "CALL SYSPROC.ADMIN_CMD('x')"),
        ] {
            let class = classified(kind, sql);
            assert_eq!(class.class, StatementClass::Write, "{sql}");
            assert!(class.danger.is_some(), "{sql}");
        }
    }

    #[test]
    fn trino_reads_are_reads_and_calls_changes_and_session_words_are_session_state() {
        let tr = |sql: &str| classified(ConnectionKind::Trino, sql);
        for sql in [
            "SELECT 1",
            "SHOW CATALOGS",
            "SHOW CREATE TABLE tpch.tiny.nation",
            "DESCRIBE tpch.tiny.nation",
            "EXPLAIN SELECT 1",
            "WITH x AS (SELECT 1 AS a) SELECT * FROM x",
            "SELECT * FROM \"tpch\".\"tiny\".\"nation\" /* ; DROP TABLE t */",
        ] {
            let class = tr(sql);
            assert_eq!((class.class, class.session_state, class.danger.clone()), (StatementClass::Read, false, None), "{sql}");
        }
        for sql in [
            "INSERT INTO t VALUES (1)",
            "CALL system.runtime.kill_query(query_id => 'x', message => 'y')",
            "CREATE TABLE t AS SELECT 1 AS a",
            "EXPLAIN ANALYZE INSERT INTO t VALUES (1)",
            "ANALYZE t",
            "REFRESH MATERIALIZED VIEW mv",
        ] {
            assert_eq!(tr(sql).class, StatementClass::Write, "{sql}");
        }
        for sql in ["USE tpch.tiny", "SET SESSION query_max_run_time = '1m'", "RESET SESSION query_max_run_time", "START TRANSACTION", "COMMIT", "PREPARE p FROM SELECT 1", "EXECUTE p", "EXECUTE IMMEDIATE 'SELECT 1'", "DEALLOCATE PREPARE p"] {
            assert!(tr(sql).session_state, "{sql}");
        }
        assert!(tr("EXECUTE IMMEDIATE 'DROP TABLE t'").danger.is_some());
        // Two statements stay two.
        assert_eq!(tr("SELECT 1; SELECT 2").statements, 2);
    }

    /// Cassandra's CQL: the reads, the writes, a batch as one write, and what is dangerous or a session.
    #[test]
    fn cql_reads_writes_batches_and_dangers() {
        let cql = |sql: &str| classified(ConnectionKind::Cassandra, sql);
        for sql in [
            "SELECT * FROM ks.t WHERE id = 1",
            "SELECT JSON * FROM ks.t",
            "DESCRIBE KEYSPACES",
            "DESCRIBE TABLE ks.t",
            "LIST ROLES",
            "list users",
            "LIST ALL PERMISSIONS OF bob",
            "LIST PERMISSIONS ON ks.t",
            "SELECT 'a' FROM t // DROP TABLE t",
        ] {
            let class = cql(sql);
            assert_eq!((class.class, class.session_state, class.danger.clone()), (StatementClass::Read, false, None), "{sql}");
        }
        for sql in [
            "INSERT INTO ks.t (id, v) VALUES (1, 'a')",
            "UPDATE ks.t SET v = 'b' WHERE id = 1",
            "CREATE TABLE ks.t (id int PRIMARY KEY)",
            "ALTER TABLE ks.t ADD c int",
            "LIST ROLES; DROP TABLE t",
            "LISTEN x",
        ] {
            assert_eq!(cql(sql).class, StatementClass::Write, "{sql}");
        }
        // A batch is one statement and one write; its data changes are data, not schema.
        let batch = cql("BEGIN BATCH INSERT INTO t (id) VALUES (1); UPDATE t SET v = 2 WHERE id = 1; APPLY BATCH");
        assert_eq!((batch.statements, batch.class, batch.session_state, batch.schema, batch.danger.clone()), (1, StatementClass::Write, false, false, None));
        assert_eq!(cql("BEGIN UNLOGGED BATCH INSERT INTO t (id) VALUES (1); APPLY BATCH;").statements, 1);
        assert_eq!(cql("BEGIN COUNTER BATCH UPDATE c SET n = n + 1 WHERE id = 1; APPLY BATCH").statements, 1);
        assert_eq!(cql("INSERT INTO t (id) VALUES (1); INSERT INTO t (id) VALUES (2)").statements, 2);
        // What is in a batch is judged like the same statement alone.
        assert!(cql("BEGIN BATCH INSERT INTO t (id) VALUES (1); DELETE FROM t WHERE id = 2; APPLY BATCH").danger.is_some());
        assert!(cql("BEGIN BATCH DELETE FROM t WHERE id = 2; APPLY BATCH").danger.is_some());
        assert!(cql("BEGIN UNLOGGED BATCH DELETE FROM t WHERE id = 2; APPLY BATCH").danger.is_some());
        assert!(cql("BEGIN BATCH DROP TABLE t; APPLY BATCH").danger.is_some());
        // The rest of a transaction's words are still a session.
        for sql in ["USE ks", "BEGIN", "COMMIT", "BEGIN TRANSACTION"] {
            assert!(cql(sql).session_state, "{sql}");
        }
        for sql in [
            "DROP TABLE ks.t",
            "DROP KEYSPACE ks",
            "TRUNCATE ks.t",
            "TRUNCATE TABLE ks.t",
            "ALTER TABLE ks.t DROP c",
            "ALTER KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
            "DELETE FROM ks.t WHERE id = 1",
            "DELETE v FROM ks.t WHERE id = 1",
            "DELETE FROM ks.t",
            "UPDATE ks.t SET v = 1",
            "GRANT SELECT ON ks.t TO bob",
            "REVOKE SELECT ON ks.t FROM bob",
            "CREATE ROLE bob WITH PASSWORD = 'x'",
            "ALTER ROLE bob WITH PASSWORD = 'y'",
            "DROP USER bob",
            "CREATE OR REPLACE FUNCTION ks.f(a int) CALLED ON NULL INPUT RETURNS int LANGUAGE java AS 'return a;'",
            "CREATE AGGREGATE ks.a(int) SFUNC f STYPE int",
        ] {
            assert!(cql(sql).danger.is_some(), "{sql}");
        }
        for sql in [
            "CREATE KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
            "CREATE TABLE ks.t (id int PRIMARY KEY)",
            "CREATE INDEX ON ks.t (v)",
            "CREATE MATERIALIZED VIEW ks.mv AS SELECT * FROM ks.t WHERE v IS NOT NULL PRIMARY KEY (v, id)",
            "CREATE TYPE ks.addr (street text)",
            "ALTER TABLE ks.t ADD c int",
            "INSERT INTO ks.t (id) VALUES (1)",
            "UPDATE ks.t SET v = 1 WHERE id = 1",
        ] {
            assert_eq!(cql(sql).danger, None, "{sql}");
        }
        assert!(cql("CREATE TABLE ks.t (id int PRIMARY KEY)").schema && !cql("INSERT INTO t (id) VALUES (1)").schema);
    }

    /// Firebird PSQL: a block with sub-routines and later declarations, an ordinary body, and bodies with a change that needs a look.
    const FB_BLOCK: &str = "EXECUTE BLOCK AS\nDECLARE A INT = 1;\nDECLARE FUNCTION F (X INT) RETURNS INT AS BEGIN RETURN X; END\nDECLARE B INT = 2;\nBEGIN\n  INSERT INTO t VALUES (:A);\n  INSERT INTO t VALUES (F(:B));\nEND";

    #[test]
    fn a_firebird_block_or_routine_is_one_statement_with_the_semicolons_of_its_body() {
        let fb = |sql: &str| classified(ConnectionKind::Firebird, sql);
        for sql in [
            FB_BLOCK,
            "CREATE OR ALTER PROCEDURE p (a INT) RETURNS (b INT) AS DECLARE VARIABLE x INT; BEGIN x = a; b = x; SUSPEND; END",
            "CREATE TRIGGER g FOR t BEFORE INSERT AS BEGIN NEW.a = 1; NEW.b = 2; END",
            "CREATE PACKAGE BODY pk AS BEGIN FUNCTION f RETURNS INT AS BEGIN RETURN 1; END END",
            "SET TERM ^ ;\nCREATE PROCEDURE p AS BEGIN EXIT; END^\nSET TERM ; ^",
        ] {
            let class = fb(sql);
            assert_eq!((class.statements, class.class, class.danger.clone()), (1, StatementClass::Write, None), "{sql}");
        }
        // Two statements stay two, a block is one of them.
        assert_eq!(fb(&format!("{FB_BLOCK}; SELECT 1 FROM rdb$database")).statements, 2);
        assert_eq!(fb("SELECT 1 FROM t; SELECT 2 FROM t").statements, 2);
    }

    #[test]
    fn a_firebird_block_is_judged_on_every_statement_of_its_whole_body() {
        let fb = |sql: &str| classified(ConnectionKind::Firebird, sql);
        for sql in [
            // The first statement of the body, after the `BEGIN`, with no `;` before it, and a later one.
            "EXECUTE BLOCK AS BEGIN DELETE FROM t END",
            "EXECUTE BLOCK AS BEGIN INSERT INTO t VALUES (1); DELETE FROM t; END",
            "EXECUTE BLOCK AS DECLARE F INT; BEGIN IF (F = 1) THEN DELETE FROM t; END",
            "EXECUTE BLOCK AS BEGIN UPDATE t SET a = 1; END",
            // In a sub-routine, and in a routine that runs later.
            "EXECUTE BLOCK AS DECLARE PROCEDURE SP AS BEGIN DELETE FROM t; END BEGIN EXECUTE PROCEDURE SP; END",
            "CREATE PROCEDURE p AS BEGIN DELETE FROM t; END",
            "CREATE TRIGGER g FOR t BEFORE INSERT AS BEGIN DELETE FROM u; END",
        ] {
            // (A statement of the body that starts after a `;` is already a dangerous statement of its own.)
            assert!(fb(sql).danger.is_some(), "{sql}");
        }
        // A statement that does not start a piece is found in the body, and the verdict says whose body.
        let danger = fb("EXECUTE BLOCK AS BEGIN DELETE FROM t END").danger.unwrap();
        assert!(danger.starts_with("the block body holds a dangerous statement"), "{danger}");
        let danger = fb("CREATE PROCEDURE p AS BEGIN DELETE FROM t; END").danger.unwrap();
        assert!(danger.starts_with("the routine body holds a dangerous statement"), "{danger}");
        for sql in [
            "EXECUTE BLOCK AS BEGIN DELETE FROM t WHERE a = 1; END",
            "EXECUTE BLOCK AS BEGIN UPDATE t SET a = 1 WHERE b = 2; INSERT INTO u VALUES (1); END",
            "EXECUTE BLOCK AS BEGIN FOR SELECT a FROM t INTO :x DO INSERT INTO u VALUES (:x); END",
            "CREATE TRIGGER g FOR t BEFORE UPDATE OR DELETE AS BEGIN NEW.a = 1; END",
        ] {
            assert_eq!(fb(sql).danger, None, "{sql}");
        }
    }
}
