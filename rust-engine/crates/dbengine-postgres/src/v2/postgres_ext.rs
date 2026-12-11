// Included inside `db::postgres` by `lib.rs` (ABI v2 only): `PostgresConn`
// keeps its per-database client pool and a few helpers private, and the shared
// source belongs to the native engine, so the v2 driver adds its accessors from
// within the module instead of changing that file.

/// One page of tables/views/materialized views, with an optional
/// case-insensitive literal name filter pushed into SQL (both `LIMIT` and
/// `OFFSET` are bound) and an optional `relkind` (`m`: only materialized views). Same predicate and order as [`POSTGRES_SQL_OBJECTS_SQL`].
/// `$6` true leaves out the partitions of a partitioned table (`relispartition`, which a server that has no
/// partitions may leave NULL), in SQL so the pages stay full.
const POSTGRES_V2_OBJECTS_PAGE_SQL: &str = "SELECT c.relname::text, c.relkind::text,
            obj_description(c.oid, 'pg_class')::text
     FROM pg_class c
     JOIN pg_namespace n ON n.oid = c.relnamespace
     WHERE n.nspname = $1
       AND c.relkind IN ('r', 'p', 'v', 'm')
       AND has_table_privilege(c.oid, 'SELECT')
       AND ($2::text IS NULL OR c.relname ILIKE $2::text)
       AND ($5::text IS NULL OR c.relkind::text = $5::text)
       AND (NOT $6::boolean OR NOT COALESCE(c.relispartition, false))
     ORDER BY c.relkind, c.relname
     LIMIT $3 OFFSET $4";

/// One page of the columns of every table-like object of a schema, ordered by table name (binary
/// collation) then `attnum`, continuing after the `($2, $3)` column when `$2` is not NULL. The
/// column expressions are those of [`POSTGRES_TABLE_COLUMNS_SQL`]; the objects are those
/// [`POSTGRES_V2_OBJECTS_PAGE_SQL`] lists.
const POSTGRES_V2_SCHEMA_COLUMNS_SQL: &str = "SELECT c.relname::text, a.attnum::int4,
            a.attname::text,
            pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
            NOT a.attnotnull AS nullable,
            pg_get_expr(ad.adbin, ad.adrelid) AS default_value,
            a.attgenerated <> '' AS is_generated,
            a.attidentity <> '' OR COALESCE(pg_get_expr(ad.adbin, ad.adrelid) LIKE 'nextval(%', false) AS auto_increment,
            EXISTS (
                SELECT 1 FROM pg_index idx
                WHERE idx.indrelid = c.oid AND idx.indisprimary AND a.attnum = ANY(idx.indkey)
            ) AS is_primary_key
     FROM pg_attribute a
     JOIN pg_class c ON c.oid = a.attrelid
     JOIN pg_namespace n ON n.oid = c.relnamespace
     LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
     WHERE n.nspname = $1
       AND c.relkind IN ('r', 'p', 'v', 'm')
       AND has_table_privilege(c.oid, 'SELECT')
       AND a.attnum > 0
       AND NOT a.attisdropped
       AND ($2::text IS NULL
            OR c.relname::text COLLATE \"C\" > $2::text
            OR (c.relname::text COLLATE \"C\" = $2::text AND a.attnum::int4 > $3::int4))
     ORDER BY c.relname::text COLLATE \"C\", a.attnum
     LIMIT $4";

// ---- schema properties (capability `metadata.schema_properties`) ------------------------------
//
// One page of a schema's tables is the page of objects below, then the statements of
// `table_properties` once for the whole page: the same expressions, with the table name an
// `ANY($2)` instead of an `= $2` and ordered by it first. The rows of a statement are mapped by
// the functions `table_properties` maps them with (`postgres_column_from_row` and friends).

/// One page of the objects [`POSTGRES_V2_OBJECTS_PAGE_SQL`] lists, in binary name order after
/// `$2` (NULL: from the first), `$3` at most, each with what [`POSTGRES_PROPS_OBJECT_SQL`] reads.
const POSTGRES_V2_PROPS_OBJECTS_SQL: &str = "SELECT c.relname::text, c.relkind::text,
            pg_catalog.obj_description(c.oid, 'pg_class') AS comment,
            CASE WHEN c.relkind IN ('v', 'm') THEN pg_get_viewdef(c.oid, true) END AS view_definition
     FROM pg_class c
     JOIN pg_namespace n ON n.oid = c.relnamespace
     WHERE n.nspname = $1
       AND c.relkind IN ('r', 'p', 'v', 'm')
       AND has_table_privilege(c.oid, 'SELECT')
       AND ($2::text IS NULL OR c.relname::text COLLATE \"C\" > $2::text)
     ORDER BY c.relname::text COLLATE \"C\"
     LIMIT $3";

/// [`POSTGRES_TABLE_COLUMNS_SQL`] for the tables `$2` (a text array); the table is column 8.
const POSTGRES_V2_PROPS_COLUMNS_SQL: &str = "SELECT a.attname,
            pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
            NOT a.attnotnull AS nullable,
            pg_get_expr(ad.adbin, ad.adrelid) AS default_value,
             a.attnum,
             a.attgenerated <> '' AS is_generated,
             a.attidentity <> '' OR COALESCE(pg_get_expr(ad.adbin, ad.adrelid) LIKE 'nextval(%', false) AS auto_increment,
             EXISTS (
                 SELECT 1 FROM pg_index idx
                 WHERE idx.indrelid = c.oid AND idx.indisprimary AND a.attnum = ANY(idx.indkey)
             ) AS is_primary_key,
             c.relname::text
     FROM pg_attribute a
     JOIN pg_class c ON c.oid = a.attrelid
     JOIN pg_namespace n ON n.oid = c.relnamespace
     LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
     WHERE n.nspname = $1
       AND c.relname::text = ANY($2::text[])
       AND c.relkind IN ('r', 'p', 'v', 'm')
       AND a.attnum > 0
       AND NOT a.attisdropped
      ORDER BY c.relname::text COLLATE \"C\", a.attnum";

/// [`POSTGRES_PROPS_CONSTRAINTS_SQL`] for the tables `$2`; the table is column 4.
const POSTGRES_V2_PROPS_CONSTRAINTS_SQL: &str = "SELECT con.conname::text,
            con.contype::text,
            ARRAY(SELECT att.attname::text
                  FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
                  JOIN pg_attribute att ON att.attrelid = con.conrelid AND att.attnum = k.attnum
                  ORDER BY k.ord) AS columns,
            pg_get_constraintdef(con.oid, true) AS definition,
            c.relname::text
     FROM pg_constraint con
     JOIN pg_class c ON c.oid = con.conrelid
     JOIN pg_namespace n ON n.oid = c.relnamespace
     WHERE n.nspname = $1
       AND c.relname::text = ANY($2::text[])
       AND con.contype IN ('p', 'u', 'c', 'x')
     ORDER BY c.relname::text COLLATE \"C\", con.contype <> 'p', con.conname";

/// [`POSTGRES_PROPS_FOREIGN_KEYS_SQL`] for the tables `$2`; the table is column 2.
const POSTGRES_V2_PROPS_FOREIGN_KEYS_SQL: &str = postgres_props_foreign_keys_sql!(
    "local_ns.nspname = $1 AND local_table.relname::text = ANY($2::text[])",
    "ORDER BY local_table.relname::text COLLATE \"C\", con.conname"
);

/// [`POSTGRES_PROPS_INDEXES_SQL`] for the tables `$2`; the table is column 7.
const POSTGRES_V2_PROPS_INDEXES_SQL: &str = "SELECT index_class.relname::text AS index_name,
            pg_get_indexdef(index_class.oid) AS definition,
            idx.indisunique AS is_unique,
            idx.indisprimary AS is_primary,
            am.amname::text AS method,
            ARRAY(SELECT pg_get_indexdef(idx.indexrelid, k, true)
                  FROM generate_series(1, idx.indnkeyatts::int) AS k
                  ORDER BY k) AS columns,
            EXISTS (SELECT 1 FROM pg_constraint pc
                    WHERE pc.conindid = idx.indexrelid AND pc.contype IN ('p', 'u', 'x')) AS backs_constraint,
            table_class.relname::text
     FROM pg_index idx
     JOIN pg_class table_class ON table_class.oid = idx.indrelid
     JOIN pg_namespace n ON n.oid = table_class.relnamespace
     JOIN pg_class index_class ON index_class.oid = idx.indexrelid
     JOIN pg_am am ON am.oid = index_class.relam
     WHERE n.nspname = $1
       AND table_class.relname::text = ANY($2::text[])
     ORDER BY table_class.relname::text COLLATE \"C\", index_class.relname";

/// [`POSTGRES_PROPS_COLUMN_COMMENTS_SQL`] for the tables `$2`; the table is column 2.
const POSTGRES_V2_PROPS_COLUMN_COMMENTS_SQL: &str = "SELECT a.attname::text,
            pg_catalog.col_description(a.attrelid, a.attnum) AS comment,
            c.relname::text
     FROM pg_attribute a
     JOIN pg_class c ON c.oid = a.attrelid
     JOIN pg_namespace n ON n.oid = c.relnamespace
     WHERE n.nspname = $1
       AND c.relname::text = ANY($2::text[])
       AND a.attnum > 0
       AND NOT a.attisdropped
       AND pg_catalog.col_description(a.attrelid, a.attnum) IS NOT NULL
     ORDER BY c.relname::text COLLATE \"C\", a.attnum";

/// The session settings every connection of the v2 driver gets, sent as `SET`s
/// right after the connection opens and before anything else runs on it (not as
/// startup `options`: poolers such as PgBouncer refuse that startup parameter; a
/// URI's own `options` is left untouched). The driver reads server text under
/// them: `extra_float_digits = 3` makes `real`/`double precision` text exact (it
/// is the default only from PostgreSQL 12), `DateStyle = ISO` and
/// `IntervalStyle = postgres` make dates, timestamps and intervals one parseable
/// form whatever the role or database default is (`DateStyle` keeps the server's
/// field order), `client_encoding = UTF8` is what tokio-postgres starts with.
pub(crate) const V2_SESSION_SETUP: &str = "SET extra_float_digits = 3; SET DateStyle = 'ISO'; SET IntervalStyle = 'postgres'; SET client_encoding = 'UTF8'";

/// The default database of a session and whether the server is openGauss, in one statement (the connect's one round trip for the
/// database name, which is also where the server says what it is: its `version()` starts with `(openGauss`).
async fn database_and_flavor(client: &Client) -> Result<(String, bool), String> {
    let row = client
        .query_one("SELECT current_database()::text, version()", &[])
        .await
        .map_err(|e| e.to_string())?;
    let version: String = catalog_cell(&row, 1)?;
    Ok((catalog_cell(&row, 0)?, version.to_ascii_lowercase().contains("opengauss")))
}

/// The same statements one by one: they put the settings back after user SQL
/// changed them (see the query layer), and a script can carry them between its own
/// statements.
pub(crate) const V2_SESSION_RESTORE: [&str; 4] = [
    "SET extra_float_digits = 3",
    "SET DateStyle = 'ISO'",
    "SET IntervalStyle = 'postgres'",
    "SET client_encoding = 'UTF8'",
];

impl PostgresConn {
    /// Opens the user session with typed connect errors (`connect.tls_*` and
    /// friends); [`PostgresConn::connect`] is the same minus the error codes.
    pub(crate) async fn v2_connect(uri: &str) -> Result<Self, engine_driver_kit::BackendError> {
        let (config, mut transport) = Transport::prepare(uri)?;
        // The session pins the address of a host name (see `Transport::connect_session`).
        let client = transport
            .connect_session(&config)
            .await
            .map_err(|error| transport.connect_error(&error))?;
        Self::v2_session_setup_on(&client)
            .await
            .map_err(engine_driver_kit::BackendError::new)?;
        let (default_database, open_gauss) = database_and_flavor(&client)
            .await
            .map_err(engine_driver_kit::BackendError::new)?;
        // From here on `info()` is this session's handshake, whatever connects later.
        transport.seal_session_info();
        Ok(Self {
            client: Arc::new(client),
            config,
            transport,
            default_database,
            database_clients: Mutex::new(HashMap::new()),
            mutation_lock: Mutex::new(()),
            connect_setup: Some(V2_SESSION_SETUP),
            quirks: ServerQuirks { open_gauss, ..ServerQuirks::default() },
        })
    }

    /// Sends [`V2_SESSION_SETUP`] on a client that just connected (see
    /// `run_connect_setup`: per-database clients get it there).
    async fn v2_session_setup_on(client: &Client) -> Result<(), String> {
        match client.batch_execute(V2_SESSION_SETUP).await {
            Err(error) if error.as_db_error().is_none() => Err(postgres_error_detail(&error)),
            _ => Ok(()),
        }
    }

    /// A second connection (the metadata connection) with this connection's
    /// configuration and **transport**: it shares the TLS pin and the session's
    /// TLS info instead of starting a fresh, unpinned `Transport`.
    pub(crate) async fn v2_reconnect(&self) -> Result<Self, String> {
        let client = self
            .transport
            .connect(&self.config)
            .await
            .map_err(|error| {
                format!("Postgres connect failed: {}", postgres_error_detail(&error))
            })?;
        Self::v2_session_setup_on(&client).await?;
        let default_database = current_database_for_client(&client).await?;
        Ok(Self {
            client: Arc::new(client),
            config: self.config.clone(),
            transport: self.transport.clone(),
            default_database,
            database_clients: Mutex::new(HashMap::new()),
            mutation_lock: Mutex::new(()),
            connect_setup: Some(V2_SESSION_SETUP),
            quirks: self.quirks(),
        })
    }

    /// The transport every client of this connection uses (the cancel side
    /// channel reuses it, so a cancel is encrypted exactly like the session).
    pub(crate) fn v2_transport(&self) -> Transport {
        self.transport.clone()
    }

    /// Negotiated TLS version/cipher and how far the server was verified;
    /// `None` when the session is not encrypted.
    pub(crate) fn v2_tls_info(&self) -> Option<super::pg_transport::TlsInfo> {
        self.transport.info()
    }

    /// The client for `db` (`""` = the connection's default database),
    /// connecting to that database on first use.
    pub(crate) async fn v2_client(&self, db: &str) -> Result<Arc<Client>, String> {
        self.client_for_database(db).await
    }

    /// One page (at most `limit` rows) of [`POSTGRES_V2_SCHEMA_COLUMNS_SQL`]: `(table, attnum,
    /// column)`, after `after` (a table and an `attnum`) when given.
    pub(crate) async fn v2_list_schema_columns_page(
        &self,
        db: &str,
        schema: &str,
        after: Option<(&str, i32)>,
        limit: i64,
    ) -> Result<Vec<(String, i32, SqlColumn)>, String> {
        if self.quirks().information_schema_catalog {
            let columns = self.simple_columns(db, schema, None).await?;
            return Ok(simple_columns_page(columns, after, usize::try_from(limit).unwrap_or(usize::MAX)));
        }
        let (table, ordinal) = match after {
            Some((table, ordinal)) => (Some(table), ordinal),
            None => (None, 0),
        };
        let rows = self
            .client_for_database(db)
            .await?
            .query(&*self.quirks().adapt(POSTGRES_V2_SCHEMA_COLUMNS_SQL), &[&schema, &table, &ordinal, &limit])
            .await
            .map_err(|error| postgres_error_detail(&error))?;
        rows.iter()
            .map(|row| {
                Ok((
                    catalog_cell(row, 0)?,
                    catalog_cell(row, 1)?,
                    SqlColumn {
                        name: catalog_cell(row, 2)?,
                        data_type: catalog_cell(row, 3)?,
                        nullable: catalog_cell(row, 4)?,
                        default_expression: catalog_cell(row, 5)?,
                        is_generated: Some(catalog_cell(row, 6)?),
                        auto_increment: Some(catalog_cell(row, 7)?),
                        primary_key: catalog_cell(row, 8)?,
                        comment: None,
                    },
                ))
            })
            .collect()
    }

    /// One page of the properties of the tables, views and materialized views of `schema`, in binary
    /// name order after `after` (see [`POSTGRES_V2_PROPS_OBJECTS_SQL`]): `(name, kind, properties)`
    /// of at most `limit` of them, and whether more follow. Six statements for the page, whatever
    /// its size. `references` and `triggers` are not read; a table's `ddl` is empty (it needs the
    /// triggers), a view's is what `table_properties` gives.
    pub(crate) async fn v2_schema_properties_page(
        &self,
        db: &str,
        schema: &str,
        after: Option<&str>,
        limit: i64,
    ) -> Result<(Vec<(String, SqlObjectKind, SqlTableProperties)>, bool), String> {
        if self.quirks().information_schema_catalog {
            return self.simple_schema_properties_page(db, schema, after, limit).await;
        }
        let client = self.client_for_database(db).await?;
        let fail = |error: tokio_postgres::Error| postgres_error_detail(&error);
        let mut objects = client
            .query(
                POSTGRES_V2_PROPS_OBJECTS_SQL,
                &[&schema, &after, &limit.saturating_add(1)],
            )
            .await
            .map_err(fail)?;
        let more = objects.len() as i64 > limit;
        objects.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        if objects.is_empty() {
            return Ok((Vec::new(), false));
        }
        let names: Vec<String> = objects
            .iter()
            .map(|row| catalog_cell(row, 0))
            .collect::<Result<_, String>>()?;
        let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&schema, &names];
        let props_columns_sql = self.quirks().adapt(POSTGRES_V2_PROPS_COLUMNS_SQL);
        let constraints_sql = self.quirks().adapt(POSTGRES_V2_PROPS_CONSTRAINTS_SQL);
        let foreign_keys_sql = self.quirks().adapt(POSTGRES_V2_PROPS_FOREIGN_KEYS_SQL);
        let (column_rows, constraint_rows, foreign_key_rows, index_rows, comment_rows) = tokio::try_join!(
            client.query(&*props_columns_sql, params),
            client.query(&*constraints_sql, params),
            client.query(&*foreign_keys_sql, params),
            client.query(POSTGRES_V2_PROPS_INDEXES_SQL, params),
            client.query(POSTGRES_V2_PROPS_COLUMN_COMMENTS_SQL, params),
        )
        .map_err(fail)?;

        // The rows of each statement are in name order: one pass each would do, a map is simpler.
        let mut comments: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for row in &comment_rows {
            comments
                .entry(catalog_cell(row, 2)?)
                .or_default()
                .push((catalog_cell(row, 0)?, catalog_cell(row, 1)?));
        }
        let mut found: HashMap<String, SqlTableProperties> = names
            .iter()
            .map(|name| {
                let empty = SqlTableProperties {
                    columns: Vec::new(),
                    constraints: Vec::new(),
                    foreign_keys: Vec::new(),
                    indexes: Vec::new(),
                    references: Vec::new(),
                    triggers: Vec::new(),
                    ddl: String::new(),
                };
                (name.clone(), empty)
            })
            .collect();
        let none = Vec::new();
        for row in &column_rows {
            let table: String = catalog_cell(row, 8)?;
            let column = postgres_column_from_row(row, comments.get(&table).unwrap_or(&none))?;
            if let Some(properties) = found.get_mut(&table) {
                properties.columns.push(column);
            }
        }
        for row in &constraint_rows {
            let table: String = catalog_cell(row, 4)?;
            if let Some(properties) = found.get_mut(&table) {
                properties.constraints.push(postgres_constraint_from_row(row)?);
            }
        }
        for row in &foreign_key_rows {
            let table: String = catalog_cell(row, 2)?;
            if let Some(properties) = found.get_mut(&table) {
                properties.foreign_keys.push(postgres_foreign_key_from_row(row)?);
            }
        }
        for row in &index_rows {
            let table: String = catalog_cell(row, 7)?;
            if let Some(properties) = found.get_mut(&table) {
                properties.indexes.push(postgres_index_from_row(row)?);
            }
        }
        let mut page = Vec::with_capacity(objects.len());
        for row in &objects {
            let name: String = catalog_cell(row, 0)?;
            let relkind: String = catalog_cell(row, 1)?;
            let table_comment: Option<String> = catalog_cell(row, 2)?;
            let view_definition: Option<String> = catalog_cell(row, 3)?;
            let (Some(kind), Some(mut properties)) =
                (SqlObjectKind::from_postgres_relkind(&relkind), found.remove(&name))
            else {
                continue;
            };
            if matches!(relkind.as_str(), "v" | "m") {
                properties.ddl = build_postgres_view_ddl(
                    schema,
                    &name,
                    relkind == "m",
                    view_definition.as_deref().unwrap_or_default(),
                    &properties.indexes,
                    table_comment.as_deref(),
                );
            }
            page.push((name, kind, properties));
        }
        Ok((page, more))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn v2_list_objects_page(
        &self,
        db: &str,
        schema: &str,
        filter: Option<&str>,
        relkind: Option<&str>,
        exclude_partitions: bool,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<(SqlObject, Option<String>)>, String> {
        if self.quirks().information_schema_catalog {
            let objects = self.simple_objects(db, schema).await?;
            let (offset, limit) = (usize::try_from(offset).unwrap_or(usize::MAX), usize::try_from(limit).unwrap_or(usize::MAX));
            return Ok(simple_objects_page(objects, filter, relkind, offset, limit));
        }
        let pattern = filter
            .filter(|filter| !filter.is_empty())
            .map(pg_like_contains_pattern);
        let rows = self
            .client_for_database(db)
            .await?
            .query(
                &*self.quirks().adapt(POSTGRES_V2_OBJECTS_PAGE_SQL),
                &[&schema, &pattern, &limit, &offset, &relkind, &exclude_partitions],
            )
            .await
            .map_err(|error| postgres_error_detail(&error))?;
        // An object whose name cannot be read is an error naming the problem, never a
        // panic and never a table silently missing from the list.
        let mut objects = Vec::with_capacity(rows.len());
        for row in &rows {
            let name: String = catalog_cell(row, 0)?;
            let relkind: String = catalog_cell(row, 1)?;
            // The comment of `COMMENT ON TABLE`, listed with the table: no query per table.
            let comment: Option<String> = row.try_get(2).map_err(|error| postgres_error_detail(&error))?;
            objects.extend(
                SqlObjectKind::from_postgres_relkind(&relkind)
                    .map(|kind| (SqlObject { name, kind }, comment.filter(|text| !text.is_empty()))),
            );
        }
        Ok(objects)
    }
}

impl PostgresConn {
    /// [`Self::v2_schema_properties_page`] for a server whose catalog is read from `information_schema`: the objects of the schema in
    /// binary name order after `after`, `limit` of them, each with its columns and a `CREATE` of them.
    async fn simple_schema_properties_page(
        &self,
        db: &str,
        schema: &str,
        after: Option<&str>,
        limit: i64,
    ) -> Result<(Vec<(String, SqlObjectKind, SqlTableProperties)>, bool), String> {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let mut objects = self.simple_objects(db, schema).await?;
        objects.sort_by(|a, b| a.0.cmp(&b.0));
        objects.retain(|(name, _)| after.is_none_or(|after| name.as_str() > after));
        let more = objects.len() > limit;
        objects.truncate(limit);
        let mut columns: HashMap<String, Vec<SqlColumn>> = HashMap::new();
        for (table, _, column) in self.simple_columns(db, schema, None).await? {
            columns.entry(table).or_default().push(column);
        }
        let page = objects
            .into_iter()
            .filter_map(|(name, relkind)| {
                let kind = SqlObjectKind::from_postgres_relkind(relkind)?;
                let columns = columns.remove(&name).unwrap_or_default();
                let ddl = if relkind == "r" {
                    build_postgres_table_ddl(schema, &name, &columns, &[], &[], &[], &[], None, &[])
                } else {
                    String::new()
                };
                let properties = SqlTableProperties {
                    columns,
                    constraints: Vec::new(),
                    foreign_keys: Vec::new(),
                    indexes: Vec::new(),
                    references: Vec::new(),
                    triggers: Vec::new(),
                    ddl,
                };
                Some((name, kind, properties))
            })
            .collect();
        Ok((page, more))
    }
}

/// Whether a `table_properties` error means "no such table or view".
pub(crate) fn v2_is_not_found(message: &str) -> bool {
    message.starts_with(TABLE_NOT_FOUND_PREFIX)
}

/// `CREATE DATABASE` for a validated name (the statement the native engine runs).
pub(crate) fn v2_create_database_sql(name: &str) -> Result<String, String> {
    create_database_sql(name)
}

/// Server message with severity, detail and hint (`tokio_postgres::Error`'s own
/// `Display` prints just "db error" for server-side failures).
pub(crate) fn v2_error_detail(error: &tokio_postgres::Error) -> String {
    match error.as_db_error() {
        Some(db) => {
            let mut message = db.to_string();
            if let Some(detail) = db.detail() {
                message.push_str(&format!(" | detail: {detail}"));
            }
            if let Some(hint) = db.hint() {
                message.push_str(&format!(" | hint: {hint}"));
            }
            message
        }
        None => error.to_string(),
    }
}

#[cfg(test)]
mod open_gauss_tests {
    use super::*;

    /// The statements of the v2 driver that name what openGauss lacks are written the way it has them; a real PostgreSQL's are
    /// the very strings it always got (no copy is made).
    #[test]
    fn opengauss_gets_the_v2_catalog_statements_it_can_run() {
        let plain = ServerQuirks::default();
        let og = ServerQuirks { open_gauss: true, ..plain };
        for sql in [
            POSTGRES_V2_OBJECTS_PAGE_SQL,
            POSTGRES_V2_SCHEMA_COLUMNS_SQL,
            POSTGRES_V2_PROPS_COLUMNS_SQL,
            POSTGRES_V2_PROPS_CONSTRAINTS_SQL,
            POSTGRES_V2_PROPS_FOREIGN_KEYS_SQL,
        ] {
            assert!(matches!(plain.adapt(sql), std::borrow::Cow::Borrowed(same) if std::ptr::eq(same, sql)), "PostgreSQL: {sql}");
            let adapted = og.adapt(sql);
            for missing in ["relispartition", "attgenerated", "attidentity", "WITH ORDINALITY"] {
                assert!(!adapted.contains(missing), "{missing} left in {adapted}");
            }
        }
        assert!(og.adapt(POSTGRES_V2_OBJECTS_PAGE_SQL).contains("OR true)"));
        assert!(og.adapt(POSTGRES_V2_PROPS_COLUMNS_SQL).contains("COALESCE(ad.adgencol = 's', false) AS is_generated"));
    }
}
