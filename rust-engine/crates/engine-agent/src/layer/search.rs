//! `search_schema`: tables and columns by keyword. The keyword never reaches the server: it is
//! matched here, in names and comments, so no character of it is special. Where the engine has a
//! catalog that lists every column with its comments, one read-only statement of tablex's own
//! fetches it; elsewhere the tables are listed and described one by one, at most
//! [`MAX_DESCRIBED`] of them.

use super::*;
use crate::processes::literal;
use crate::redact::Masks;
use crate::tools::{MatchedIn, SchemaMatch, SearchSchemaRequest, SearchSchemaResult};

const MAX_KEYWORD_CHARS: usize = 128;
const DEFAULT_MATCHES: usize = 30;
const MAX_MATCHES: usize = 100;
/// Tables described one by one at most (where no catalog statement is used).
const MAX_DESCRIBED: usize = 250;
/// Columns one catalog statement reads at most, and their text.
const CATALOG_ROWS: usize = 50_000;
const CATALOG_BYTES: usize = 8 * 1024 * 1024;
const CATALOG_CELL_BYTES: usize = 8 * 1024;
const NAME_PAGE: usize = 500;
/// Table names listed at most.
const MAX_NAMES: usize = 5000;
/// Names a note spells out.
const NOTE_NAMES: usize = 10;

/// What was found so far. Matches are kept by rank (table name, column name, comment only), each
/// rank up to the limit, so a keyword that matches everything holds little.
struct Search<'a> {
    needle: String,
    masks: &'a Masks,
    limit: usize,
    ranks: [Vec<SchemaMatch>; 3],
    total: usize,
    tables_searched: usize,
    /// A table was listed, matching or not.
    found_tables: bool,
    /// Something was left unsearched.
    partial: bool,
    notes: Vec<String>,
}

impl<'a> Search<'a> {
    fn new(keyword: &str, limit: usize, masks: &'a Masks) -> Self {
        Self {
            needle: keyword.to_lowercase(),
            masks,
            limit,
            ranks: Default::default(),
            total: 0,
            tables_searched: 0,
            found_tables: false,
            partial: false,
            notes: Vec::new(),
        }
    }

    fn contains(&self, text: &str) -> bool {
        text.to_lowercase().contains(&self.needle)
    }

    /// A table (`column` `None`) or one of its columns, with its comment.
    fn add(&mut self, schema: Option<&str>, table: &str, column: Option<(&str, &str)>, comment: Option<&str>) {
        self.found_tables = true;
        let name = column.map_or(table, |(name, _)| name);
        // Masked before the match: a search must not tell what a masked secret holds.
        let comment = comment
            // Oracle reads `''` as NULL, so its statement sends a blank for no comment.
            .filter(|text| !text.trim().is_empty())
            .map(|text| clean(&self.masks.redact(text), CATALOG_CELL_BYTES))
            .filter(|text| !text.is_empty());
        // The name as the database has it: cleaning writes a backslash twice.
        let in_name = self.contains(name);
        let in_comment = comment.as_deref().is_some_and(|text| self.contains(text));
        if !in_name && !in_comment {
            return;
        }
        self.total += 1;
        let rank = match (in_name, column) {
            (true, None) => 0,
            (true, Some(_)) => 1,
            (false, _) => 2,
        };
        if self.ranks[rank].len() >= self.limit {
            return;
        }
        let matched = [(in_name, MatchedIn::Name), (in_comment, MatchedIn::Comment)]
            .into_iter()
            .filter_map(|(hit, place)| hit.then_some(place))
            .collect();
        self.ranks[rank].push(SchemaMatch {
            schema: schema.map(|schema| clean_name(schema, MAX_NAME_CHARS)),
            table: clean_name(table, MAX_NAME_CHARS),
            column: column.map(|(name, _)| clean_name(name, MAX_NAME_CHARS)),
            data_type: column.map(|(_, data_type)| clean(data_type, MAX_NAME_CHARS)).filter(|text| !text.is_empty()),
            comment: comment.map(|text| clean(&text, crate::sanitize::MAX_COMMENT_CHARS)),
            matched,
        });
    }

    fn unsearched(&mut self, note: impl Into<String>) {
        self.partial = true;
        self.notes.push(note.into());
    }

    /// A note about tables by name (the first few).
    fn unsearched_names(&mut self, what: &str, names: &[String]) {
        if names.is_empty() {
            return;
        }
        let shown: Vec<String> = names.iter().take(NOTE_NAMES).map(|name| name_form(&clean_name(name, 128))).collect();
        let more = if names.len() > NOTE_NAMES { format!(" and {} more", names.len() - NOTE_NAMES) } else { String::new() };
        self.unsearched(format!("{what}: {}{more}", shown.join(", ")));
    }

    fn finish(mut self) -> SearchSchemaResult {
        let matches: Vec<SchemaMatch> = std::mem::take(&mut self.ranks).into_iter().flatten().take(self.limit).collect();
        if self.total > matches.len() {
            let hint = if self.limit < MAX_MATCHES { format!("raise `limit` (at most {MAX_MATCHES}) or ") } else { String::new() };
            self.unsearched(format!(
                "{} matches, the first {} are shown: {hint}narrow with `schema`, `tables` or a longer keyword",
                self.total,
                matches.len()
            ));
        }
        SearchSchemaResult {
            matches,
            total_matches: self.total,
            tables_searched: self.tables_searched,
            complete: !self.partial,
            notes: self.notes,
        }
    }
}

/// The type of a row of [`catalog_sql`] that stands for a partition whose columns were left out.
const PARTITION: &str = "partition";

/// One statement that reads every column with its table, ordered by table: (schema, table, table
/// comment, column, type, column comment), with `''` for what is not there. `None`: the engine has
/// no such statement here, or a name cannot be written in a literal. Only the database, schema and
/// table names go into the text, never the keyword.
fn catalog_sql(kind: ConnectionKind, database: &str, schema: Option<&str>, tables: Option<&[String]>) -> Option<String> {
    let in_database = literal(database).ok()?;
    let in_schema = match schema {
        Some(schema) => Some(literal(schema).ok()?),
        None => None,
    };
    // Narrowing in the statement is only for its size: the names are compared again here, so a
    // name that cannot be written leaves the filter out.
    let only = |column: &str| {
        tables
            .and_then(|names| names.iter().map(|name| literal(name).ok()).collect::<Option<Vec<_>>>())
            .map(|names| {
                let national = if kind == ConnectionKind::Mssql { "N" } else { "" };
                let names: Vec<String> = names.iter().map(|name| format!("{national}{name}")).collect();
                format!(" AND {column} IN ({})", names.join(", "))
            })
            .unwrap_or_default()
    };
    Some(match kind {
        ConnectionKind::PostgreSql => {
            // A partition has its parent's columns, so where neither `schema` nor `tables` narrows the search it is
            // matched by its name only, and its row says so.
            let own_columns = if tables.is_none() && in_schema.is_none() { " AND NOT c.relispartition" } else { "" };
            let place = in_schema.map_or_else(
                || "n.nspname <> 'information_schema' AND n.nspname !~ '^pg_'".to_owned(),
                |schema| format!("n.nspname = {schema}"),
            );
            format!(
                "SELECT n.nspname, c.relname, COALESCE(obj_description(c.oid, 'pg_class'), ''), COALESCE(a.attname, ''), \
                 CASE WHEN a.attname IS NULL AND c.relispartition THEN '{PARTITION}' ELSE COALESCE(format_type(a.atttypid, a.atttypmod), '') END, \
                 COALESCE(col_description(c.oid, a.attnum), '') \
                 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped{own_columns} \
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND {place}{} \
                 ORDER BY n.nspname, c.relname, a.attnum",
                only("c.relname")
            )
        }
        // These catalogs compare names without case (and accents): the bytes are compared too, so that `Twin` and `twin` are two
        // tables. The plain equality stays, which is what finds them without reading every schema.
        ConnectionKind::MySql | ConnectionKind::MariaDb => format!(
            "SELECT c.TABLE_SCHEMA, c.TABLE_NAME, CASE WHEN t.TABLE_TYPE = 'VIEW' THEN '' ELSE COALESCE(t.TABLE_COMMENT, '') END, \
             c.COLUMN_NAME, c.COLUMN_TYPE, COALESCE(c.COLUMN_COMMENT, '') \
             FROM information_schema.COLUMNS c JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
             AND CAST(t.TABLE_SCHEMA AS BINARY) = CAST(c.TABLE_SCHEMA AS BINARY) AND CAST(t.TABLE_NAME AS BINARY) = CAST(c.TABLE_NAME AS BINARY) \
             WHERE c.TABLE_SCHEMA = {in_database} AND (@@lower_case_table_names <> 0 OR CAST(c.TABLE_SCHEMA AS BINARY) = CAST({in_database} AS BINARY)) \
             AND t.TABLE_TYPE <> 'SEQUENCE'{} ORDER BY CAST(c.TABLE_NAME AS BINARY), c.ORDINAL_POSITION",
            only("c.TABLE_NAME")
        ),
        ConnectionKind::ClickHouse => format!(
            "SELECT c.database, c.table, t.comment, c.name, c.type, c.comment FROM system.columns c \
             INNER JOIN system.tables t ON t.database = c.database AND t.name = c.table \
             WHERE c.database = {in_database}{} ORDER BY c.table, c.position",
            only("c.table")
        ),
        ConnectionKind::Mssql => {
            let place = in_schema.map(|schema| format!(" AND s.name = N{schema}")).unwrap_or_default();
            format!(
                "SELECT s.name, o.name, COALESCE(CAST(tp.value AS nvarchar(4000)), ''), COALESCE(c.name, ''), \
                 COALESCE(TYPE_NAME(c.user_type_id), ''), COALESCE(CAST(cp.value AS nvarchar(4000)), '') \
                 FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 LEFT JOIN sys.columns c ON c.object_id = o.object_id \
                 LEFT JOIN sys.extended_properties tp ON tp.class = 1 AND tp.major_id = o.object_id AND tp.minor_id = 0 AND tp.name = 'MS_Description' \
                 LEFT JOIN sys.extended_properties cp ON cp.class = 1 AND cp.major_id = o.object_id AND cp.minor_id = c.column_id AND cp.name = 'MS_Description' \
                 WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0{place}{} ORDER BY s.name, o.name, c.column_id",
                only("o.name")
            )
        }
        // Oracle reads `''` as NULL, so a blank stands for no comment (cleaning drops it).
        ConnectionKind::Oracle => {
            // The user of exactly that name, else the one in upper case, as the driver's list does.
            let place = match schema {
                Some(schema) => {
                    let (exact, upper) = (literal(schema).ok()?, literal(&schema.to_uppercase()).ok()?);
                    format!("c.owner = CASE WHEN EXISTS (SELECT 1 FROM all_users WHERE username = {exact}) THEN {exact} ELSE {upper} END")
                }
                None => "c.owner IN (SELECT username FROM all_users WHERE oracle_maintained = 'N')".to_owned(),
            };
            // A materialized view's comment is its own: its container table has Oracle's text.
            format!(
                "SELECT c.owner, c.table_name, NVL(CASE WHEN v.mview_name IS NULL THEN t.comments ELSE v.comments END, ' '), \
                 c.column_name, c.data_type, NVL(m.comments, ' ') \
                 FROM all_tab_columns c \
                 LEFT JOIN all_tab_comments t ON t.owner = c.owner AND t.table_name = c.table_name \
                 LEFT JOIN all_mview_comments v ON v.owner = c.owner AND v.mview_name = c.table_name \
                 LEFT JOIN all_col_comments m ON m.owner = c.owner AND m.table_name = c.table_name AND m.column_name = c.column_name \
                 WHERE {place} AND c.table_name NOT LIKE 'BIN$%'{} ORDER BY c.owner, c.table_name, c.column_id",
                only("c.table_name")
            )
        }
        ConnectionKind::Sqlite => {
            let quoted = database.replace('"', "\"\"");
            format!(
                "SELECT '', m.name, '', COALESCE(p.name, ''), COALESCE(p.type, ''), '' \
                 FROM \"{quoted}\".sqlite_master m LEFT JOIN pragma_table_xinfo(m.name, {in_database}) p ON p.hidden <> 1 \
                 WHERE m.type IN ('table', 'view') AND substr(m.name, 1, 7) <> 'sqlite_'{} ORDER BY m.name, p.cid",
                only("m.name")
            )
        }
        ConnectionKind::DuckDb => {
            let place = in_schema.map(|schema| format!(" AND c.schema_name = {schema}")).unwrap_or_default();
            format!(
                "SELECT c.schema_name, c.table_name, COALESCE(t.comment, v.comment, ''), c.column_name, c.data_type, COALESCE(c.comment, '') \
                 FROM duckdb_columns() c LEFT JOIN duckdb_tables() t ON t.table_oid = c.table_oid \
                 LEFT JOIN duckdb_views() v ON v.view_oid = c.table_oid \
                 WHERE c.database_name = {in_database} AND NOT c.internal{place}{} \
                 ORDER BY c.schema_name, c.table_name, c.column_index",
                only("c.table_name")
            )
        }
        ConnectionKind::MongoDb
        | ConnectionKind::Redis
        | ConnectionKind::Db2
        | ConnectionKind::Firebird
        | ConnectionKind::Trino
        | ConnectionKind::Cassandra
        | ConnectionKind::Elasticsearch
        | ConnectionKind::Kafka
        | ConnectionKind::Nats
        | ConnectionKind::Dynamodb => return None,
    })
}

/// Error numbers of failures that pass, per server: too many connections, out of memory, a lock or a
/// deadlock, a statement stopped or out of time, a connection lost, a server shutting down.
const PASSING_MYSQL: &[u32] = &[1037, 1038, 1040, 1041, 1053, 1203, 1205, 1213, 1317, 1969, 2006, 2013, 3024, 4031];
const PASSING_MSSQL: &[u32] = &[701, 802, 1205, 1222, 8645, 8651, 10928, 10929, 17809, 40501];
const PASSING_ORACLE: &[u32] = &[18, 20, 28, 54, 60, 1012, 1013, 1033, 1034, 1089, 2049, 2396, 3113, 3114, 3135, 4030, 4031, 12170, 12516, 12518, 12519, 12520, 12537, 12541, 30006];
const PASSING_CLICKHOUSE: &[u32] = &[159, 160, 202, 203, 209, 210, 241, 279, 394, 473];
/// The same in words, for a message with no number (PostgreSQL, SQLite).
const PASSING_WORDS: [&str; 22] = [
    "statement timeout", "lock timeout", "timed out", "canceling statement", "cancelled", "canceled", "interrupted", "connection reset",
    "connection refused", "broken pipe", "terminating connection", "shutting down", "too many connections", "too many clients",
    "remaining connection slots", "out of memory", "out of shared memory", "lock not available", "could not obtain lock", "deadlock",
    "database is locked", "table is locked",
];

/// The server's own error number in a driver's message, with the list it is looked up in.
fn server_code(message: &str) -> Option<(u32, &'static [u32])> {
    let number = |text: &str| text.split(|c: char| !c.is_ascii_digit()).next()?.parse::<u32>().ok();
    // MySQL, MariaDB and what speaks their protocol: `... (error 1205, SQLSTATE HY000)`.
    if let Some((_, rest)) = message.rsplit_once("(error ").filter(|(_, rest)| rest.contains(", SQLSTATE ")) {
        return Some((number(rest)?, PASSING_MYSQL));
    }
    // SQL Server, ClickHouse and Oracle.
    if let Some(rest) = message.strip_prefix("Msg ") {
        return Some((number(rest)?, PASSING_MSSQL));
    }
    if let Some(rest) = message.strip_prefix("Code: ") {
        return Some((number(rest)?, PASSING_CLICKHOUSE));
    }
    let (_, rest) = message.split_once("ORA-")?;
    Some((number(rest)?, PASSING_ORACLE))
}

/// Whether the catalog statement failed for a reason that passes: listing the tables would meet it
/// too, or hide it. Anything else is taken for a server that cannot run the statement (refused,
/// unknown, a dialect of its own, a message in any language), and the tables are listed and described.
fn passing_failure(error: &AgentError) -> bool {
    match error {
        AgentError::Cancelled | AgentError::Limit(_) | AgentError::NotConnected(_) => true,
        AgentError::Driver { code, message, retryable } => {
            *retryable
                || [".interrupted", ".busy", ".timeout"].iter().any(|kind| code.ends_with(kind))
                || match server_code(message) {
                    Some((number, passing)) => passing.contains(&number),
                    None => {
                        let message = message.to_lowercase();
                        PASSING_WORDS.iter().any(|words| message.contains(words))
                    }
                }
        }
        _ => false,
    }
}

/// A table's name and comment, as the listing has them.
type Listed = (String, Option<String>);

/// Schemas of the server itself, left out when a search names no schema.
fn is_system_schema(kind: ConnectionKind, name: &str) -> bool {
    name.eq_ignore_ascii_case("information_schema")
        || (kind == ConnectionKind::PostgreSql && name.starts_with("pg_"))
        || (kind == ConnectionKind::Mssql && name == "sys")
}

impl ToolLayer {
    pub(super) fn search_schema(
        &self,
        request: SearchSchemaRequest,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<SearchSchemaResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let (info, access) = self.authorize(ToolName::SearchSchema, &request.connection_id)?;
        let keyword = request.keyword.trim();
        if keyword.is_empty() {
            return Err(AgentError::invalid("`keyword` is empty; give part of a table or column name"));
        }
        if keyword.chars().count() > MAX_KEYWORD_CHARS {
            return Err(AgentError::invalid(format!("`keyword` is longer than {MAX_KEYWORD_CHARS} characters")));
        }
        Self::check_database(request.database.as_deref())?;
        Self::check_database(request.schema.as_deref())?;
        let tables = match &request.tables {
            Some(names) if !names.is_empty() => {
                if names.len() > MAX_SELECTED_TABLES {
                    return Err(AgentError::invalid(format!(
                        "`tables` names at most {MAX_SELECTED_TABLES} tables; ask for the rest in another call"
                    )));
                }
                for name in names {
                    Self::check_database(Some(name))?;
                }
                Some(names.as_slice())
            }
            _ => None,
        };
        let limit = request.limit.map_or(DEFAULT_MATCHES, |limit| limit.clamp(1, MAX_MATCHES));
        let slot = self.open_slot(&info, trace)?;
        if slot.info.language == Language::Redis {
            return Err(AgentError::Unsupported(
                "search_schema does not apply to Redis: keys have no schema. Look for keys with SCAN and MATCH through execute_redis_command, such as SCAN 0 MATCH *user* COUNT 100".into(),
            ));
        }
        let statement = format!("search_schema {}", clean(keyword, MAX_KEYWORD_CHARS));
        trace.statement = Some(statement.clone());
        let mut search = Search::new(keyword, limit, &slot.masks);
        if slot.info.kind == ConnectionKind::Nats {
            self.search_nats(&mut search, &info, &slot, request.schema.as_deref(), tables, cancel)?;
        } else {
            let database = self.resolve_database(&slot, request.database.clone())?;
            let schema = request.schema.as_deref().filter(|_| slot.info.supports_schemas);
            if schema.is_none() && request.schema.is_some() {
                search.notes.push("`schema` was ignored: this connection has no schemas (`database` names the namespace)".into());
            }
            if slot.info.language == Language::Mongo {
                self.search_mongo(&mut search, &info, access, &slot, &database, tables, cancel, trace)?;
            } else if !self.search_catalog(&mut search, &info, &slot, &database, schema, tables, cancel)? {
                self.search_tables(&mut search, &info, &slot, &database, schema, tables, cancel)?;
            }
            // Nothing there at all is more likely a mistyped name than a keyword nothing has.
            if !search.found_tables && tables.is_none() {
                let part = |name: &str| format!("`{}`", clean_name(name, MAX_NAME_CHARS));
                let place = schema.map_or_else(String::new, |schema| format!("schema {} of ", part(schema)));
                search.unsearched(format!(
                    "no table or collection was found in {place}database {}: check the names with list_namespaces",
                    part(&database)
                ));
            }
        }
        trace.statement = Some(statement);
        let result = search.finish();
        trace.rows = Some(result.matches.len() as u64);
        Ok(result)
    }

    /// The search through one catalog statement. `false`: there is none here, or the server
    /// refused it, so the tables have to be listed and described.
    #[allow(clippy::too_many_arguments)]
    fn search_catalog(
        &self,
        search: &mut Search<'_>,
        info: &ConnectionInfo,
        slot: &OpenSession,
        database: &str,
        schema: Option<&str>,
        tables: Option<&[String]>,
        cancel: &CancelToken,
    ) -> Result<bool, AgentError> {
        let kind = slot.info.kind;
        // DuckDB takes no statement where its file access is on (see `require_locked_file_access`).
        if slot.info.language != Language::Sql || (kind == ConnectionKind::DuckDb && !slot.info.file_access_locked) {
            return Ok(false);
        }
        let Some(sql) = catalog_sql(kind, database, schema, tables) else {
            return Ok(false);
        };
        // The engines whose catalog is the database's own have to be in it. The others name it in the statement: switching to a
        // database that is not there would be an error where the answer is that nothing was found.
        let run_in = matches!(kind, ConnectionKind::PostgreSql | ConnectionKind::Mssql).then_some(database);
        let limits = Limits {
            max_result_bytes: CATALOG_BYTES,
            max_cell_bytes: CATALOG_CELL_BYTES,
            cell_window: None,
            ..self.limits.clone()
        };
        let result = match self.run_own_statement_within(info, slot, &sql, run_in, CATALOG_ROWS, &limits, false, cancel) {
            Ok(result) => result,
            Err(error) if passing_failure(&error) => return Err(error),
            Err(error) => {
                search.notes.push(format!(
                    "the one catalog read failed, so the tables were listed and described one by one, which is slower: {}",
                    clean(&slot.masks.redact(&error.to_string()), 200)
                ));
                return Ok(false);
            }
        };
        let mut current: Option<(&str, &str)> = None;
        let mut seen: Vec<&str> = Vec::new();
        let mut partitions = 0;
        for row in &result.rows {
            let [schema, table, table_comment, column, data_type, comment] = row.as_slice() else {
                return Err(AgentError::Internal("the catalog answered with other columns than asked".into()));
            };
            if tables.is_some_and(|names| !names.contains(table)) {
                continue;
            }
            let shown = Some(schema.as_str()).filter(|name| slot.info.supports_schemas && !name.is_empty());
            if current != Some((schema, table)) {
                current = Some((schema, table));
                search.tables_searched += 1;
                if tables.is_some() {
                    seen.push(table);
                }
                search.add(shown, table, None, Some(table_comment));
            }
            if !column.is_empty() {
                search.add(shown, table, Some((column, data_type)), Some(comment));
            } else if data_type == PARTITION {
                partitions += 1;
            }
        }
        if partitions > 0 {
            search.notes.push(format!(
                "{partitions} partition(s) were matched by name only: their columns are their parent table's (with `schema` or `tables` they are searched)"
            ));
        }
        if result.truncated {
            search.unsearched(format!(
                "the catalog is larger than one search reads ({} columns were read): narrow with `schema` or `tables`",
                result.rows.len()
            ));
        } else if let Some(names) = tables {
            let missing: Vec<String> = names.iter().filter(|name| !seen.contains(&name.as_str())).cloned().collect();
            search.unsearched_names("not found", &missing);
        }
        Ok(true)
    }

    /// The names and comments of the tables of one namespace, up to `max`, and whether there are
    /// more.
    fn list_for_search(
        slot: &OpenSession,
        database: &str,
        schema: Option<&str>,
        max: usize,
        cancel: &CancelToken,
    ) -> Result<(Vec<Listed>, bool), AgentError> {
        let mut found = Vec::new();
        let mut cursor = None;
        loop {
            Self::check_not_cancelled(cancel)?;
            let page = slot.session.list_nodes(
                NodeLevel::Tables,
                &NodeQuery {
                    database: Some(database.to_owned()),
                    schema: schema.map(str::to_owned),
                    filter: None,
                    cursor: cursor.take(),
                    limit: NAME_PAGE,
                },
            )?;
            found.extend(page.nodes.into_iter().map(|node| (node.name, node.comment)));
            cursor = page.next_cursor;
            if cursor.is_none() || found.len() >= max {
                let more = cursor.is_some() || found.len() > max;
                found.truncate(max);
                return Ok((found, more));
            }
        }
    }

    /// The search by listing the tables and describing them one by one.
    #[allow(clippy::too_many_arguments)]
    fn search_tables(
        &self,
        search: &mut Search<'_>,
        info: &ConnectionInfo,
        slot: &OpenSession,
        database: &str,
        schema: Option<&str>,
        tables: Option<&[String]>,
        cancel: &CancelToken,
    ) -> Result<(), AgentError> {
        let kind = slot.info.kind;
        let schemas: Vec<Option<String>> = match schema {
            Some(schema) => vec![Some(schema.to_owned())],
            None if slot.info.supports_schemas => {
                let page = slot.session.list_nodes(
                    NodeLevel::Schemas,
                    &NodeQuery {
                        database: Some(database.to_owned()),
                        limit: NAME_PAGE,
                        ..NodeQuery::default()
                    },
                )?;
                if page.next_cursor.is_some() {
                    search.unsearched(format!("only the first {NAME_PAGE} schemas were searched: name one with `schema`"));
                }
                page.nodes.into_iter().map(|node| node.name).filter(|name| !is_system_schema(kind, name)).map(Some).collect()
            }
            None => vec![None],
        };
        // A topic has no columns.
        let describes = kind != ConnectionKind::Kafka;
        let started = Instant::now();
        let time = info.statement_timeout(&self.limits);
        let (mut listed, mut described, mut skipped) = (0, 0, 0);
        let mut unreadable = Vec::new();
        let mut unlisted = Vec::new();
        let mut missing: Vec<&String> = tables.map(|names| names.iter().collect()).unwrap_or_default();
        let several = schemas.len() > 1;
        for schema in &schemas {
            let schema = schema.as_deref();
            let (found, more) = match Self::list_for_search(slot, database, schema, MAX_NAMES - listed, cancel) {
                Ok(found) => found,
                Err(error @ (AgentError::Cancelled | AgentError::NotConnected(_))) => return Err(error),
                Err(error) if !several => return Err(error),
                Err(_) => {
                    unlisted.extend(schema.map(str::to_owned));
                    continue;
                }
            };
            listed += found.len();
            for (name, comment) in found {
                if tables.is_some_and(|names| !names.contains(&name)) {
                    continue;
                }
                missing.retain(|wanted| **wanted != name);
                Self::check_not_cancelled(cancel)?;
                search.add(schema, &name, None, comment.as_deref());
                if !describes {
                    search.tables_searched += 1;
                    continue;
                }
                if described >= MAX_DESCRIBED || started.elapsed() >= time {
                    skipped += 1;
                    continue;
                }
                described += 1;
                let table = TableRef {
                    database: Some(database.to_owned()),
                    schema: schema.map(str::to_owned),
                    name: name.clone(),
                };
                match slot.session.describe_table(&table) {
                    Ok(mut description) => {
                        crate::dynamodb::keep_allowed(kind, info.effective_access(), &mut description);
                        search.tables_searched += 1;
                        for column in &description.columns {
                            search.add(schema, &name, Some((&column.name, &column.data_type)), column.comment.as_deref());
                        }
                    }
                    Err(error @ (AgentError::Cancelled | AgentError::NotConnected(_))) => return Err(error),
                    Err(_) => unreadable.push(name),
                }
            }
            if more {
                search.unsearched(format!("the listing stopped at {MAX_NAMES} tables: narrow with `schema`"));
                break;
            }
        }
        if !describes {
            search.notes.push("topics have no declared columns: only their names were searched".into());
        }
        if kind == ConnectionKind::Dynamodb {
            search.notes.push(if info.effective_access() >= AgentAccess::Read {
                "attributes that are no key come from a sample of up to 100 items of each table: one that only some items have can be missing".into()
            } else {
                "only the key attributes were searched: the others are read from items, which needs access `read`".to_owned()
            });
        }
        if skipped > 0 {
            search.unsearched(format!(
                "the columns of {skipped} more table(s) were not searched (only their names and comments): one search describes at most {MAX_DESCRIBED} tables within the statement timeout; narrow with `schema` or `tables`"
            ));
        }
        search.unsearched_names("not searched, the table could not be read", &unreadable);
        search.unsearched_names("not searched, the schema could not be listed", &unlisted);
        search.unsearched_names("not found", &missing.into_iter().cloned().collect::<Vec<_>>());
        Ok(())
    }

    /// MongoDB: the collection names, and with access `read` the fields of a sample of their
    /// documents (see `get_schema_context`).
    #[allow(clippy::too_many_arguments)]
    fn search_mongo(
        &self,
        search: &mut Search<'_>,
        info: &ConnectionInfo,
        access: AgentAccess,
        slot: &OpenSession,
        database: &str,
        tables: Option<&[String]>,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<(), AgentError> {
        let (found, more) = Self::list_for_search(slot, database, None, MAX_NAMES, cancel)?;
        let mut names = Vec::new();
        for (name, comment) in found {
            if tables.is_none_or(|wanted| wanted.contains(&name)) {
                search.add(None, &name, None, comment.as_deref());
                names.push(name);
            }
        }
        if more {
            search.unsearched(format!("the listing stopped at {MAX_NAMES} collections: narrow with `tables`"));
        }
        if let Some(wanted) = tables {
            let missing: Vec<String> = wanted.iter().filter(|name| !names.contains(name)).cloned().collect();
            search.unsearched_names("not found", &missing);
        }
        if access < AgentAccess::Read {
            search.tables_searched = names.len();
            search.unsearched("fields were not searched, only collection names: a MongoDB collection has no declared schema, and sampling its documents needs access `read`");
            return Ok(());
        }
        names.sort();
        let sampled = &names[..names.len().min(MAX_DESCRIBED)];
        let samples = self.sample_collections(ToolName::SearchSchema, info, slot, database, sampled, true, cancel, trace)?;
        let mut unreadable = Vec::new();
        let reached = samples.len();
        for (name, documents) in samples {
            let Some(documents) = documents else {
                unreadable.push(name);
                continue;
            };
            search.tables_searched += 1;
            for column in &super::shell::describe_sample(&name, database, &documents).columns {
                search.add(None, &name, Some((&column.name, &column.data_type)), None);
            }
        }
        if reached < names.len() {
            search.unsearched(format!(
                "the fields of {} more collection(s) were not searched: one search samples at most {MAX_DESCRIBED} collections within the statement timeout; narrow with `tables`",
                names.len() - reached
            ));
        }
        search.unsearched_names("not searched, the collection could not be read", &unreadable);
        if reached > 0 {
            search.notes.push("field names come from a sample of documents: a field that only some documents have can be missing".into());
        }
        Ok(())
    }

    /// NATS: the names (and stream descriptions) of streams, Key-Value buckets and object stores.
    fn search_nats(
        &self,
        search: &mut Search<'_>,
        info: &ConnectionInfo,
        slot: &OpenSession,
        group: Option<&str>,
        tables: Option<&[String]>,
        cancel: &CancelToken,
    ) -> Result<(), AgentError> {
        const GROUPS: [&str; 3] = ["streams", "kv", "objects"];
        if group.is_some_and(|group| !GROUPS.contains(&group)) {
            return Err(AgentError::invalid("on NATS `schema` is `streams`, `kv` or `objects`"));
        }
        let Some(_busy) = BusyGuard::acquire(&slot.busy) else {
            return Err(AgentError::Limit(
                "another statement is still running on this connection; wait for it or cancel it".into(),
            ));
        };
        let _active = ActiveStatement::begin(slot, cancel)?;
        let timeout = info.statement_timeout(&self.limits);
        let _watchdog = Watchdog::arm(cancel, timeout);
        let limits = Limits { max_result_bytes: CATALOG_BYTES, cell_window: None, ..self.limits.clone() };
        let mut missing: Vec<&String> = tables.map(|names| names.iter().collect()).unwrap_or_default();
        for scope in GROUPS.into_iter().filter(|scope| group.is_none_or(|group| group == *scope)) {
            let result = slot
                .session
                .nats_query("nats.streams", None, &serde_json::json!({ "scope": scope }), MAX_NAMES, &limits, cancel)
                .map_err(|error| match error {
                    AgentError::Cancelled if cancel.timed_out() => AgentError::Limit(format!(
                        "the search was cancelled after the {} s statement timeout",
                        timeout.as_secs()
                    )),
                    error => error,
                })?;
            let at = |wanted: &str| result.columns.iter().position(|column| column.name == wanted);
            let (Some(name_at), comment_at) = (at("name"), at("description")) else {
                return Err(AgentError::Internal("the NATS list has no `name` column".into()));
            };
            for row in &result.rows {
                let Some(name) = row.get(name_at) else { continue };
                if tables.is_some_and(|names| !names.contains(name)) {
                    continue;
                }
                missing.retain(|wanted| *wanted != name);
                let comment = comment_at.and_then(|at| row.get(at)).map(String::as_str).filter(|text| *text != "NULL");
                search.tables_searched += 1;
                search.add(Some(scope), name, None, comment);
            }
            if result.truncated {
                search.unsearched(format!("the list of {scope} was cut: not all of them were searched"));
            }
        }
        search.unsearched_names("not found", &missing.into_iter().cloned().collect::<Vec<_>>());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(keyword: &str, names: &[&str]) -> Vec<String> {
        let masks = Masks::new(&[]);
        let mut search = Search::new(keyword, MAX_MATCHES, &masks);
        for name in names {
            search.add(None, name, None, None);
        }
        search.finish().matches.into_iter().map(|one| one.table).collect()
    }

    #[test]
    fn the_keyword_is_literal_and_case_does_not_count() {
        let names = ["order_items", "orderXitems", "100%_done", "o'brien", "say\"hi", "ORDERS", "back\\slash"];
        assert_eq!(found("order_", &names), ["order_items"]);
        assert_eq!(found("%", &names), ["100%_done"]);
        assert_eq!(found("_", &names), ["order_items", "100%_done"]);
        assert_eq!(found("'", &names), ["o'brien"]);
        assert_eq!(found("\"", &names), ["say\"hi"]);
        // Shown as `describe_table` shows names, a backslash written twice.
        assert_eq!(found("k\\s", &names), ["back\\\\slash"]);
        assert_eq!(found("orders", &names), ["ORDERS"]);
        assert!(found(".*", &names).is_empty());
    }

    #[test]
    fn the_limit_keeps_names_before_comments_and_says_what_it_cut() {
        let masks = Masks::new(&[]);
        let mut search = Search::new("mail", 2, &masks);
        search.add(Some("public"), "a", Some(("note", "text")), Some("the mail body"));
        search.add(Some("public"), "a", Some(("email", "text")), None);
        search.add(Some("public"), "mailbox", None, Some("Mail of a user"));
        let result = search.finish();
        let shown: Vec<_> = result.matches.iter().map(|one| (one.table.as_str(), one.column.as_deref())).collect();
        assert_eq!(shown, [("mailbox", None), ("a", Some("email"))]);
        assert_eq!(result.matches[0].matched, [MatchedIn::Name, MatchedIn::Comment]);
        assert_eq!((result.total_matches, result.complete), (3, false));
        assert!(result.notes[0].contains("3 matches, the first 2 are shown"), "{:?}", result.notes);
    }

    #[test]
    fn a_masked_secret_in_a_comment_cannot_be_searched_for() {
        let masks = Masks::new(&[crate::SecretText::new("hunter2-secret")]);
        let mut search = Search::new("hunter2", 10, &masks);
        search.add(None, "t", None, Some("login with hunter2-secret"));
        assert!(search.finish().matches.is_empty());
        let mut search = Search::new("login", 10, &masks);
        search.add(None, "t", None, Some("login with hunter2-secret"));
        let comment = search.finish().matches[0].comment.clone().unwrap();
        assert!(!comment.contains("hunter2"), "{comment}");
    }

    #[test]
    fn the_catalog_statement_holds_names_only_and_gives_up_on_one_it_cannot_write() {
        let tables = vec!["orders".to_owned()];
        for kind in [ConnectionKind::PostgreSql, ConnectionKind::MySql, ConnectionKind::MariaDb, ConnectionKind::Sqlite, ConnectionKind::DuckDb, ConnectionKind::ClickHouse, ConnectionKind::Mssql, ConnectionKind::Oracle] {
            let sql = catalog_sql(kind, "shop", Some("sales"), Some(&tables)).unwrap();
            assert!(sql.contains("'orders'"), "{kind:?}: {sql}");
            assert!(catalog_sql(kind, "sh'op", None, None).is_none(), "{kind:?}");
            // A table name that cannot be written only leaves the narrowing out.
            let sql = catalog_sql(kind, "shop", None, Some(&["o'x".to_owned()])).unwrap();
            assert!(!sql.contains("o'x"), "{kind:?}: {sql}");
        }
        assert!(catalog_sql(ConnectionKind::Trino, "shop", None, None).is_none());
    }

    #[test]
    fn each_catalog_statement_keeps_what_its_engine_needs() {
        let tables = vec!["orders".to_owned()];
        let sql = |kind, schema, tables| catalog_sql(kind, "shop", schema, tables).unwrap();
        for kind in [ConnectionKind::MySql, ConnectionKind::MariaDb] {
            let text = sql(kind, None, None);
            // Names that differ by case only are joined and ordered by their bytes, beside the plain equality.
            assert!(text.contains("t.TABLE_NAME = c.TABLE_NAME AND CAST(t.TABLE_SCHEMA AS BINARY)"), "{text}");
            assert!(text.contains("CAST(t.TABLE_NAME AS BINARY) = CAST(c.TABLE_NAME AS BINARY)"), "{text}");
            assert!(text.contains("ORDER BY CAST(c.TABLE_NAME AS BINARY), c.ORDINAL_POSITION"), "{text}");
            assert!(text.contains("t.TABLE_TYPE <> 'SEQUENCE'"), "{text}");
        }
        let sqlite = sql(ConnectionKind::Sqlite, None, None);
        assert!(sqlite.contains("pragma_table_xinfo(m.name, 'shop') p ON p.hidden <> 1"), "{sqlite}");
        let postgres = sql(ConnectionKind::PostgreSql, None, None);
        assert!(postgres.contains("NOT a.attisdropped AND NOT c.relispartition WHERE"), "{postgres}");
        for narrowed in [sql(ConnectionKind::PostgreSql, None, Some(&tables)), sql(ConnectionKind::PostgreSql, Some("sales"), None)] {
            assert!(!narrowed.contains("AND NOT c.relispartition"), "{narrowed}");
        }
        let oracle = sql(ConnectionKind::Oracle, Some("hr"), None);
        assert!(oracle.contains("EXISTS (SELECT 1 FROM all_users WHERE username = 'hr') THEN 'hr' ELSE 'HR' END"), "{oracle}");
        assert!(oracle.contains("all_mview_comments"), "{oracle}");
    }

    #[test]
    fn only_a_failure_that_passes_is_an_error_of_the_search() {
        let driver = |code: &str, message: &str| AgentError::driver(code, message, false);
        for fallback in [
            "ERROR: permission denied for table pg_class",
            "FEHLER: Berechtigung für Tabelle pg_class verweigert",
            "ERROR: unrecognized configuration parameter \"lock_timeout\"",
            "Unknown system variable 'max_statement_time' (error 1193, SQLSTATE HY000)",
            "Column 'COLUMN_TYPE' cannot be resolved (error 1064, SQLSTATE HY000)",
            "line 1:8: mismatched input 'CAST' (error 1064, SQLSTATE HY000)",
            "Access denied for user 'a'@'%' to database 'x' (error 1044, SQLSTATE 42000)",
            "ORA-00942: table or view does not exist",
            "Msg 208, Level 16, State 1: Invalid object name 'sys.extended_properties'.",
            "Code: 497. DB::Exception: u: Not enough privileges. (ACCESS_DENIED)",
            "no such table-valued function: pragma_table_xinfo",
        ] {
            assert!(!passing_failure(&driver("query.failed", fallback)), "{fallback}");
        }
        assert!(!passing_failure(&driver("query.read_only_unavailable", "the server cannot run a read-only statement")));
        assert!(!passing_failure(&AgentError::Unsupported("this driver runs no statements".into())));
        for passing in [
            "ERROR: canceling statement due to lock timeout",
            "ERROR: deadlock detected",
            "FATAL: sorry, too many clients already",
            "ERROR: out of memory",
            "database is locked",
            "Lock wait timeout exceeded; try restarting transaction (error 1205, SQLSTATE HY000)",
            "Too many connections (error 1040, SQLSTATE 08004)",
            "Msg 1222, Level 16, State 51: Lock request time out period exceeded.",
            "ORA-04031: unable to allocate shared memory",
            "Code: 241. DB::Exception: Memory limit (total) exceeded. (MEMORY_LIMIT_EXCEEDED)",
        ] {
            assert!(passing_failure(&driver("query.failed", passing)), "{passing}");
        }
        for code in ["query.interrupted", "query.busy", "query.timeout"] {
            assert!(passing_failure(&driver(code, "")), "{code}");
        }
        assert!(passing_failure(&AgentError::driver("query.failed", "try again", true)));
        assert!(passing_failure(&AgentError::Cancelled) && passing_failure(&AgentError::NotConnected(String::new())));
    }

    #[test]
    fn a_blank_comment_is_no_comment() {
        let masks = Masks::new(&[]);
        let mut search = Search::new("t", 10, &masks);
        search.add(None, "t", None, Some(" "));
        assert_eq!(search.finish().matches[0].comment, None);
    }
}
