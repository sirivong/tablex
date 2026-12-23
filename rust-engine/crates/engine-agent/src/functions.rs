//! Functions and clauses an agent may never run, whatever its access level.
//!
//! The statement classifier proves a statement is a *pure read lexically*,
//! but a pure `SELECT` can still reach outside the table data: read server
//! files, call out to the network, run server-side code, change server state
//! (`nextval`, advisory locks) or burn CPU. This module scans the lexed token
//! stream (never strings, comments or dollar-quoted text) for calls of such
//! functions (identifier followed by `(`, also schema-qualified, quoted,
//! any letter case) and for a few clauses, per dialect.
//!
//! **A denylist is never complete.** It is the first of two layers; the second
//! is the driver executing the statement read-only
//! (`QueryRequest.payload.read_only`, capability `query.read_only`), which
//! stops a write whatever hides it. Reads of files and the network are only
//! stopped here (and by the database user's own privileges).

use crate::ports::ConnectionKind;
use engine_driver_kit::sql::SqlLexOptions;

/// A pattern for function names; `*` matches any run of characters.
type Pattern = &'static str;

/// ClickHouse table functions and other functions that reach beyond the
/// server's tables: object storage and the network (`s3*`, `gcs*`, `hdfs*`,
/// `azureBlobStorage*`, `iceberg*`, `deltaLake*`, `hudi*`, `hive`, `url`,
/// `urlCluster`), server files (`file`, `fileCluster`), other servers
/// (`remote*`, `cluster*`, `mysql`, `postgresql`, `mongodb`, `redis`,
/// `sqlite`, `odbc`, `jdbc`, `ytsaurus`), message brokers (`kafka`, `nats`,
/// `rabbitmq`), a program (`executable`), the request body (`input`),
/// dictionaries, which read external sources (`dictGet*`) and MergeTree
/// internals (`mergeTreeIndex`).
///
/// `file` and `url` are listed by exact name, not `file*` / `url*`: those
/// globs would also refuse harmless built-ins (`filesystemAvailable`,
/// `filesystemCapacity`, `URLHash`, `URLHierarchy`, `URLPathHierarchy`).
/// Every other glob below was checked against ClickHouse's function list and
/// catches only functions of its family.
const CLICKHOUSE: &[Pattern] = &[
    "url",
    "urlCluster",
    "file",
    "fileCluster",
    "remote*",
    "cluster*",
    "s3*",
    "gcs*",
    "azureBlobStorage*",
    "hdfs*",
    "iceberg*",
    "deltaLake*",
    "hudi*",
    "hive",
    "mysql",
    "postgresql",
    "mongodb",
    "redis",
    "sqlite",
    "odbc",
    "jdbc",
    "ytsaurus",
    "kafka",
    "nats",
    "rabbitmq",
    "executable",
    "input",
    "dictGet*",
    "mergeTreeIndex",
];

/// ClickHouse: a `SETTINGS` clause (`SELECT ... SETTINGS max_threads = 1`)
/// changes how the server runs the query (limits, `readonly`-adjacent
/// switches, external access); agents may not send one. Extra defence: the
/// settings the driver itself sends are not affected.
const CLICKHOUSE_CLAUSE: &str = "SETTINGS";

/// PostgreSQL: `pg_read_*`, `pg_ls_*`, `pg_stat_file`, `lo_import` /
/// `lo_export` read or write server files, `pg_file_*` / `pg_logdir_ls`
/// (adminpack) write, rename and remove them, `lo_from_bytea` / `lo_put` /
/// `lo_create` / `lo_creat` / `lo_unlink` change large objects; `pg_promote`,
/// `pg_switch_wal`, `pg_stat_reset*`, `pg_current_logfile` change or probe
/// server state; `dblink*` opens connections and runs remote SQL;
/// `query_to_xml*` / `cursor_to_xml` run the SQL text they are given;
/// `pg_terminate_backend`, `pg_cancel_backend`, `pg_reload_conf`,
/// `pg_rotate_logfile`, `set_config` change server or session state;
/// `nextval` / `setval` change sequences; advisory locks hold server-wide
/// locks; `pg_logical_emit_message`, `pg_notify` write to WAL / listeners;
/// `pg_create_*`, `pg_drop_*`, `pg_replication_*` manage slots, origins and
/// replication.
const POSTGRESQL: &[Pattern] = &[
    "pg_read_file",
    "pg_read_binary_file",
    "pg_ls_dir",
    "pg_ls_logdir",
    "pg_ls_waldir",
    "pg_ls_*",
    "pg_stat_file",
    "lo_import",
    "lo_export",
    "dblink*",
    "query_to_xml",
    "query_to_xml_and_xmlschema",
    "cursor_to_xml",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "set_config",
    "nextval",
    "setval",
    "pg_advisory_*lock*",
    "pg_try_advisory_*",
    "pg_logical_emit_message",
    "pg_create_*",
    "pg_drop_*",
    "pg_replication_*",
    "pg_notify",
    "pg_file_*",
    "pg_logdir_ls",
    "pg_ls_tmpdir",
    "pg_ls_archive_statusdir",
    "pg_promote",
    "pg_switch_wal",
    "pg_stat_reset*",
    "pg_current_logfile",
    "lo_from_bytea",
    "lo_put",
    "lo_unlink",
    "lo_create",
    "lo_creat",
];

/// MySQL / MariaDB: `load_file` reads server files; `sys_exec` / `sys_eval`
/// (UDFs) run programs; `get_lock` / `release_lock` hold server-wide named
/// locks; `benchmark` burns CPU (`sleep` is allowed: the statement timeout
/// applies).
const MYSQL: &[Pattern] = &[
    "load_file",
    "sys_exec",
    "sys_eval",
    "get_lock",
    "release_lock",
    "benchmark",
];

/// SQLite: `load_extension` loads native code; `readfile` / `writefile` /
/// `edit` (CLI extensions) touch files; `fts3_tokenizer` registers a
/// tokenizer by pointer.
const SQLITE: &[Pattern] = &[
    "load_extension",
    "readfile",
    "writefile",
    "edit",
    "fts3_tokenizer",
];

/// SQL Server: `OPENROWSET` (with `BULK`, reads a file of the server; also reaches other servers),
/// `OPENDATASOURCE` and `OPENQUERY` reach other servers and run text there, and the table
/// functions that read the server's own files (`fn_xe_file_target_read_file`, `fn_get_audit_file`,
/// `fn_trace_gettable`) or its transaction log (`fn_dblog`, `fn_dump_dblog`).
const MSSQL: &[Pattern] = &[
    "openrowset",
    "opendatasource",
    "openquery",
    "fn_xe_file_target_read_file",
    "fn_get_audit_file",
    "fn_trace_gettable",
    "fn_dblog",
    "fn_dump_dblog",
];

/// Oracle: `BFILENAME` names a file of the server; the URI types (`HTTPURITYPE('http://...')`,
/// `DBURITYPE`) fetch from the network or the database. The packages that reach files, the network
/// and server state are judged by the package name, see [`package_blocked`].
const ORACLE: &[Pattern] = &["bfilename", "httpuritype", "xdburitype", "dburitype", "urifactory", "sys_dburigen"];

/// Db2: `ADMIN_CMD` runs the server's administrative commands (`EXPORT`, `LOAD`, `BACKUP`...). The
/// modules that reach files and the network are judged by the module name, see [`package_blocked`].
const DB2: &[Pattern] = &["admin_cmd"];

/// Firebird: `GEN_ID` advances a generator for everybody, whatever the transaction does (`GEN_ID(g, 0)` only reads it, and
/// is as good as refused: a script that needs the value reads `RDB$GENERATORS` / `RDB$GET_CONTEXT`'s catalog instead), and
/// `RDB$SET_CONTEXT` writes the session's context variables, which is session state an agent may not set. `NEXT VALUE FOR`
/// is refused as a clause. Calling a procedure or an external function is a call like any other (the driver's read-only
/// transaction refuses a write); what administers the server is in [`crate::server_sql`].
const FIREBIRD: &[Pattern] = &["gen_id", "rdb$set_context"];

/// Trino: a table function (`TABLE(catalog.system.query(query => '...'))`, `procedure`, `unload`, `raw_query`...) is the connectors'
/// way to hand a text or a job to the source behind a catalog, and runs there outside anything the classifier read, while Trino's own
/// read-only transaction is not enforced by every connector, so the driver offers no read-only run. An agent may call only the
/// built-ins that read, whatever the catalog and the case: any other `TABLE(name(` is refused (see [`trino_table_function`]).
const TRINO_READ_FUNCTIONS: &[&str] = &["exclude_columns", "sequence", "table_changes"];

/// Oracle and Db2 packages (modules) that read or write files, call out to the network, run text or
/// schedule jobs: any `NAME.` of these, wherever it appears, is refused. `DBMS_*` is refused except
/// the packages below, which only compute or read the catalog.
fn package_blocked(kind: ConnectionKind, name: &str) -> bool {
    const SAFE: &[&str] = &[
        "dbms_lob",
        "dbms_random",
        "dbms_utility",
        "dbms_metadata",
        "dbms_xplan",
        "dbms_assert",
        "dbms_output",
        "dbms_crypto",
    ];
    if !matches!(kind, ConnectionKind::Oracle | ConnectionKind::Db2) {
        return false;
    }
    let name = name.to_ascii_lowercase();
    if name.starts_with("utl_") || name.starts_with("owa_") {
        return true;
    }
    if kind == ConnectionKind::Oracle && matches!(name.as_str(), "htp" | "htf" | "wpg_docload" | "ctx_ddl") {
        return true;
    }
    name.starts_with("dbms_") && !SAFE.contains(&name.as_str())
}

fn table(kind: ConnectionKind) -> &'static [Pattern] {
    match kind {
        ConnectionKind::Mssql => MSSQL,
        ConnectionKind::Oracle => ORACLE,
        ConnectionKind::Db2 => DB2,
        ConnectionKind::Firebird => FIREBIRD,
        // Judged by `trino_table_function`, an allowlist.
        ConnectionKind::Trino => &[],
        // CQL has no function that reaches a file or another server; a user-defined function is code a `CREATE FUNCTION` makes
        // (judged by `server_sql`).
        ConnectionKind::Cassandra => &[],
        // The SQL of both servers has no function that reaches a file or another server; a console request is judged by
        // its path (`elasticsearch`).
        ConnectionKind::Elasticsearch => &[],
        // A command of the Kafka language is no SQL: it has no function to call.
        ConnectionKind::Kafka => &[],
        // No SQL at all: a NATS connection is read and changed through `nats_read` and `nats_write`.
        ConnectionKind::Nats => &[],
        // PartiQL has no function that reaches anything but the item it is applied to (`dynamodb` judges the text).
        ConnectionKind::Dynamodb => &[],
        ConnectionKind::ClickHouse => CLICKHOUSE,
        ConnectionKind::PostgreSql => POSTGRESQL,
        ConnectionKind::MySql | ConnectionKind::MariaDb => MYSQL,
        ConnectionKind::Sqlite => SQLITE,
        // Judged by `crate::duckdb`, not by a list of names.
        ConnectionKind::DuckDb | ConnectionKind::MongoDb | ConnectionKind::Redis => &[],
    }
}

pub(crate) fn glob_matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    if !name.starts_with(first) {
        return false;
    }
    let mut rest = &name[first.len()..];
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    /// A quoted identifier (`"x"`, `` `x` ``, `[x]`), `unicode` for PostgreSQL `U&"..."`.
    Ident {
        text: String,
        unicode: bool,
    },
    Open,
    Dot,
    Semicolon,
    Equals,
    /// `@` (Oracle: a database link `table@link`).
    At,
    Other,
}

struct Scanner<'a> {
    bytes: &'a [u8],
    text: &'a str,
    options: &'a SqlLexOptions,
    at: usize,
    /// Open `/*! ... */` executable comments (their content is code).
    executable_depth: u32,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str, options: &'a SqlLexOptions) -> Self {
        Self {
            bytes: text.as_bytes(),
            text,
            options,
            at: 0,
            executable_depth: 0,
        }
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.at + offset).copied()
    }

    fn skip_quoted(&mut self, quote: u8, backslash: bool) -> String {
        let mut content = Vec::new();
        self.at += 1;
        while let Some(byte) = self.peek(0) {
            if backslash && byte == b'\\' {
                if let Some(next) = self.peek(1) {
                    content.push(byte);
                    content.push(next);
                }
                self.at += 2;
                continue;
            }
            if byte == quote {
                if self.peek(1) == Some(quote) {
                    content.push(quote);
                    self.at += 2;
                    continue;
                }
                self.at += 1;
                break;
            }
            content.push(byte);
            self.at += 1;
        }
        String::from_utf8_lossy(&content).into_owned()
    }

    fn skip_block_comment(&mut self) {
        let mut depth = 1;
        self.at += 2;
        while self.at < self.bytes.len() && depth > 0 {
            if self.options.nested_block_comments
                && self.peek(0) == Some(b'/')
                && self.peek(1) == Some(b'*')
            {
                depth += 1;
                self.at += 2;
            } else if self.peek(0) == Some(b'*') && self.peek(1) == Some(b'/') {
                depth -= 1;
                self.at += 2;
            } else {
                self.at += 1;
            }
        }
    }

    /// The rest of a line comment: PostgreSQL ends it at `\r` as well as `\n`, the other
    /// engines at `\n` only (the kit's `line_comment_ends_at_cr`).
    fn skip_line(&mut self) {
        while let Some(byte) = self.peek(0) {
            self.at += 1;
            if byte == b'\n' || (byte == b'\r' && self.options.line_comment_ends_at_cr) {
                break;
            }
        }
    }

    /// `$tag$` at the cursor, if the dialect has dollar quotes.
    fn dollar_tag(&self) -> Option<usize> {
        if !self.options.dollar_quotes || self.peek(0) != Some(b'$') {
            return None;
        }
        let mut end = self.at + 1;
        while end < self.bytes.len()
            && (self.bytes[end].is_ascii_alphanumeric() || self.bytes[end] == b'_')
        {
            end += 1;
        }
        let tag_is_numeric_start = self.bytes.get(self.at + 1).is_some_and(u8::is_ascii_digit);
        (self.bytes.get(end) == Some(&b'$') && !tag_is_numeric_start).then_some(end + 1)
    }

    fn next(&mut self, previous_e: bool) -> Option<Token> {
        loop {
            let byte = self.peek(0)?;
            match byte {
                b' ' | b'\t' | b'\r' | b'\n' | 0x0c => self.at += 1,
                // DuckDB's tokenizer reads a vertical tab as white space too.
                0x0b if self.options.duckdb_tokenizer => self.at += 1,
                b'-' if self.peek(1) == Some(b'-')
                    && (!self.options.dash_comment_needs_space
                        || self
                            .peek(2)
                            .is_none_or(|b| b.is_ascii_whitespace() || b.is_ascii_control())) =>
                {
                    self.skip_line();
                }
                b'#' if self.options.hash_comments => self.skip_line(),
                b'/' if self.peek(1) == Some(b'*') => {
                    let executable = self.options.executable_comments && self.peek(2) == Some(b'!')
                        || self.options.mariadb_comments
                            && self.peek(2) == Some(b'M')
                            && self.peek(3) == Some(b'!');
                    if executable {
                        // The content is code: skip the opener and any version digits.
                        self.at += if self.peek(2) == Some(b'M') { 4 } else { 3 };
                        while self.peek(0).is_some_and(|b| b.is_ascii_digit()) {
                            self.at += 1;
                        }
                        self.executable_depth += 1;
                    } else {
                        self.skip_block_comment();
                    }
                }
                b'*' if self.executable_depth > 0 && self.peek(1) == Some(b'/') => {
                    self.executable_depth -= 1;
                    self.at += 2;
                }
                _ => break,
            }
        }
        let byte = self.peek(0)?;
        let token = match byte {
            b'\'' => {
                let backslash =
                    self.options.backslash_escapes || (self.options.e_strings && previous_e);
                self.skip_quoted(b'\'', backslash);
                Token::Other
            }
            b'"' if self.options.double_quote_is_identifier => {
                let text = self.skip_quoted(b'"', self.options.backslash_in_identifiers);
                Token::Ident {
                    text,
                    unicode: false,
                }
            }
            b'"' => {
                self.skip_quoted(b'"', self.options.backslash_escapes);
                Token::Other
            }
            b'`' if self.options.backtick_identifiers => {
                let text = self.skip_quoted(b'`', self.options.backslash_in_identifiers);
                Token::Ident {
                    text,
                    unicode: false,
                }
            }
            b'[' if self.options.bracket_identifiers => {
                self.at += 1;
                let start = self.at;
                while self.at < self.bytes.len() && self.bytes[self.at] != b']' {
                    self.at += 1;
                }
                let text = self.text.get(start..self.at).unwrap_or_default().to_owned();
                self.at += 1;
                Token::Ident {
                    text,
                    unicode: false,
                }
            }
            b'$' if self.dollar_tag().is_some() => {
                let end = self.dollar_tag().unwrap_or(self.at + 1);
                let tag = self.text[self.at..end].to_owned();
                self.at = end;
                match self.text[self.at..].find(&tag) {
                    Some(close) => self.at += close + tag.len(),
                    None => self.at = self.bytes.len(),
                }
                Token::Other
            }
            b'(' => {
                self.at += 1;
                Token::Open
            }
            b'.' => {
                self.at += 1;
                Token::Dot
            }
            b';' => {
                self.at += 1;
                Token::Semicolon
            }
            byte if byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80 => {
                let start = self.at;
                while self.at < self.bytes.len()
                    && (self.bytes[self.at].is_ascii_alphanumeric()
                        || matches!(self.bytes[self.at], b'_' | b'$')
                        || self.bytes[self.at] >= 0x80)
                {
                    self.at += 1;
                }
                // PostgreSQL `U&"..."` identifier with Unicode escapes.
                Token::Word(self.text.get(start..self.at).unwrap_or_default().to_owned())
            }
            byte if byte.is_ascii_digit() => {
                while self.at < self.bytes.len()
                    && (self.bytes[self.at].is_ascii_alphanumeric()
                        || matches!(self.bytes[self.at], b'_' | b'.'))
                {
                    self.at += 1;
                }
                Token::Other
            }
            b'=' => {
                self.at += 1;
                Token::Equals
            }
            b'@' => {
                self.at += 1;
                Token::At
            }
            _ => {
                self.at += 1;
                Token::Other
            }
        };
        Some(token)
    }
}

fn tokens(sql: &str, options: &SqlLexOptions) -> Vec<Token> {
    let mut scanner = Scanner::new(sql, options);
    let mut out: Vec<Token> = Vec::new();
    let mut previous_e = false;
    while let Some(token) = scanner.next(previous_e) {
        // `E'...'` is a lone `E` right before the quote (whitespace between
        // them would make it a column named `e` followed by a plain string).
        previous_e = matches!(&token, Token::Word(word) if word.eq_ignore_ascii_case("e"))
            && scanner.peek(0) == Some(b'\'');
        // `U&"..."`: a lone `U` and `&` right before a quoted identifier.
        if let Token::Ident { text, .. } = &token {
            let unicode = matches!(
                out.as_slice(),
                [.., Token::Word(u), Token::Other] if u.eq_ignore_ascii_case("u")
            ) && options.double_quote_is_identifier
                && !options.backtick_identifiers;
            out.push(Token::Ident {
                text: text.clone(),
                unicode,
            });
            continue;
        }
        out.push(token);
    }
    out
}

/// What is wrong with `sql` for an agent, if anything: the offending function
/// (`pg_read_file`) or clause (`INTO OUTFILE`), as written in the text.
pub fn blocked_function(
    sql: &str,
    kind: ConnectionKind,
    options: &SqlLexOptions,
) -> Option<String> {
    if kind == ConnectionKind::DuckDb {
        return crate::duckdb::blocked(sql, options);
    }
    if let Some(statement) = file_statement(sql, kind, options) {
        return Some(statement);
    }
    if kind == ConnectionKind::PostgreSql {
        if let Some(routine) = routine_issue(sql, options) {
            return Some(routine);
        }
    }
    if matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb) {
        if let Some(routine) = mysql_dynamic_sql(sql, options) {
            return Some(routine);
        }
        if let Some(native) = mysql_native_code(sql, options) {
            return Some(native);
        }
    }
    if kind == ConnectionKind::PostgreSql {
        if let Some(found) = pg_object_options_issue(sql, options) {
            return Some(found);
        }
    }
    if kind == ConnectionKind::Trino {
        return trino_table_function(&tokens(sql, options));
    }
    let patterns = table(kind);
    if patterns.is_empty() {
        return None;
    }
    let tokens = tokens(sql, options);
    for (index, token) in tokens.iter().enumerate() {
        // Clauses.
        if let Token::Word(word) = token {
            let next = word_at(&tokens, index + 1);
            let upper = word.to_ascii_uppercase();
            let is_clause = match (upper.as_str(), next.as_deref()) {
                ("INTO", Some("OUTFILE" | "DUMPFILE")) => matches!(
                    kind,
                    ConnectionKind::MySql | ConnectionKind::MariaDb | ConnectionKind::ClickHouse
                ),
                ("FROM", Some("INFILE")) => kind == ConnectionKind::ClickHouse,
                // A sequence advances for everybody, whatever the transaction does.
                ("NEXT", Some("VALUE")) => matches!(kind, ConnectionKind::Mssql | ConnectionKind::Db2 | ConnectionKind::Firebird),
                ("NEXTVAL", _) => matches!(kind, ConnectionKind::Oracle | ConnectionKind::Db2),
                ("LOAD", Some("DATA" | "XML")) => {
                    matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb)
                        && starts_statement(&tokens, index)
                }
                ("HANDLER", _) => {
                    matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb)
                        && starts_statement(&tokens, index)
                }
                _ => false,
            };
            if is_clause {
                return Some(match next {
                    Some(next) if upper != "HANDLER" && upper != "NEXTVAL" => format!("{upper} {next}"),
                    _ => upper,
                });
            }
        }
        // Oracle: `table@link` reads another database.
        if kind == ConnectionKind::Oracle && *token == Token::At {
            return Some("a database link (`name@link`)".to_owned());
        }
        // Oracle and Db2: a package that reaches files, the network or server state.
        if let (Token::Word(name) | Token::Ident { text: name, .. }, Some(Token::Dot)) = (token, tokens.get(index + 1)) {
            if package_blocked(kind, name) {
                return Some(crate::sanitize::clean_name(name, crate::sanitize::MAX_NAME_CHARS));
            }
        }
        // Calls: a name followed by `(`.
        let name = match token {
            Token::Word(name) => name.as_str(),
            Token::Ident { text, unicode } => {
                if *unicode && tokens.get(index + 1) == Some(&Token::Open) {
                    return Some(
                        "U&\"…\"(…) (an identifier written with Unicode escapes)".to_owned(),
                    );
                }
                text.as_str()
            }
            _ => continue,
        };
        if tokens.get(index + 1) != Some(&Token::Open) {
            continue;
        }
        if declares_name(&tokens, index) {
            continue;
        }
        if patterns.iter().any(|pattern| glob_matches(pattern, name)) {
            return Some(crate::sanitize::clean_name(
                name,
                crate::sanitize::MAX_NAME_CHARS,
            ));
        }
    }
    None
}

/// Trino: the first `TABLE(<name>(` whose last name part is not one of [`TRINO_READ_FUNCTIONS`] (fails closed: a table function of a
/// connector that is not known to read is refused). The name may be qualified, quoted or in any case; comments and white space
/// between the tokens are gone in the token stream. `TABLE(t)` (a table argument) has no `(` after the name and passes.
fn trino_table_function(tokens: &[Token]) -> Option<String> {
    for (index, token) in tokens.iter().enumerate() {
        if !matches!(token, Token::Word(word) if word.eq_ignore_ascii_case("table")) || tokens.get(index + 1) != Some(&Token::Open) {
            continue;
        }
        let mut at = index + 2;
        let mut last = None;
        while let Some(Token::Word(name) | Token::Ident { text: name, .. }) = tokens.get(at) {
            last = Some(name);
            at += 1;
            if tokens.get(at) == Some(&Token::Dot) {
                at += 1;
            } else {
                break;
            }
        }
        if let (Some(name), Some(Token::Open)) = (last, tokens.get(at)) {
            if !TRINO_READ_FUNCTIONS.iter().any(|allowed| name.eq_ignore_ascii_case(allowed)) {
                return Some(crate::sanitize::clean_name(name, crate::sanitize::MAX_NAME_CHARS));
            }
        }
    }
    None
}

/// A statement that reads or writes a file of the database server's machine (or runs a program)
/// by its own syntax, not by a function: SQLite `ATTACH [DATABASE]` (opens, or creates, any file as a
/// database) and `VACUUM [schema] INTO 'file'` (writes a copy of the database to a file), PostgreSQL
/// `COPY ... TO|FROM '<file>'` and `COPY ... TO|FROM PROGRAM '<command>'`, and the `file_fdw` way to
/// the same two (`CREATE EXTENSION file_fdw`, a `CREATE SERVER` on it, a foreign table with a
/// `filename` or `program` option). `COPY ... TO STDOUT` and
/// `FROM STDIN` use the connection and are not files. Found in the token stream, so a string, a
/// comment or a quoted name never counts; every statement of the text is looked at.
fn file_statement(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> Option<String> {
    use engine_driver_kit::sql::{tokens, SqlTokenKind};
    if !matches!(kind, ConnectionKind::Sqlite | ConnectionKind::PostgreSql) {
        return None;
    }
    let scan = tokens(sql, options);
    scan.tokens
        .split(|token| token.kind == SqlTokenKind::Semicolon)
        .find_map(|statement| file_statement_of(sql, kind, statement))
}

/// [`file_statement`] for the tokens of one statement.
fn file_statement_of(
    sql: &str,
    kind: ConnectionKind,
    statement: &[engine_driver_kit::sql::SqlToken],
) -> Option<String> {
    use engine_driver_kit::sql::SqlTokenKind;
    let words: Vec<Option<String>> = statement
        .iter()
        .map(|token| (token.kind == SqlTokenKind::Word).then(|| sql[token.range.clone()].to_ascii_uppercase()))
        .collect();
    match (kind, words.first().and_then(|word| word.as_deref())) {
        (ConnectionKind::Sqlite, Some("ATTACH")) => return Some("ATTACH DATABASE".to_owned()),
        (ConnectionKind::Sqlite, Some("VACUUM")) if words.iter().any(|word| word.as_deref() == Some("INTO")) => {
            return Some("VACUUM INTO".to_owned());
        }
        (ConnectionKind::PostgreSql, Some("COPY")) => {
            // The first TO or FROM outside parentheses (`COPY (SELECT ... FROM t)` has its own).
            let mut depth = 0usize;
            for (at, token) in statement.iter().enumerate() {
                match token.kind {
                    SqlTokenKind::Open => depth += 1,
                    SqlTokenKind::Close => depth = depth.saturating_sub(1),
                    _ if depth == 0 => {
                        let Some(direction) = words[at].as_deref().filter(|word| matches!(*word, "TO" | "FROM")) else {
                            continue;
                        };
                        let target = words.get(at + 1).and_then(|word| word.as_deref());
                        if !matches!(target, Some("STDIN" | "STDOUT")) {
                            return Some(format!("COPY {direction} a file or program"));
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        // Loads a shared library into the server's process.
        (ConnectionKind::PostgreSql, Some("LOAD")) => return Some("LOAD of a shared library".to_owned()),
        (ConnectionKind::PostgreSql, Some("CREATE" | "ALTER")) => {
            if let Some(found) = file_fdw_statement(sql, statement, &words) {
                return Some(found);
            }
        }
        _ => {}
    }
    None
}

/// PostgreSQL `file_fdw` reads a file or the output of a program through a foreign table, as `COPY
/// FROM` does: `CREATE EXTENSION file_fdw`, `CREATE SERVER ... FOREIGN DATA WRAPPER file_fdw` (or
/// a wrapper made on its handler), and `CREATE|ALTER FOREIGN TABLE ... OPTIONS (filename '...' |
/// program '...')`. An option name may be a quoted identifier; a value is a string, never read as one.
/// `words` is the upper-cased text of each word of `statement` (`None` for any other token).
fn file_fdw_statement(
    sql: &str,
    statement: &[engine_driver_kit::sql::SqlToken],
    words: &[Option<String>],
) -> Option<String> {
    use engine_driver_kit::sql::SqlTokenKind;
    let verb = words.first()?.as_deref()?;
    let name = |at: usize| -> Option<String> {
        let token = statement.get(at)?;
        let text = &sql[token.range.clone()];
        match token.kind {
            SqlTokenKind::Word => Some(text.to_ascii_uppercase()),
            SqlTokenKind::Quoted if text.starts_with('"') => Some(text.trim_matches('"').to_ascii_uppercase()),
            _ => None,
        }
    };
    let word = |at: usize| words.get(at).and_then(|word| word.as_deref());
    let on_file_fdw = || (2..statement.len()).any(|at| matches!(name(at).as_deref(), Some("FILE_FDW" | "FILE_FDW_HANDLER")));
    match (verb, word(1), word(2)) {
        ("CREATE", Some("EXTENSION"), _) if on_file_fdw() => Some("CREATE EXTENSION file_fdw".to_owned()),
        ("CREATE", Some("SERVER"), _) if on_file_fdw() => Some("CREATE SERVER on file_fdw".to_owned()),
        ("CREATE", Some("FOREIGN"), Some("DATA")) if on_file_fdw() => {
            Some("CREATE FOREIGN DATA WRAPPER on file_fdw".to_owned())
        }
        (_, Some("FOREIGN"), Some("TABLE")) => {
            for at in 0..statement.len() {
                if name(at).as_deref() != Some("OPTIONS") || statement.get(at + 1).map(|next| next.kind) != Some(SqlTokenKind::Open) {
                    continue;
                }
                let mut depth = 0usize;
                for (inner, token) in statement.iter().enumerate().skip(at + 1) {
                    match token.kind {
                        SqlTokenKind::Open => depth += 1,
                        SqlTokenKind::Close => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ if matches!(name(inner).as_deref(), Some("FILENAME" | "PROGRAM")) => {
                            return Some(format!("{verb} FOREIGN TABLE with a file or program option"));
                        }
                        _ => {}
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// PostgreSQL `CREATE [OR REPLACE] FUNCTION|PROCEDURE`: the body is a string, so the scans of the
/// token stream never see inside it (`... AS $$ COPY t TO PROGRAM 'id' $$ LANGUAGE plpgsql`).
/// Only the languages whose body is SQL text the scans can read are allowed: `sql`, and `plpgsql`
/// (a trigger function, `RETURNS trigger LANGUAGE plpgsql`, is the usual one). Any other language
/// (`plpython3u`, `plperlu`, `c`, `internal`, ...) is code we do not read and is refused. The body
/// (a `'...'`, `E'...'` or `$tag$...$tag$` literal) is scanned with [`blocked_function`] itself, so
/// what is refused outside a function is refused inside one; a `plpgsql` body also has its `COPY`
/// and `file_fdw` statements looked for after `BEGIN`, `THEN` and the like (not only at the start of
/// a statement), and `EXECUTE` of anything but a plain string literal is refused: dynamic SQL is
/// built when the function runs, so no scan can see it. (MySQL and MariaDB bodies are tokens, not a
/// string: the scans of `blocked_function` already see them. SQLite has no stored routines.)
fn routine_issue(sql: &str, options: &SqlLexOptions) -> Option<String> {
    let routines = match routines(sql, options) {
        Ok(routines) => routines,
        Err(issue) => return Some(issue),
    };
    for (plpgsql, body) in routines {
        if let Some(found) = blocked_function(&body, ConnectionKind::PostgreSql, options) {
            return Some(found);
        }
        if let Some(found) = routine_body_issue(&body, plpgsql, options) {
            return Some(found);
        }
    }
    None
}

/// The bodies of the `CREATE [OR REPLACE] FUNCTION|PROCEDURE` statements of `sql`, each with whether
/// its language is `plpgsql` (else `sql`); `Err` is what makes one unusable (a language that is not
/// read, a body this check cannot read).
fn routines(sql: &str, options: &SqlLexOptions) -> Result<Vec<(bool, String)>, String> {
    use engine_driver_kit::sql::{tokens, SqlTokenKind};
    let scan = tokens(sql, options);
    let mut found = Vec::new();
    for statement in scan.tokens.split(|token| token.kind == SqlTokenKind::Semicolon) {
        let text = |at: usize| statement.get(at).map(|token| &sql[token.range.clone()]);
        let word = |at: usize| {
            statement
                .get(at)
                .filter(|token| token.kind == SqlTokenKind::Word)
                .map(|token| sql[token.range.clone()].to_ascii_uppercase())
        };
        if word(0).as_deref() != Some("CREATE") {
            continue;
        }
        let at = if word(1).as_deref() == Some("OR") && word(2).as_deref() == Some("REPLACE") { 3 } else { 1 };
        let routine = match word(at).as_deref() {
            Some("FUNCTION") => "FUNCTION",
            Some("PROCEDURE") => "PROCEDURE",
            _ => continue,
        };
        let mut depth = 0usize;
        let mut bodies = Vec::new();
        let mut plpgsql = false;
        for (index, token) in statement.iter().enumerate() {
            match token.kind {
                SqlTokenKind::Open => depth += 1,
                SqlTokenKind::Close => depth = depth.saturating_sub(1),
                // Outside the parameter list: `LANGUAGE x` and `AS 'body'`.
                SqlTokenKind::Word if depth == 0 => match word(index).as_deref() {
                    Some("LANGUAGE") => {
                        let language = text(index + 1).unwrap_or_default();
                        let name = language.trim_matches(['\'', '"']);
                        let allowed = !language.starts_with(['e', 'E'])
                            && (name.eq_ignore_ascii_case("sql") || name.eq_ignore_ascii_case("plpgsql"));
                        if !allowed {
                            return Err(format!(
                                "CREATE {routine} in a language other than sql or plpgsql ({})",
                                crate::sanitize::clean_name(language, crate::sanitize::MAX_NAME_CHARS)
                            ));
                        }
                        plpgsql = name.eq_ignore_ascii_case("plpgsql");
                    }
                    Some("AS") => {
                        if let Some(quoted) = statement.get(index + 1).filter(|next| next.kind == SqlTokenKind::Quoted) {
                            let Some(body) = string_body(&sql[quoted.range.clone()]) else {
                                return Err(format!("CREATE {routine} with a body this check cannot read"));
                            };
                            bodies.push(body);
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        found.extend(bodies.into_iter().map(|body| (plpgsql, body)));
    }
    Ok(found)
}

/// The first dangerous statement inside the body of a PostgreSQL routine. A routine runs when it is
/// called or its trigger fires, with no question asked then, so creating one that holds such a
/// statement is as dangerous as running the statement. The statements of the body are judged by
/// [`crate::routines::text_danger`] (the top-level rule: `DROP`, `TRUNCATE`, an `ALTER` that is not
/// additive, `GRANT`, `REVOKE`, `REASSIGN`, a `DELETE` or `UPDATE` without `WHERE`, ... found after
/// `BEGIN`, `THEN` and the like as well), and the string of an `EXECUTE '...'` is judged as the
/// statement it is.
pub fn routine_danger(sql: &str, options: &SqlLexOptions) -> Option<String> {
    use engine_driver_kit::sql::{tokens, SqlTokenKind};
    // Everything looked at is a body this check can read; an unreadable one is refused elsewhere.
    for (_, body) in routines(sql, options).ok()? {
        if let Some(reason) = crate::routines::text_danger(&body, ConnectionKind::PostgreSql, options, 0, None) {
            return Some(crate::routines::in_body("routine", reason));
        }
        let scan = tokens(&body, options);
        for statement in scan.tokens.split(|token| token.kind == SqlTokenKind::Semicolon) {
            for at in 0..statement.len() {
                let is = |index: usize, name: &str| {
                    statement.get(index).is_some_and(|token| {
                        token.kind == SqlTokenKind::Word && body[token.range.clone()].eq_ignore_ascii_case(name)
                    })
                };
                if !is(at, "EXECUTE") || is(at + 1, "FUNCTION") || is(at + 1, "PROCEDURE") {
                    continue;
                }
                let command = statement
                    .get(at + 1)
                    .filter(|next| next.kind == SqlTokenKind::Quoted)
                    .and_then(|next| string_body(&body[next.range.clone()]));
                if let Some(reason) = command
                    .and_then(|command| crate::classify::classify_sql(&command, ConnectionKind::PostgreSql, options).danger)
                {
                    return Some(crate::routines::in_body("routine", reason));
                }
            }
        }
    }
    None
}

/// MySQL / MariaDB: `PREPARE` and `EXECUTE` in the body of a `CREATE PROCEDURE|FUNCTION|TRIGGER|EVENT`
/// run a statement built when the routine runs, which no scan of the text can see. (The body itself
/// is tokens, so the other scans of [`blocked_function`] already read it.)
fn mysql_dynamic_sql(sql: &str, options: &SqlLexOptions) -> Option<String> {
    use engine_driver_kit::sql::{tokens, SqlTokenKind};
    let scan = tokens(sql, options);
    let word = |at: usize| {
        scan.tokens
            .get(at)
            .filter(|token| token.kind == SqlTokenKind::Word)
            .map(|token| sql[token.range.clone()].to_ascii_uppercase())
    };
    // The header must be where a statement starts (a table with a column named `event` is no routine).
    let mut start = 0;
    let routine = loop {
        let end = scan.tokens[start..]
            .iter()
            .position(|token| token.kind == SqlTokenKind::Semicolon)
            .map_or(scan.tokens.len(), |position| start + position);
        if crate::routines::mysql_header(sql, &scan.tokens[start..end]).is_some() {
            break start;
        }
        if end >= scan.tokens.len() {
            return None;
        }
        start = end + 1;
    };
    if let Some(found) = crate::routines::forbidden_in_body(sql, options) {
        return Some(found);
    }
    for at in routine..scan.tokens.len() {
        match word(at).as_deref() {
            Some("PREPARE" | "EXECUTE") => return Some("PREPARE or EXECUTE of dynamic SQL in a routine body".to_owned()),
            // `SET GLOBAL|PERSIST|PERSIST_ONLY x = ...` and `SET @@global.x = ...` change the server for
            // everybody; a statement at the top level is refused for being a `SET`, and so is this
            // one. (A plain `SET v = ...`, `SET NEW.x = ...` and `SET @x = ...` are allowed.)
            Some("GLOBAL" | "PERSIST" | "PERSIST_ONLY") => {
                let previous = at.checked_sub(1);
                let named = previous.is_some_and(|prev| {
                    word(prev).as_deref() == Some("SET") || scan.tokens[prev].kind == SqlTokenKind::Comma
                });
                let at_at = at >= 2
                    && [at - 1, at - 2].iter().all(|&index| {
                        scan.tokens[index].kind == SqlTokenKind::Other && sql.as_bytes()[scan.tokens[index].range.start] == b'@'
                    });
                let in_set = (routine..at)
                    .rev()
                    .take_while(|&index| scan.tokens[index].kind != SqlTokenKind::Semicolon)
                    .any(|index| word(index).as_deref() == Some("SET"));
                if (named || at_at) && in_set {
                    return Some("SET GLOBAL or PERSIST (a setting of the whole server) in a routine body".to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

/// MySQL / MariaDB: what loads native code or reads a file by a clause of its own: `CREATE
/// [AGGREGATE] FUNCTION f RETURNS type SONAME 'lib.so'` (a library of the server's machine, run in
/// its process) and `CREATE|ALTER TABLE ... ENGINE = CONNECT ... FILE_NAME = '...'` (a table over a
/// file, as `file_fdw` is on PostgreSQL).
fn mysql_native_code(sql: &str, options: &SqlLexOptions) -> Option<String> {
    use engine_driver_kit::sql::{tokens, SqlTokenKind};
    let scan = tokens(sql, options);
    for statement in scan.tokens.split(|token| token.kind == SqlTokenKind::Semicolon) {
        let word = |at: usize| {
            statement
                .get(at)
                .filter(|token| token.kind == SqlTokenKind::Word)
                .map(|token| sql[token.range.clone()].to_ascii_uppercase())
        };
        let has = |name: &str| (0..statement.len()).any(|at| word(at).as_deref() == Some(name));
        if matches!(crate::routines::mysql_header(sql, statement), Some((crate::routines::Routine::Function, _))) && has("SONAME") {
            return Some("CREATE FUNCTION ... SONAME (loads a library into the server)".to_owned());
        }
        if matches!(word(0).as_deref(), Some("CREATE" | "ALTER"))
            && has("FILE_NAME")
            && crate::routines::engine_value(sql, statement).as_deref() == Some("CONNECT")
        {
            return Some("CREATE TABLE with ENGINE = CONNECT and FILE_NAME (reads a file)".to_owned());
        }
    }
    None
}

/// PostgreSQL `CREATE OPERATOR|AGGREGATE|TYPE|CAST|TRANSFORM ...`: the options name functions
/// (`FUNCTION = f`, `SFUNC = f`, `INPUT = f`, `SUBTYPE_DIFF = f`) that the server calls with its own
/// rights, so a blocked function named there (`pg_read_file`, `dblink_exec`, ...) is as blocked as a
/// call to it.
fn pg_object_options_issue(sql: &str, options: &SqlLexOptions) -> Option<String> {
    use engine_driver_kit::sql::{tokens, SqlTokenKind};
    let scan = tokens(sql, options);
    for statement in scan.tokens.split(|token| token.kind == SqlTokenKind::Semicolon) {
        let word = |at: usize| {
            statement
                .get(at)
                .filter(|token| token.kind == SqlTokenKind::Word)
                .map(|token| sql[token.range.clone()].to_ascii_uppercase())
        };
        let object = if word(1).as_deref() == Some("OR") { 3 } else { 1 };
        if word(0).as_deref() != Some("CREATE")
            || !matches!(word(object).as_deref(), Some("OPERATOR" | "AGGREGATE" | "TYPE" | "CAST" | "TRANSFORM" | "ACCESS" | "TEXT"))
        {
            continue;
        }
        for at in 0..statement.len() {
            let equals = statement[at].kind == SqlTokenKind::Other && sql.as_bytes()[statement[at].range.start] == b'=';
            if !equals {
                continue;
            }
            // The name after `=`, qualified or not: its last part is the function.
            let mut last = at + 1;
            while statement.get(last + 1).is_some_and(|token| token.kind == SqlTokenKind::Other && sql.as_bytes()[token.range.start] == b'.')
                && statement.get(last + 2).is_some()
            {
                last += 2;
            }
            let Some(token) = statement.get(last) else { continue };
            let text = sql[token.range.clone()].trim_matches('"');
            if token.kind == SqlTokenKind::Quoted && !sql[token.range.clone()].starts_with('"') {
                continue;
            }
            if let Some(found) = blocked_function(&format!("{text}()"), ConnectionKind::PostgreSql, options) {
                return Some(found);
            }
        }
    }
    None
}

/// What a PostgreSQL routine body does that [`blocked_function`] cannot see by reading it as a
/// script: a file or program statement that does not start a statement of the text (in plpgsql it
/// follows `BEGIN`, `THEN`, `ELSE`, `LOOP`, a label), and dynamic SQL.
fn routine_body_issue(body: &str, plpgsql: bool, options: &SqlLexOptions) -> Option<String> {
    use engine_driver_kit::sql::{tokens, SqlTokenKind};
    let scan = tokens(body, options);
    for statement in scan.tokens.split(|token| token.kind == SqlTokenKind::Semicolon) {
        let word = |at: usize| {
            statement
                .get(at)
                .filter(|token| token.kind == SqlTokenKind::Word)
                .map(|token| body[token.range.clone()].to_ascii_uppercase())
        };
        for at in 0..statement.len() {
            match word(at).as_deref() {
                // Session state in a body is as refused as at the top level.
                Some("SET" | "RESET" | "DISCARD")
                    if at == 0 || matches!(word(at - 1).as_deref(), Some("BEGIN" | "THEN" | "ELSE" | "LOOP")) =>
                {
                    return Some("SET, RESET or DISCARD (it changes the session) in a routine body".to_owned());
                }
                // A routine made inside a routine: its body is not read here.
                Some("CREATE")
                    if at > 0
                        && matches!(
                            (word(at + 1).as_deref(), word(at + 2).as_deref(), word(at + 3).as_deref()),
                            (Some("FUNCTION" | "PROCEDURE"), _, _) | (Some("OR"), Some("REPLACE"), Some("FUNCTION" | "PROCEDURE"))
                        ) =>
                {
                    return Some("CREATE FUNCTION or PROCEDURE inside a routine body".to_owned());
                }
                // The same statements the script scan looks for, from this word on.
                // `LOAD` of a library, after `BEGIN`, `THEN`, `ELSE`, `LOOP`.
                Some("LOAD") if at > 0 && matches!(word(at - 1).as_deref(), Some("BEGIN" | "THEN" | "ELSE" | "LOOP")) => {
                    return Some("LOAD of a shared library".to_owned());
                }
                Some("COPY" | "CREATE" | "ALTER") if plpgsql && at > 0 => {
                    if let Some(found) = file_statement_of(body, ConnectionKind::PostgreSql, &statement[at..]) {
                        return Some(found);
                    }
                }
                // `EXECUTE FUNCTION f()` is the trigger syntax; any other `EXECUTE` runs text.
                Some("EXECUTE") if !matches!(word(at + 1).as_deref(), Some("FUNCTION" | "PROCEDURE")) => {
                    let literal = statement
                        .get(at + 1)
                        .filter(|next| next.kind == SqlTokenKind::Quoted)
                        .and_then(|next| string_body(&body[next.range.clone()]));
                    let ends = |at: usize| match statement.get(at) {
                        None => true,
                        Some(_) => matches!(word(at).as_deref(), Some("INTO" | "USING" | "STRICT")),
                    };
                    match literal {
                        // A string that is the whole command: it is a statement, judged as one.
                        Some(command) if ends(at + 2) => {
                            let judged = crate::classify::classify_sql(&command, ConnectionKind::PostgreSql, options);
                            if let Some(found) = judged.blocked_function {
                                return Some(found);
                            }
                            if let Some(clause) = judged.unsupported_clause {
                                return Some(format!("{clause} in dynamic SQL"));
                            }
                            if judged.session_state || judged.statements != 1 {
                                return Some("EXECUTE of a session statement or of more than one statement".to_owned());
                            }
                            if let Some(found) = routine_body_issue(&command, plpgsql, options) {
                                return Some(found);
                            }
                        }
                        _ => return Some("EXECUTE of dynamic SQL in a routine body".to_owned()),
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// The text inside a `'...'`, `E'...'` or `$tag$...$tag$` literal (`''` undoubled; in an `E` string
/// also `\\`, `\'`, `\n`, `\t` and `\r`); `None` for any other form (an `E` string with an octal,
/// hex or Unicode escape, whose text this check does not rebuild) or a literal that is not closed.
fn string_body(literal: &str) -> Option<String> {
    if let Some(rest) = literal.strip_prefix(['e', 'E']) {
        let inner = rest.strip_prefix('\'')?.strip_suffix('\'')?;
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.push(match chars.next()? {
                    '\\' => '\\',
                    '\'' => '\'',
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    _ => return None,
                }),
                '\'' => {
                    // A doubled quote is one quote; a lone one ended the string early.
                    if chars.next()? != '\'' {
                        return None;
                    }
                    out.push('\'');
                }
                c => out.push(c),
            }
        }
        return Some(out);
    }
    if let Some(rest) = literal.strip_prefix('\'') {
        return Some(rest.strip_suffix('\'')?.replace("''", "'"));
    }
    let tag_end = literal.strip_prefix('$')?.find('$')? + 2;
    let tag = &literal[..tag_end];
    literal.get(tag_end..)?.strip_suffix(tag).map(str::to_owned)
}

/// MySQL / MariaDB: words that are followed by `(` in a read without calling anything.
const MYSQL_KEYWORDS: &[&str] = &[
    "select", "from", "where", "and", "or", "xor", "not", "in", "exists", "on", "using", "join", "as", "over",
    "partition", "by", "order", "group", "having", "union", "intersect", "except", "all", "distinct", "any",
    "some", "between", "case", "when", "then", "else", "end", "like", "regexp", "rlike", "limit", "offset",
    "values", "with", "recursive", "is", "interval", "row", "match", "against", "escape", "filter", "within",
    "rows", "range", "table", "lateral", "for", "into", "set", "div", "returning",
];

/// MySQL / MariaDB: the built-in functions that only compute a value from their arguments (and the
/// session's own state): aggregate, window, control flow, cast, math, string, date and time, JSON.
/// A function that is not here may be a stored function or a UDF, which can write.
const MYSQL_BUILTINS: &[&str] = &[
    "count", "sum", "avg", "min", "max", "group_concat", "std", "stddev", "stddev_pop", "stddev_samp", "var_pop",
    "var_samp", "variance", "bit_and", "bit_or", "bit_xor", "json_arrayagg", "json_objectagg", "any_value",
    "row_number", "rank", "dense_rank", "percent_rank", "cume_dist", "ntile", "lag", "lead", "first_value",
    "last_value", "nth_value",
    "coalesce", "ifnull", "nullif", "if", "greatest", "least", "isnull", "cast", "convert",
    "abs", "ceil", "ceiling", "floor", "round", "truncate", "mod", "pow", "power", "sqrt", "exp", "ln", "log",
    "log2", "log10", "sign", "rand", "pi", "sin", "cos", "tan", "atan", "atan2", "asin", "acos", "cot",
    "degrees", "radians", "crc32", "conv", "bit_count",
    "length", "char_length", "character_length", "octet_length", "bit_length", "lower", "upper", "lcase",
    "ucase", "trim", "ltrim", "rtrim", "substr", "substring", "substring_index", "mid", "left", "right",
    "concat", "concat_ws", "replace", "repeat", "reverse", "lpad", "rpad", "locate", "instr", "position",
    "format", "hex", "unhex", "ascii", "char", "ord", "space", "strcmp", "field", "find_in_set", "elt", "quote",
    "md5", "sha1", "sha2", "to_base64", "from_base64", "regexp_like", "regexp_replace", "regexp_substr",
    "regexp_instr", "soundex",
    "now", "current_timestamp", "current_date", "current_time", "curdate", "curtime", "utc_timestamp",
    "utc_date", "utc_time", "localtime", "localtimestamp", "date", "time", "timestamp", "year", "month", "day",
    "dayofmonth", "dayofweek", "dayofyear", "hour", "minute", "second", "microsecond", "week", "weekday",
    "yearweek", "quarter", "monthname", "dayname", "date_format", "time_format", "date_add", "date_sub",
    "adddate", "subdate", "datediff", "timediff", "timestampdiff", "timestampadd", "extract", "str_to_date",
    "unix_timestamp", "from_unixtime", "last_day", "makedate", "maketime", "from_days", "to_days", "to_seconds",
    "sec_to_time", "time_to_sec", "convert_tz", "addtime", "subtime",
    "json_extract", "json_unquote", "json_object", "json_array", "json_length", "json_contains",
    "json_contains_path", "json_keys", "json_type", "json_value", "json_valid", "json_search", "json_depth",
    "json_pretty", "json_quote", "json_overlaps",
    "database", "schema", "version", "user", "current_user", "session_user", "system_user", "last_insert_id",
    "row_count", "found_rows", "connection_id", "uuid", "bin_to_uuid", "uuid_to_bin", "inet_aton", "inet_ntoa",
    "inet6_aton", "inet6_ntoa", "charset", "collation",
];

/// MySQL / MariaDB: the first function `sql` calls that is not a known built-in, as written (a
/// name with a schema in front, a quoted name and a stored function are all "not known"). Inside a
/// transaction such a call in a read can write, and the commit question would not list it.
pub fn calls_unknown_function(sql: &str, options: &SqlLexOptions) -> Option<String> {
    use engine_driver_kit::sql::{tokens, SqlTokenKind};
    let scan = tokens(sql, options);
    let list = &scan.tokens;
    for (at, token) in list.iter().enumerate() {
        if list.get(at + 1).map(|next| next.kind) != Some(SqlTokenKind::Open) {
            continue;
        }
        let text = &sql[token.range.clone()];
        let qualified = at > 0 && list[at - 1].kind == SqlTokenKind::Other && sql.as_bytes()[list[at - 1].range.start] == b'.';
        match token.kind {
            SqlTokenKind::Word if !qualified => {
                let lower = text.to_ascii_lowercase();
                if MYSQL_KEYWORDS.contains(&lower.as_str()) || MYSQL_BUILTINS.contains(&lower.as_str()) {
                    continue;
                }
            }
            SqlTokenKind::Word | SqlTokenKind::Quoted => {}
            _ => continue,
        }
        return Some(crate::sanitize::clean_name(text, crate::sanitize::MAX_NAME_CHARS));
    }
    None
}

/// A clause agents may not send (`SETTINGS` on ClickHouse), as written.
pub fn unsupported_clause(
    sql: &str,
    kind: ConnectionKind,
    options: &SqlLexOptions,
) -> Option<String> {
    if kind == ConnectionKind::Oracle {
        return oracle_alternative_quote(sql, options);
    }
    if kind != ConnectionKind::ClickHouse {
        return None;
    }
    let tokens = tokens(sql, options);
    tokens.windows(3).find_map(|window| match window {
        [Token::Word(clause), Token::Word(_) | Token::Ident { .. }, Token::Equals]
            if clause.eq_ignore_ascii_case(CLICKHOUSE_CLAUSE) =>
        {
            Some(CLICKHOUSE_CLAUSE.to_owned())
        }
        _ => None,
    })
}

/// Oracle `q'[...]'` (alternative quoting) ends at its own delimiter, not at the next `'`: the lexer
/// does not read it, so text after one could be hidden from, or shown wrongly to, every check. Found
/// as the word `q` or `nq` with a string right after it, no space between (a `q'` inside a string or
/// a comment is inert there, and a string that is just `'Q'` is not one).
fn oracle_alternative_quote(sql: &str, options: &SqlLexOptions) -> Option<String> {
    use engine_driver_kit::sql::{tokens, SqlTokenKind};
    let scan = tokens(sql, options);
    scan.tokens.windows(2).find_map(|pair| {
        let [word, string] = pair else { return None };
        let prefix = &sql[word.range.clone()];
        let adjacent = word.kind == SqlTokenKind::Word
            && string.kind == SqlTokenKind::Quoted
            && word.range.end == string.range.start
            && sql[string.range.clone()].starts_with('\'');
        (adjacent && (prefix.eq_ignore_ascii_case("q") || prefix.eq_ignore_ascii_case("nq")))
            .then(|| "q'...' alternative quoting (write the string with doubled quotes)".to_owned())
    })
}

fn word_at(tokens: &[Token], index: usize) -> Option<String> {
    match tokens.get(index) {
        Some(Token::Word(word)) => Some(word.to_ascii_uppercase()),
        _ => None,
    }
}

/// The token at `index` is the first of its statement.
fn starts_statement(tokens: &[Token], index: usize) -> bool {
    index == 0 || tokens[index - 1] == Token::Semicolon
}

/// `name (` where `name` is declared, not called: a table in `INSERT INTO t (`,
/// `CREATE TABLE t (`, a view, or an alias `AS t (`.
fn declares_name(tokens: &[Token], index: usize) -> bool {
    // Walk back over a qualified name `a . b . name`.
    let mut start = index;
    while start >= 2
        && tokens[start - 1] == Token::Dot
        && matches!(tokens[start - 2], Token::Word(_) | Token::Ident { .. })
    {
        start -= 2;
    }
    let Some(Token::Word(before)) = start.checked_sub(1).and_then(|i| tokens.get(i)) else {
        return false;
    };
    ["TABLE", "INTO", "AS", "VIEW"]
        .iter()
        .any(|keyword| before.eq_ignore_ascii_case(keyword))
}

/// The first word of the first statement, upper-cased (empty if none).
pub fn first_word(sql: &str, options: &SqlLexOptions) -> String {
    tokens(sql, options)
        .into_iter()
        .find_map(|token| match token {
            Token::Word(word) => Some(word.to_ascii_uppercase()),
            Token::Open | Token::Other | Token::At | Token::Equals | Token::Ident { .. } | Token::Dot => None,
            Token::Semicolon => None,
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConnectionKind::*;

    fn options(kind: ConnectionKind) -> SqlLexOptions {
        kind.lex_options().unwrap_or(SqlLexOptions::postgres())
    }

    fn hit(kind: ConnectionKind, sql: &str) -> Option<String> {
        blocked_function(sql, kind, &options(kind))
    }

    #[test]
    fn sqlite_attach_and_vacuum_into_and_postgres_copy_to_a_file_are_blocked_at_every_level() {
        for (kind, sql, name) in [
            (Sqlite, "ATTACH DATABASE '/tmp/x.db' AS x", "ATTACH DATABASE"),
            (Sqlite, "attach '/tmp/x.db' as x", "ATTACH DATABASE"),
            (Sqlite, "SELECT 1; /* c */ ATTACH DATABASE ':memory:' AS m", "ATTACH DATABASE"),
            (Sqlite, "VACUUM INTO '/tmp/copy.db'", "VACUUM INTO"),
            (Sqlite, "VACUUM main INTO '/tmp/copy.db'", "VACUUM INTO"),
            (PostgreSql, "COPY t TO '/tmp/out.csv'", "COPY TO a file or program"),
            (PostgreSql, "COPY t (a, b) FROM '/tmp/in.csv' CSV", "COPY FROM a file or program"),
            (PostgreSql, "COPY (SELECT * FROM t) TO '/tmp/out.csv'", "COPY TO a file or program"),
            (PostgreSql, "COPY t TO PROGRAM 'curl http://example.test'", "COPY TO a file or program"),
            (PostgreSql, "copy t from program 'id'", "COPY FROM a file or program"),
            (PostgreSql, "COPY t (stdout) TO '/tmp/x'", "COPY TO a file or program"),
            (PostgreSql, "SELECT 1; COPY t TO '/tmp/x'", "COPY TO a file or program"),
        ] {
            assert_eq!(hit(kind, sql).as_deref(), Some(name), "{sql}");
        }
        // Not files: the connection's own streams, plain VACUUM, a string or a name that says COPY.
        for (kind, sql) in [
            (PostgreSql, "COPY t TO STDOUT"),
            (PostgreSql, "COPY (SELECT * FROM t) TO STDOUT WITH (FORMAT csv)"),
            (PostgreSql, "COPY t (a, b) FROM STDIN"),
            (PostgreSql, "SELECT 'COPY t TO ''/tmp/x'''"),
            (PostgreSql, "SELECT 1 /* COPY t TO '/tmp/x' */"),
            (PostgreSql, "SELECT * FROM \"copy\""),
            (Sqlite, "VACUUM"),
            (Sqlite, "SELECT 'ATTACH DATABASE x' AS a"),
            (Sqlite, "SELECT * FROM attach_log"),
            (Sqlite, "DETACH DATABASE x"),
        ] {
            assert_eq!(hit(kind, sql), None, "{sql}");
        }
        // The same words mean nothing on the other engines (MySQL has no COPY or ATTACH).
        assert_eq!(hit(MySql, "ATTACH DATABASE x"), None);
    }

    #[test]
    fn postgres_file_fdw_is_blocked_like_copy_to_a_file_or_program() {
        for (sql, name) in [
            ("CREATE EXTENSION file_fdw", "CREATE EXTENSION file_fdw"),
            ("create extension if not exists \"FILE_FDW\" schema public", "CREATE EXTENSION file_fdw"),
            ("CREATE SERVER s FOREIGN DATA WRAPPER file_fdw", "CREATE SERVER on file_fdw"),
            ("SELECT 1; CREATE SERVER IF NOT EXISTS s FOREIGN DATA WRAPPER public.file_fdw OPTIONS (a 'b')", "CREATE SERVER on file_fdw"),
            ("CREATE FOREIGN DATA WRAPPER w HANDLER file_fdw_handler", "CREATE FOREIGN DATA WRAPPER on file_fdw"),
            (
                "CREATE FOREIGN TABLE t (a text) SERVER s OPTIONS (filename '/etc/passwd', format 'text')",
                "CREATE FOREIGN TABLE with a file or program option",
            ),
            (
                "CREATE FOREIGN TABLE t (a text) SERVER s OPTIONS (program 'id')",
                "CREATE FOREIGN TABLE with a file or program option",
            ),
            (
                "create foreign table if not exists t (a text) server s options (format 'csv', \"Program\" 'curl x')",
                "CREATE FOREIGN TABLE with a file or program option",
            ),
            (
                "ALTER FOREIGN TABLE t OPTIONS (ADD filename '/etc/passwd')",
                "ALTER FOREIGN TABLE with a file or program option",
            ),
        ] {
            assert_eq!(hit(PostgreSql, sql).as_deref(), Some(name), "{sql}");
        }
        // Foreign tables of other wrappers, a column or a string that says filename, other statements.
        for sql in [
            "CREATE FOREIGN TABLE t (filename text, program text) SERVER s OPTIONS (schema_name 'public', table_name 'x')",
            "CREATE FOREIGN TABLE t (a text) SERVER s OPTIONS (table_name 'filename', k 'program')",
            "ALTER FOREIGN TABLE t OPTIONS (SET table_name 'y')",
            "CREATE SERVER s FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'db.example.test')",
            "CREATE EXTENSION postgres_fdw",
            "SELECT 'CREATE EXTENSION file_fdw'",
            "SELECT * FROM file_fdw_log",
            "CREATE TABLE t (filename text, program text)",
        ] {
            assert_eq!(hit(PostgreSql, sql), None, "{sql}");
        }
        // Another engine has no file_fdw.
        assert_eq!(hit(MySql, "CREATE EXTENSION file_fdw"), None);
        // Inside a function body, as for COPY.
        for sql in [
            "CREATE FUNCTION f() RETURNS void AS $$ CREATE EXTENSION file_fdw $$ LANGUAGE sql",
            "CREATE FUNCTION f() RETURNS void AS 'CREATE FOREIGN TABLE t (a text) SERVER s OPTIONS (program ''id'')' LANGUAGE sql",
            "CREATE FUNCTION f() RETURNS void AS $$ SELECT 1; CREATE SERVER s FOREIGN DATA WRAPPER file_fdw $$ LANGUAGE sql",
        ] {
            let found = hit(PostgreSql, sql).unwrap_or_default();
            assert!(found.contains("file_fdw") || found.contains("file or program"), "{sql}: {found}");
        }
    }

    /// The `updated_at` trigger migration: a column, its trigger function and the trigger.
    pub(crate) const UPDATED_AT_MIGRATION: &str = "ALTER TABLE items ADD COLUMN updated_at timestamptz NOT NULL DEFAULT now();\n\
CREATE OR REPLACE FUNCTION set_updated_at() RETURNS trigger LANGUAGE plpgsql AS $$\n\
BEGIN\n  NEW.updated_at = now();\n  RETURN NEW;\nEND\n$$;\n\
CREATE TRIGGER items_set_updated_at BEFORE UPDATE ON items FOR EACH ROW EXECUTE FUNCTION set_updated_at();";

    #[test]
    fn a_routine_body_cannot_hide_a_file_or_program_statement_or_a_blocked_function() {
        // A language that is not sql or plpgsql: its body is code that is not read here.
        for sql in [
            "CREATE FUNCTION f() RETURNS void LANGUAGE 'plpython3u' AS $$ import os $$",
            "CREATE FUNCTION f() RETURNS void AS $$ import os $$ LANGUAGE plpython3u",
            "CREATE FUNCTION f() RETURNS void AS $$ my $x = 1 $$ LANGUAGE plperlu",
            "CREATE FUNCTION f() RETURNS void AS 'x', 'y' LANGUAGE C",
            "CREATE FUNCTION f() RETURNS void AS 'x' LANGUAGE internal",
            "CREATE FUNCTION f() RETURNS void LANGUAGE E'sql' AS $$ SELECT 1 $$",
            "SELECT 1; CREATE FUNCTION f() RETURNS void AS $$ SELECT 1 $$ LANGUAGE plperl",
            "CREATE PROCEDURE p() LANGUAGE plv8 AS $$ 1 $$",
        ] {
            let found = hit(PostgreSql, sql).unwrap_or_default();
            assert!(found.contains("language other than sql or plpgsql"), "{sql}: {found}");
        }
        // A plpgsql body is read: a file or program statement is found after BEGIN, THEN and the like.
        for sql in [
            "CREATE FUNCTION f() RETURNS void AS $$ BEGIN COPY t TO PROGRAM 'id'; END $$ LANGUAGE plpgsql",
            "create or replace function f() returns void as 'begin copy t to program ''id''; end;' language plpgsql",
            "CREATE PROCEDURE p() LANGUAGE plpgsql AS $body$ BEGIN COPY t FROM PROGRAM 'id'; END $body$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN IF true THEN COPY t TO '/tmp/x'; END IF; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS E'BEGIN COPY t TO PROGRAM \\'id\\'; END'",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN CREATE EXTENSION file_fdw; END $$",
        ] {
            let found = hit(PostgreSql, sql).unwrap_or_default();
            assert!(found.contains("file or program") || found.contains("file_fdw"), "{sql}: {found}");
        }
        for (sql, name) in [
            ("CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_read_file('/etc/passwd'); END $$", "pg_read_file"),
            ("CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN PERFORM lo_import('/etc/passwd'); END $$", "lo_import"),
            ("CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN PERFORM dblink_exec('x', 'y'); END $$", "dblink_exec"),
        ] {
            assert_eq!(hit(PostgreSql, sql).as_deref(), Some(name), "{sql}");
        }
        // Dynamic SQL cannot be read: refused, unless it is one plain string, which is scanned.
        for sql in [
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE format('DROP TABLE %I', 't'); END $$",
            "CREATE FUNCTION f(q text) RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE q; END $$",
            "CREATE FUNCTION f(q text) RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'SELECT ' || q; END $$",
        ] {
            assert_eq!(hit(PostgreSql, sql).as_deref(), Some("EXECUTE of dynamic SQL in a routine body"), "{sql}");
        }
        assert_eq!(
            hit(PostgreSql, "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'COPY t TO PROGRAM ''id'''; END $$").as_deref(),
            Some("COPY TO a file or program")
        );
        assert_eq!(
            hit(PostgreSql, "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'SELECT 1' INTO x; END $$"),
            None
        );
        // An sql body is scanned like the text outside a function: a file or program statement, a blocked call.
        for (sql, name) in [
            ("CREATE FUNCTION f() RETURNS void AS $$ COPY t TO PROGRAM 'id' $$ LANGUAGE sql", "COPY TO a file or program"),
            ("CREATE FUNCTION f() RETURNS void AS 'SELECT 1; COPY t FROM ''/etc/passwd''' LANGUAGE SQL", "COPY FROM a file or program"),
            ("CREATE FUNCTION f() RETURNS text AS $$ SELECT pg_read_file('/etc/passwd') $$ LANGUAGE sql", "pg_read_file"),
            (
                "CREATE FUNCTION f() RETURNS void AS $a$ CREATE FUNCTION g() RETURNS void AS $b$ COPY t TO PROGRAM 'id' $b$ LANGUAGE sql $a$ LANGUAGE sql",
                "COPY TO a file or program",
            ),
        ] {
            assert_eq!(hit(PostgreSql, sql).as_deref(), Some(name), "{sql}");
        }
        // Plain sql functions, and the same words as names, strings or comments, are fine.
        for sql in [
            UPDATED_AT_MIGRATION,
            "CREATE FUNCTION f() RETURNS trigger AS $$ BEGIN INSERT INTO log(a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = 2; RETURN NEW; END $$ LANGUAGE plpgsql",
            "CREATE FUNCTION f() RETURNS trigger AS E'BEGIN NEW.a = ''x''; RETURN NEW; END' LANGUAGE plpgsql",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN COPY t TO STDOUT; END $$",
            "CREATE FUNCTION f(a int) RETURNS int AS $$ SELECT a + 1 $$ LANGUAGE sql",
            "CREATE OR REPLACE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT a + 1'",
            "CREATE FUNCTION f(language text) RETURNS text AS $$ SELECT language $$ LANGUAGE 'sql' IMMUTABLE",
            "CREATE FUNCTION f() RETURNS text AS $$ SELECT 'COPY t TO PROGRAM ''id''' $$ LANGUAGE sql",
            "CREATE TABLE language (a int)",
            "SELECT 'CREATE FUNCTION f() LANGUAGE plpgsql'",
        ] {
            assert_eq!(hit(PostgreSql, sql), None, "{sql}");
        }
    }

    #[test]
    fn a_mysql_routine_body_cannot_run_dynamic_sql() {
        for kind in [MySql, MariaDb] {
            for sql in [
                "CREATE PROCEDURE p() BEGIN PREPARE s FROM 'SELECT 1'; EXECUTE s; END",
                "CREATE DEFINER = 'u'@'h' PROCEDURE p(q text) BEGIN SET @q = q; PREPARE s FROM @q; END",
                "ALTER TABLE t ADD c int; CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW BEGIN EXECUTE s; END",
            ] {
                assert_eq!(
                    hit(kind, sql).as_deref(),
                    Some("PREPARE or EXECUTE of dynamic SQL in a routine body"),
                    "{kind:?} {sql}"
                );
            }
            // The same words outside a routine are not this check's (they are refused as statements).
            assert_eq!(hit(kind, "PREPARE s FROM 'SELECT 1'"), None);
            assert_eq!(hit(kind, UPDATED_AT_TRIGGER), None, "{kind:?}");
        }
    }

    /// A MySQL trigger with a body.
    pub(crate) const UPDATED_AT_TRIGGER: &str =
        "CREATE TRIGGER items_set_updated_at BEFORE UPDATE ON items FOR EACH ROW BEGIN SET NEW.updated_at = NOW(); END";

    #[test]
    fn a_mysql_routine_body_is_scanned_like_any_statement() {
        for kind in [MySql, MariaDb] {
            for (sql, name) in [
                ("CREATE PROCEDURE p() BEGIN SELECT * FROM t INTO OUTFILE '/tmp/x'; END", "INTO OUTFILE"),
                ("CREATE PROCEDURE p() BEGIN SELECT 1 INTO DUMPFILE '/tmp/x'; END", "INTO DUMPFILE"),
                ("CREATE PROCEDURE p() BEGIN SELECT 1; LOAD DATA INFILE '/etc/passwd' INTO TABLE t; END", "LOAD DATA"),
                ("CREATE FUNCTION f() RETURNS int BEGIN RETURN load_file('/etc/passwd'); END", "load_file"),
            ] {
                assert_eq!(hit(kind, sql).as_deref(), Some(name), "{kind:?} {sql}");
            }
            assert_eq!(hit(kind, "CREATE PROCEDURE p() BEGIN SELECT 'INTO OUTFILE x'; END"), None);
        }
    }

    #[test]
    fn globs() {
        assert!(glob_matches("dblink*", "DBLINK_exec"));
        assert!(!glob_matches(
            "pg_advisory_*lock*",
            "pg_try_advisory_xact_lock"
        ));
        assert!(glob_matches(
            "pg_try_advisory_*",
            "pg_try_advisory_xact_lock"
        ));
        assert!(glob_matches(
            "pg_advisory_*lock*",
            "pg_advisory_xact_lock_shared"
        ));
        assert!(glob_matches("pg_advisory_*lock*", "pg_advisory_lock"));
        assert!(glob_matches("url", "URL"));
        assert!(!glob_matches("url", "urls"));
    }

    #[test]
    fn every_listed_function_is_refused_in_every_position() {
        let samples: &[(ConnectionKind, &[&str])] = &[
            (
                ClickHouse,
                &[
                    "url",
                    "urlCluster",
                    "file",
                    "fileCluster",
                    "remote",
                    "remoteSecure",
                    "cluster",
                    "clusterAllReplicas",
                    "s3",
                    "s3Cluster",
                    "gcs",
                    "azureBlobStorage",
                    "hdfs",
                    "hdfsCluster",
                    "mysql",
                    "postgresql",
                    "mongodb",
                    "redis",
                    "sqlite",
                    "odbc",
                    "jdbc",
                    "executable",
                    "input",
                    "deltaLake",
                    "iceberg",
                    "hudi",
                ],
            ),
            (
                PostgreSql,
                &[
                    "pg_read_file",
                    "pg_read_binary_file",
                    "pg_ls_dir",
                    "pg_ls_logdir",
                    "pg_ls_waldir",
                    "pg_stat_file",
                    "lo_import",
                    "lo_export",
                    "dblink",
                    "dblink_exec",
                    "dblink_connect_u",
                    "query_to_xml",
                    "query_to_xml_and_xmlschema",
                    "cursor_to_xml",
                    "pg_terminate_backend",
                    "pg_cancel_backend",
                    "pg_reload_conf",
                    "pg_rotate_logfile",
                    "set_config",
                    "nextval",
                    "setval",
                    "pg_advisory_lock",
                    "pg_advisory_xact_lock",
                    "pg_advisory_unlock_all",
                    "pg_try_advisory_lock",
                    "pg_try_advisory_xact_lock_shared",
                    "pg_logical_emit_message",
                    "pg_create_restore_point",
                    "pg_create_logical_replication_slot",
                    "pg_drop_replication_slot",
                    "pg_replication_origin_create",
                    "pg_notify",
                ],
            ),
            (
                MySql,
                &[
                    "load_file",
                    "sys_exec",
                    "sys_eval",
                    "get_lock",
                    "release_lock",
                    "benchmark",
                ],
            ),
            (
                MariaDb,
                &[
                    "load_file",
                    "sys_exec",
                    "sys_eval",
                    "get_lock",
                    "release_lock",
                    "benchmark",
                ],
            ),
            (
                Sqlite,
                &[
                    "load_extension",
                    "readfile",
                    "writefile",
                    "edit",
                    "fts3_tokenizer",
                ],
            ),
        ];
        for (kind, names) in samples {
            for name in *names {
                let shapes = [
                    format!("SELECT {name}('x')"),
                    format!("SELECT * FROM {name}('x')"),
                    format!("SELECT * FROM t JOIN {name}('x') AS j ON true"),
                    format!("WITH c AS (SELECT {name}('x')) SELECT * FROM c"),
                    format!("SELECT * FROM (SELECT {name}('x')) s"),
                    format!("SELECT 1 WHERE EXISTS (SELECT 1 FROM {name} ('x'))"),
                    format!("SELECT {}('x')", name.to_ascii_uppercase()),
                    format!("SELECT {}('x')", name.to_ascii_lowercase()),
                    format!("SELECT {name} /* c */ ('x')"),
                    format!("SELECT {name}\n('x')"),
                    format!("SELECT main.{name}('x')"),
                    format!("SELECT pg_catalog.public.{name}('x')"),
                ];
                for sql in shapes {
                    let found = hit(*kind, &sql);
                    assert!(found.is_some(), "{kind:?}: {sql}");
                }
                if matches!(kind, PostgreSql | Sqlite | ClickHouse) {
                    assert!(
                        hit(*kind, &format!("SELECT \"{name}\"('x')")).is_some(),
                        "{kind:?} {name} double quotes"
                    );
                }
                if matches!(kind, MySql | MariaDb | Sqlite | ClickHouse) {
                    assert!(
                        hit(*kind, &format!("SELECT `{name}`('x')")).is_some(),
                        "{kind:?} {name} backticks"
                    );
                }
            }
        }
    }

    #[test]
    fn quoted_and_qualified_forms_are_refused() {
        assert!(hit(PostgreSql, "SELECT \"pg_read_file\"('/etc/passwd')").is_some());
        assert!(hit(
            PostgreSql,
            "SELECT pg_catalog.\"pg_read_file\"('/etc/passwd')"
        )
        .is_some());
        assert!(hit(
            PostgreSql,
            "SELECT \"pg_catalog\".pg_read_file('/etc/passwd')"
        )
        .is_some());
        assert!(hit(PostgreSql, "SELECT U&\"pg\\005fread_file\"('/etc/passwd')").is_some());
        assert!(hit(Sqlite, "SELECT [load_extension]('x')").is_some());
        assert!(hit(Sqlite, "SELECT \"load_extension\"('x')").is_some());
        assert!(hit(
            ClickHouse,
            "SELECT * FROM `url`('http://169.254.169.254/latest')"
        )
        .is_some());
        assert!(hit(
            ClickHouse,
            "SELECT * FROM system.numbers WHERE x IN (SELECT * FROM url('http://a', CSV))"
        )
        .is_some());
        assert!(hit(MySql, "SELECT /*!50000 load_file('/etc/passwd') */").is_some());
        assert!(hit(MariaDb, "SELECT /*M!100000 load_file('/etc/passwd') */").is_some());
    }

    #[test]
    fn clauses_are_refused() {
        assert_eq!(
            hit(MySql, "SELECT 1 INTO OUTFILE '/tmp/x'").as_deref(),
            Some("INTO OUTFILE")
        );
        assert_eq!(
            hit(MariaDb, "SELECT 1 INTO DUMPFILE '/tmp/x'").as_deref(),
            Some("INTO DUMPFILE")
        );
        assert_eq!(
            hit(ClickHouse, "SELECT 1 INTO OUTFILE 'x'").as_deref(),
            Some("INTO OUTFILE")
        );
        assert_eq!(
            hit(ClickHouse, "INSERT INTO t FROM INFILE 'x'").as_deref(),
            Some("FROM INFILE")
        );
        assert_eq!(
            hit(MySql, "LOAD DATA INFILE '/etc/passwd' INTO TABLE t").as_deref(),
            Some("LOAD DATA")
        );
        assert_eq!(
            hit(MySql, "LOAD DATA LOCAL INFILE 'x' INTO TABLE t").as_deref(),
            Some("LOAD DATA")
        );
        assert_eq!(
            hit(MySql, "load  data local infile 'x' into table t").as_deref(),
            Some("LOAD DATA")
        );
        assert_eq!(hit(MySql, "HANDLER t OPEN").as_deref(), Some("HANDLER"));
        assert_eq!(
            hit(MariaDb, "HANDLER t READ FIRST").as_deref(),
            Some("HANDLER")
        );
        // `handler` as a column or table name is fine.
        assert_eq!(hit(MySql, "SELECT handler FROM t"), None);
        assert_eq!(hit(MySql, "SELECT 1 FROM handler"), None);
        assert_eq!(
            hit(PostgreSql, "SELECT 1 INTO OUTFILE"),
            None,
            "PostgreSQL has no OUTFILE clause"
        );
    }

    #[test]
    fn strings_comments_and_dollar_quotes_never_hide_or_fake_a_call() {
        assert_eq!(hit(PostgreSql, "SELECT 'pg_read_file(''x'')'"), None);
        assert_eq!(hit(PostgreSql, "SELECT 1 -- pg_read_file('x')"), None);
        assert_eq!(hit(PostgreSql, "SELECT 1 /* pg_read_file('x') */"), None);
        assert_eq!(
            hit(
                PostgreSql,
                "SELECT 1 /* a /* nested */ pg_read_file('x') */"
            ),
            None
        );
        assert_eq!(hit(PostgreSql, "SELECT $$ pg_read_file('x') $$"), None);
        assert_eq!(hit(PostgreSql, "SELECT $t$ pg_read_file('x') $t$"), None);
        assert_eq!(
            hit(PostgreSql, "SELECT E'\\'' , pg_read_file('x')").as_deref(),
            Some("pg_read_file")
        );
        assert_eq!(
            hit(PostgreSql, "SELECT E'\\' pg_read_file(' ").as_deref(),
            None
        );
        assert_eq!(
            hit(PostgreSql, "SELECT '' || pg_read_file('x')").as_deref(),
            Some("pg_read_file")
        );
        assert_eq!(hit(MySql, "SELECT 'a\\' load_file(' , 1"), None);
        assert_eq!(hit(MySql, "SELECT 1 # load_file('x')"), None);
        assert_eq!(hit(MySql, "SELECT 1 -- load_file('x')"), None);
        assert_eq!(
            hit(MySql, "SELECT 1--load_file('x')").as_deref(),
            Some("load_file")
        );
        assert_eq!(hit(Sqlite, "SELECT 'load_extension(1)'"), None);
        assert_eq!(hit(ClickHouse, "SELECT 'url(x)', \"url(x)\""), None);
        // A comment between the name and the parenthesis does not hide the call,
        // and a quote after a comment starts a string again.
        assert_eq!(
            hit(PostgreSql, "SELECT pg_read_file/**/('x')").as_deref(),
            Some("pg_read_file")
        );
        assert_eq!(
            hit(PostgreSql, "SELECT 'a' /* ' */ , pg_read_file('x')").as_deref(),
            Some("pg_read_file")
        );
    }

    #[test]
    fn names_that_are_not_calls_are_not_refused() {
        for (kind, sql) in [
            (ClickHouse, "SELECT url, file FROM t"),
            (ClickHouse, "SELECT file FROM t WHERE url = 'x'"),
            (ClickHouse, "SELECT * FROM url"),
            (ClickHouse, "SELECT * FROM s3 AS file"),
            (PostgreSql, "SELECT nextval FROM t"),
            (PostgreSql, "SELECT * FROM dblink"),
            (PostgreSql, "SELECT set_config FROM t"),
            (PostgreSql, "INSERT INTO file (a, b) VALUES (1, 2)"),
            (PostgreSql, "CREATE TABLE url (a int)"),
            (PostgreSql, "SELECT * FROM t AS file (a, b)"),
            (
                PostgreSql,
                "SELECT pg_size_pretty(1), pg_sleep(0), now(), length('x')",
            ),
            (MySql, "SELECT sleep(1), now(), concat('a', 'b')"),
            (MySql, "SELECT benchmark FROM t"),
            (Sqlite, "SELECT edit FROM t WHERE readfile = 1"),
            (Sqlite, "SELECT length(x), lower(y) FROM t"),
        ] {
            assert_eq!(hit(kind, sql), None, "{kind:?}: {sql}");
        }
        // A table function in another dialect's list is not that dialect's concern.
        assert_eq!(hit(PostgreSql, "SELECT * FROM url('x')"), None);
        assert_eq!(hit(Redis, "GET url(x)"), None);
    }

    #[test]
    fn the_function_is_named_in_the_result() {
        assert_eq!(
            hit(PostgreSql, "SELECT PG_READ_FILE('x')").as_deref(),
            Some("PG_READ_FILE")
        );
        assert_eq!(
            hit(ClickHouse, "SELECT * FROM s3Cluster('a')").as_deref(),
            Some("s3Cluster")
        );
    }

    /// DuckDB's tokenizer reads a vertical tab as white space: two words, not a word, a symbol and a word.
    #[test]
    fn a_vertical_tab_is_white_space_in_duckdb_mode_only() {
        let duck = options(DuckDb);
        assert_eq!(tokens("a\x0bb", &duck).len(), 2);
        assert_eq!(tokens("read_text\x0b('x')", &duck)[..2], [Token::Word("read_text".into()), Token::Open]);
        assert_eq!(tokens("a\x0bb", &options(PostgreSql)).len(), 3);
    }

    #[test]
    fn first_words() {
        let pg = options(PostgreSql);
        assert_eq!(first_word("  /* x */ -- y\n set role admin", &pg), "SET");
        assert_eq!(first_word("(select 1)", &pg), "SELECT");
        assert_eq!(first_word("", &pg), "");
    }

    #[test]
    fn family_globs_and_added_names_are_refused() {
        let cases: &[(ConnectionKind, &[&str])] = &[
            (
                ClickHouse,
                &[
                    "iceberg",
                    "icebergS3",
                    "icebergS3Cluster",
                    "icebergHDFS",
                    "icebergAzure",
                    "deltaLake",
                    "deltaLakeCluster",
                    "deltaLakeS3",
                    "hudi",
                    "hudiCluster",
                    "azureBlobStorage",
                    "azureBlobStorageCluster",
                    "s3",
                    "s3Cluster",
                    "gcs",
                    "hdfs",
                    "hdfsCluster",
                    "remote",
                    "remoteSecure",
                    "cluster",
                    "clusterAllReplicas",
                    "hive",
                    "dictGet",
                    "dictGetOrDefault",
                    "dictGetString",
                    "dictGetUInt64",
                    "mergeTreeIndex",
                    "mysql",
                    "postgresql",
                    "mongodb",
                    "redis",
                    "sqlite",
                    "odbc",
                    "jdbc",
                    "executable",
                    "input",
                    "ytsaurus",
                    "nats",
                    "rabbitmq",
                    "kafka",
                    "url",
                    "urlCluster",
                    "file",
                    "fileCluster",
                ],
            ),
            (
                PostgreSql,
                &[
                    "pg_file_write",
                    "pg_file_unlink",
                    "pg_file_rename",
                    "pg_file_sync",
                    "pg_logdir_ls",
                    "pg_promote",
                    "pg_switch_wal",
                    "pg_stat_reset",
                    "pg_stat_reset_shared",
                    "pg_stat_reset_single_table_counters",
                    "pg_stat_reset_slru",
                    "pg_ls_tmpdir",
                    "pg_ls_archive_statusdir",
                    "pg_current_logfile",
                    "lo_from_bytea",
                    "lo_put",
                    "lo_unlink",
                    "lo_create",
                    "lo_creat",
                ],
            ),
        ];
        for (kind, names) in cases {
            for name in *names {
                for sql in [
                    format!("SELECT {name}('x')"),
                    format!("SELECT * FROM {name}('x')"),
                    format!("SELECT {}('x')", name.to_ascii_uppercase()),
                ] {
                    assert!(hit(*kind, &sql).is_some(), "{kind:?}: {sql}");
                }
            }
        }
    }

    #[test]
    fn harmless_built_ins_next_to_the_globs_are_not_refused() {
        for sql in [
            // `file*` / `url*` would catch these; the list uses exact names instead.
            "SELECT filesystemAvailable(), filesystemCapacity(), filesystemUnreserved()",
            "SELECT URLHash('http://a/b'), URLHierarchy('http://a/b'), URLPathHierarchy('/a/b')",
            "SELECT domain('http://a/b'), cutURLParameter('http://a/?x=1', 'x'), path('http://a/b')",
            "SELECT fileSize, urls FROM t",
            "SELECT dictionaries FROM system.dictionaries",
            "SELECT toString(1), now(), count(), sum(x), hex(x), dictHas('d', 1), dictIsIn('d', 1, 2)",
            "SELECT inputs, remotes, clusters FROM t",
        ] {
            assert_eq!(hit(ClickHouse, sql), None, "{sql}");
        }
        assert_eq!(hit(PostgreSql, "SELECT pg_file_settings FROM t"), None);
        assert_eq!(
            hit(PostgreSql, "SELECT pg_size_pretty(1), pg_current_wal_lsn(), pg_stat_get_numscans(1), lo_get(1), pg_relation_size('t')"),
            None
        );
        assert_eq!(
            hit(
                PostgreSql,
                "SELECT pg_is_in_recovery(), pg_postmaster_start_time(), current_setting('x')"
            ),
            None
        );
    }

    #[test]
    fn trino_refuses_every_table_function_but_the_read_only_built_ins() {
        for sql in [
            "SELECT * FROM TABLE(sqlserver.system.procedure(query => 'EXECUTE dbo.purge'))",
            "SELECT * FROM TABLE(hive.system.unload(input => TABLE(t), location => 's3://b/p', format => 'ORC'))",
            "SELECT * FROM TABLE(pg.system.query(query => 'DELETE FROM t'))",
            "SELECT * FROM TABLE(es.system.raw_query(schema => 's', index => 'i', query => '{}'))",
            "SELECT * FROM TABLE(sqlserver.system.\"PROCEDURE\"(query => 'x'))",
            "SELECT * FROM TABLE(\"sqlserver\".\"system\".\"Procedure\"(query => 'x'))",
            "select * from table(PG.SYSTEM.QUERY(query => 'x'))",
            "SELECT * FROM TABLE /* a */ ( /* b */ pg /* c */ . -- d\n system . /* e */ query /* f */ (query => 'x'))",
            "SELECT * FROM TABLE(hive . system . unload (input => TABLE(t)))",
            "SELECT * FROM TABLE(some_future_function(a => 1))",
            "SELECT * FROM TABLE(query(query => 'x'))",
            "SELECT * FROM (SELECT 1) JOIN TABLE(pg.system.query(query => 'x')) ON true",
            "SELECT * FROM TABLE(sequence(start => 1, stop => 3)), TABLE(pg.system.query(query => 'x'))",
            "SELECT * FROM TABLE(exclude_columns(TABLE(t), descriptor(a))) UNION ALL SELECT * FROM TABLE(pg.system.query(query => 'x'))",
        ] {
            assert!(hit(Trino, sql).is_some(), "{sql}");
        }
        assert_eq!(hit(Trino, "SELECT * FROM TABLE(pg.system.\"Query\"(query => 'x'))").as_deref(), Some("Query"));
        for sql in [
            "SELECT * FROM TABLE(exclude_columns(input => TABLE(t), columns => DESCRIPTOR(a)))",
            "SELECT * FROM TABLE(system.builtin.EXCLUDE_COLUMNS(TABLE(t), DESCRIPTOR(a)))",
            "SELECT * FROM TABLE(sequence(start => 1, stop => 5))",
            "SELECT * FROM TABLE(iceberg.system.table_changes(schema_name => 's', table_name => 't'))",
            "SELECT * FROM TABLE(\"iceberg\".\"system\".\"table_changes\"(schema_name => 's', table_name => 't'))",
            "SELECT * FROM TABLE(t)",
            "SELECT * FROM TABLE(iceberg.s.t)",
            "SELECT 'TABLE(pg.system.query(x))' /* TABLE(pg.system.query(x)) */, query(1) FROM t",
            "SELECT query FROM t WHERE execute(1) > 0",
        ] {
            assert_eq!(hit(Trino, sql), None, "{sql}");
        }
    }

    #[test]
    fn a_clickhouse_settings_clause_is_an_unsupported_clause() {
        let ch = options(ClickHouse);
        let clause = |sql: &str| unsupported_clause(sql, ClickHouse, &ch);
        for sql in [
            "SELECT 1 SETTINGS max_threads = 1",
            "select * from t settings readonly=0",
            "SELECT 1 SETTINGS `max_threads`=1, max_memory_usage = 5",
            "SELECT * FROM numbers(10) SETTINGS\n  max_block_size = 1",
            "INSERT INTO t SETTINGS async_insert=1 VALUES (1)",
        ] {
            assert_eq!(clause(sql).as_deref(), Some("SETTINGS"), "{sql}");
        }
        for sql in [
            "SELECT settings FROM t",
            "SELECT settings, x FROM system.table_engines",
            "SELECT 'SETTINGS a = 1'",
            "SELECT 1 -- SETTINGS a = 1",
            "SELECT 1 /* SETTINGS a = 1 */",
            "SELECT t.settings = 1 FROM t",
            "SELECT * FROM settings WHERE a = 1",
        ] {
            assert_eq!(clause(sql), None, "{sql}");
        }
        // Other dialects have no such clause to refuse.
        assert_eq!(
            unsupported_clause("SELECT 1 SETTINGS a = 1", MySql, &options(MySql)),
            None
        );
    }

    #[test]
    fn a_carriage_return_ends_a_line_comment_on_postgres_only() {
        // PostgreSQL ends `--x` at the `\r`: the call after it is code, not comment.
        assert_eq!(
            hit(PostgreSql, "SELECT 1 --x\r, pg_read_file('/etc/passwd')").as_deref(),
            Some("pg_read_file")
        );
        assert_eq!(
            hit(PostgreSql, "SELECT 1 --x\rFROM dblink('a', 'b') t").as_deref(),
            Some("dblink")
        );
        // The others run the comment to the line feed, so there it is all comment.
        assert_eq!(hit(Sqlite, "SELECT 1 --x\r, readfile('/etc/passwd')"), None);
        assert_eq!(hit(ClickHouse, "SELECT 1 --x\r, file('/etc/passwd')"), None);
        assert_eq!(hit(MySql, "SELECT 1 -- x\r, load_file('/etc/passwd')"), None);
        assert_eq!(hit(MySql, "SELECT 1 #x\r, load_file('/etc/passwd')"), None);
    }

    #[test]
    fn mysql_starts_a_dash_comment_before_whitespace_or_a_control_character() {
        // The kit's reading: a control byte after `--` starts the comment too.
        assert_eq!(hit(MySql, "SELECT 1 --\x01 load_file('/etc/passwd')\n"), None);
        assert_eq!(
            hit(MySql, "SELECT 1 --\x01 x\n, load_file('/etc/passwd')").as_deref(),
            Some("load_file")
        );
        // A letter after `--` is not a comment: the call is code.
        assert_eq!(
            hit(MySql, "SELECT 1 --x\n, load_file('/etc/passwd')").as_deref(),
            Some("load_file")
        );
    }
}
