//! Ready-made fixtures for PostgreSQL, MySQL/MariaDB, SQLite, DuckDB, ClickHouse, SQL Server, Oracle, IBM Db2, Firebird, Trino,
//! Cassandra, Elasticsearch and OpenSearch, and DynamoDB.

use crate::fixture::{MutationTarget, Scratch, SqlFixture};
use engine_driver_api::sql::SqlObjectRef;
use serde_json::{json, Value};

/// PostgreSQL: the scratch is a schema in the connection's database.
#[derive(Debug, Default, Clone, Copy)]
pub struct PostgresFixture;

impl SqlFixture for PostgresFixture {
    fn label(&self) -> &str {
        "postgresql"
    }
    fn driver_id(&self) -> &str {
        "postgresql"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        true
    }
    fn current_database_query(&self) -> String {
        "SELECT current_database()".into()
    }
    fn create_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("CREATE SCHEMA {}", scratch.name)]
    }
    fn drop_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("DROP SCHEMA IF EXISTS {} CASCADE", scratch.name)]
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        let s = &scratch.name;
        vec![
            format!("CREATE TABLE {s}.items (tenant INT NOT NULL, id INT NOT NULL, name VARCHAR(100) NULL, qty INT NULL, PRIMARY KEY (tenant, id))"),
            format!("CREATE TABLE {s}.refs (id INT PRIMARY KEY, tenant INT NOT NULL, item_id INT NOT NULL, FOREIGN KEY (tenant, item_id) REFERENCES {s}.items (tenant, id))"),
            format!("CREATE TABLE {s}.notes (owner VARCHAR(20) NULL, body VARCHAR(50) NULL)"),
            format!("CREATE TABLE {s}.dups (k INT, v INT)"),
        ]
    }
    fn table(&self, scratch: &Scratch, table: &str) -> String {
        format!("{}.{table}", scratch.name)
    }
    fn numbers(&self, n: u64) -> String {
        format!("SELECT g AS n FROM generate_series(1, {n}) AS g ORDER BY g")
    }
    fn slow_query(&self, seconds: u32) -> String {
        format!("SELECT pg_sleep({seconds})")
    }
    fn backend_id_query(&self) -> String {
        "SELECT pg_backend_pid()".into()
    }
    fn interrupt_backend_statement(&self, id: &str) -> String {
        format!("SELECT pg_cancel_backend({id})")
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        vec![
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 1, 'w1', 1)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 2, 'w2', 2)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 3, 'w3', 3)"),
        ]
    }
    fn write_returning_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        vec![
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (8, 1, 'r1', 1) RETURNING tenant, id"),
            format!("WITH ins AS (INSERT INTO {t} (tenant, id, name, qty) VALUES (8, 2, 'r2', 2) RETURNING tenant, id) SELECT * FROM ins"),
        ]
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!("GRANT SELECT ON {} TO PUBLIC", self.table(scratch, "items"))
    }
    fn returning_write(&self, scratch: &Scratch, tenant: u32) -> Option<String> {
        let t = self.table(scratch, "items");
        Some(format!(
            "INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 1, 'a', 1), ({tenant}, 2, 'b', 2), ({tenant}, 3, 'c', 3) RETURNING tenant, id"
        ))
    }
    fn nested_with_delete_statement(&self, scratch: &Scratch) -> Option<String> {
        let t = self.table(scratch, "items");
        Some(format!(
            "WITH x AS (WITH y AS (SELECT 1 AS one) DELETE FROM {t} RETURNING tenant) SELECT * FROM x"
        ))
    }
    fn nested_with_variants(&self, scratch: &Scratch) -> Vec<(String, bool)> {
        let t = self.table(scratch, "items");
        let recursive =
            "WITH RECURSIVE y(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM y WHERE n < 3)";
        let insert = |tenant: u32| {
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 1, 'n', 1) RETURNING tenant")
        };
        vec![
            (format!("WITH x AS ({recursive} SEARCH DEPTH FIRST BY n SET ord DELETE FROM {t} RETURNING tenant) SELECT * FROM x"), true),
            (format!("WITH x AS ({recursive} CYCLE n SET is_cycle USING path DELETE FROM {t} RETURNING tenant) SELECT * FROM x"), true),
            (format!("WITH x AS ({recursive} SEARCH DEPTH FIRST BY n SET ord {}) SELECT * FROM x", insert(50)), false),
            (format!("WITH x AS ({recursive} CYCLE n SET is_cycle USING path {}) SELECT * FROM x", insert(51)), false),
        ]
    }
    fn bulk_object_statements(&self, scratch: &Scratch, count: u32) -> Option<Vec<String>> {
        let s = &scratch.name;
        // Two batches keep each transaction under the lock-table limit.
        let half = count / 2;
        Some(vec![
            format!("DO $$ BEGIN FOR i IN 1..{half} LOOP EXECUTE format('CREATE TABLE {s}.b%s (c int)', i); END LOOP; END $$"),
            format!("DO $$ BEGIN FOR i IN {}..{count} LOOP EXECUTE format('CREATE TABLE {s}.b%s (c int)', i); END LOOP; END $$", half + 1),
        ])
    }
    fn bulk_object_cleanup(&self, scratch: &Scratch, count: u32) -> Vec<String> {
        let s = &scratch.name;
        (1..=count)
            .step_by(1000)
            .map(|from| {
                let to = (from + 999).min(count);
                format!("DO $$ BEGIN FOR i IN {from}..{to} LOOP EXECUTE format('DROP TABLE IF EXISTS {s}.b%s', i); END LOOP; END $$")
            })
            .collect()
    }
    fn slow_mutation_setup(&self, scratch: &Scratch, _uri: &str) -> Option<Vec<String>> {
        let s = &scratch.name;
        Some(vec![
            format!("CREATE TABLE {s}.slow (id INT)"),
            format!("CREATE FUNCTION {s}.slow_trigger() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(20); RETURN NEW; END $$"),
            format!("CREATE TRIGGER slow_insert BEFORE INSERT ON {s}.slow FOR EACH ROW EXECUTE FUNCTION {s}.slow_trigger()"),
        ])
    }
    fn zero_row_insert_setup(&self, scratch: &Scratch) -> Option<Vec<String>> {
        let s = &scratch.name;
        Some(vec![
            format!("CREATE TABLE {s}.swallow (id INT)"),
            format!("CREATE RULE swallow_ignore AS ON INSERT TO {s}.swallow DO INSTEAD NOTHING"),
        ])
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.database,
            "payload": {"database": scratch.database, "schema": scratch.name},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.database.clone()),
            schema: Some(scratch.name.clone()),
            object: table.into(),
        }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: None,
            object: table.into(),
            identity: json!({"schema": scratch.name}),
        }
    }
    fn drop_database(&self, name: &str) -> Vec<String> {
        vec![format!("DROP DATABASE IF EXISTS {name}")]
    }
}

/// MySQL and MariaDB: the scratch is a database.
#[derive(Debug, Clone, Copy)]
pub struct MysqlFixture {
    /// MariaDB instead of MySQL (own driver id, statement time limit syntax,
    /// `INSERT ... RETURNING`).
    pub mariadb: bool,
}

impl MysqlFixture {
    pub const MYSQL: Self = Self { mariadb: false };
    pub const MARIADB: Self = Self { mariadb: true };

    /// The user of a `scheme://user:password@host/...` URI (`tablex` if absent).
    fn uri_user(uri: &str) -> &str {
        uri.split_once("://")
            .and_then(|(_, rest)| rest.rsplit_once('@'))
            .map_or("tablex", |(userinfo, _)| {
                userinfo.split_once(':').map_or(userinfo, |(user, _)| user)
            })
    }

    /// A derived table of 1 000 000 rows `n` = 1..=1000000 (digit-table cross
    /// join: works with any recursion limit); the caller adds the alias.
    fn million() -> &'static str {
        "(SELECT a.d + 10 * b.d + 100 * c.d + 1000 * d.d + 10000 * e.d + 100000 * f.d + 1 AS n \
         FROM (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) a, \
         (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) b, \
         (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) c, \
         (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) d, \
         (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) e, \
         (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) f)"
    }
}

impl SqlFixture for MysqlFixture {
    fn label(&self) -> &str {
        if self.mariadb {
            "mariadb"
        } else {
            "mysql"
        }
    }
    fn driver_id(&self) -> &str {
        self.label()
    }
    fn identifier_quote(&self) -> &str {
        "`"
    }
    fn supports_schemas(&self) -> bool {
        false
    }
    fn admin_uri(&self, uri: &str) -> Option<String> {
        // The test containers' root account (password `tablex`), unless overridden.
        let var = if self.mariadb {
            "TABLEX_TEST_MARIADB_ROOT_URI"
        } else {
            "TABLEX_TEST_MYSQL_ROOT_URI"
        };
        std::env::var(var).ok().or_else(|| {
            let (scheme, rest) = uri.split_once("://")?;
            let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
            Some(format!("{scheme}://root:tablex@{host}"))
        })
    }
    fn admin_setup(&self, uri: &str) -> Vec<String> {
        let user = uri
            .split_once("://")
            .and_then(|(_, rest)| rest.rsplit_once('@'))
            .map_or("tablex", |(userinfo, _)| {
                userinfo.split_once(':').map_or(userinfo, |(user, _)| user)
            });
        ["cf", "cfdb", "cfconfirm"]
            .iter()
            .map(|prefix| format!("GRANT ALL PRIVILEGES ON `{prefix}\\_%`.* TO '{user}'@'%'"))
            .collect()
    }
    fn current_database_query(&self) -> String {
        "SELECT DATABASE()".into()
    }
    fn create_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("CREATE DATABASE {}", scratch.name)]
    }
    fn drop_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("DROP DATABASE IF EXISTS {}", scratch.name)]
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        let s = &scratch.name;
        vec![
            format!("CREATE TABLE {s}.items (tenant INT NOT NULL, id INT NOT NULL, name VARCHAR(100) NULL, qty INT NULL, PRIMARY KEY (tenant, id)) ENGINE=InnoDB"),
            format!("CREATE TABLE {s}.refs (id INT PRIMARY KEY, tenant INT NOT NULL, item_id INT NOT NULL, FOREIGN KEY (tenant, item_id) REFERENCES {s}.items (tenant, id)) ENGINE=InnoDB"),
            format!("CREATE TABLE {s}.notes (owner VARCHAR(20) NULL, body VARCHAR(50) NULL) ENGINE=InnoDB"),
            format!("CREATE TABLE {s}.dups (k INT, v INT) ENGINE=InnoDB"),
        ]
    }
    fn table(&self, scratch: &Scratch, table: &str) -> String {
        format!("{}.{table}", scratch.name)
    }
    fn numbers(&self, n: u64) -> String {
        format!(
            "SELECT n FROM {} AS m WHERE n <= {n} ORDER BY n",
            Self::million()
        )
    }
    fn slow_query(&self, seconds: u32) -> String {
        // `SLEEP()` returns 1 instead of failing when interrupted, so burn CPU in
        // a join instead, bounded on the server by `seconds`.
        let join = format!(
            "SELECT COUNT(*) FROM {} AS x, {} AS y",
            Self::million(),
            Self::million()
        );
        if self.mariadb {
            format!("SET STATEMENT max_statement_time={seconds} FOR {join}")
        } else {
            let millis = u64::from(seconds) * 1000;
            join.replacen(
                "SELECT",
                &format!("SELECT /*+ MAX_EXECUTION_TIME({millis}) */"),
                1,
            )
        }
    }
    fn backend_id_query(&self) -> String {
        "SELECT CONNECTION_ID()".into()
    }
    fn interrupt_backend_statement(&self, id: &str) -> String {
        format!("KILL QUERY {id}")
    }
    fn begin(&self) -> &str {
        "START TRANSACTION"
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        vec![
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 1, 'w1', 1)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 2, 'w2', 2)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 3, 'w3', 3)"),
        ]
    }
    fn write_returning_statements(&self, scratch: &Scratch) -> Vec<String> {
        if !self.mariadb {
            return Vec::new();
        }
        let t = self.table(scratch, "items");
        vec![format!(
            "INSERT INTO {t} (tenant, id, name, qty) VALUES (8, 1, 'r1', 1) RETURNING tenant, id"
        )]
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!(
            "GRANT SELECT ON {} TO 'cf_nobody'@'localhost'",
            self.table(scratch, "items")
        )
    }
    fn returning_write(&self, scratch: &Scratch, tenant: u32) -> Option<String> {
        let t = self.table(scratch, "items");
        let insert = format!(
            "INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 1, 'a', 1), ({tenant}, 2, 'b', 2), ({tenant}, 3, 'c', 3)"
        );
        Some(if self.mariadb {
            format!("{insert} RETURNING tenant, id")
        } else {
            // MySQL has no RETURNING: a script whose last statement selects.
            format!("{insert}; SELECT tenant, id FROM {t} WHERE tenant = {tenant} ORDER BY id")
        })
    }
    fn bulk_object_statements(&self, scratch: &Scratch, count: u32) -> Option<Vec<String>> {
        let s = &scratch.name;
        // MEMORY tables are created in microseconds (InnoDB would take minutes).
        Some(vec![
            format!("CREATE PROCEDURE {s}.cf_fill() BEGIN DECLARE i INT DEFAULT 0; WHILE i < {count} DO SET @cf_sql = CONCAT('CREATE TABLE {s}.b', i, ' (c INT) ENGINE=MEMORY'); PREPARE cf_st FROM @cf_sql; EXECUTE cf_st; DEALLOCATE PREPARE cf_st; SET i = i + 1; END WHILE; END"),
            format!("CALL {s}.cf_fill()"),
        ])
    }
    fn slow_mutation_setup_as_admin(&self) -> bool {
        true
    }
    fn slow_mutation_setup(&self, scratch: &Scratch, uri: &str) -> Option<Vec<String>> {
        let s = &scratch.name;
        let user = Self::uri_user(uri);
        // A loop interrupts with ER_QUERY_INTERRUPTED (SLEEP() would just return
        // 1); it ends by itself after 20 s. Creating triggers needs SUPER on
        // servers with binary logging, so this runs as administrator (the trigger
        // is defined as the test user, so the driver may `KILL QUERY` it).
        Some(vec![
            format!("CREATE TABLE {s}.slow (id INT) ENGINE=InnoDB"),
            format!("CREATE DEFINER = '{user}'@'%' TRIGGER {s}.slow_insert BEFORE INSERT ON {s}.slow FOR EACH ROW BEGIN DECLARE i BIGINT DEFAULT 0; DECLARE t DATETIME DEFAULT SYSDATE(); WHILE TIMESTAMPDIFF(SECOND, t, SYSDATE()) < 20 DO SET i = i + 1; END WHILE; END"),
        ])
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.name,
            "payload": {"database": scratch.name},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.name.clone()),
            schema: None,
            object: table.into(),
        }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: Some(scratch.name.clone()),
            object: table.into(),
            identity: json!({}),
        }
    }
    fn drop_database(&self, name: &str) -> Vec<String> {
        vec![format!("DROP DATABASE IF EXISTS {name}")]
    }
}

/// SQLite: one database file, no schemas; the scratch is just the four tables
/// (dropped afterwards). The connection URI must point at a *file* (the suite
/// opens several connections, which an in-memory database cannot share).
#[derive(Debug, Default, Clone, Copy)]
pub struct SqliteFixture;

impl SqlFixture for SqliteFixture {
    fn label(&self) -> &str {
        "sqlite"
    }
    fn driver_id(&self) -> &str {
        "sqlite"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        false
    }
    /// Not applicable: a SQLite database is a file, there is no `CREATE DATABASE`.
    fn supports_create_database(&self) -> bool {
        false
    }
    /// Not applicable: there is no SQL to interrupt another connection's statement
    /// (`sqlite3_interrupt` is a C API on the connection that runs it).
    fn supports_external_interrupt(&self) -> bool {
        false
    }
    fn current_database_query(&self) -> String {
        "SELECT 'main'".into()
    }
    fn create_scratch(&self, _: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn drop_scratch(&self, _: &Scratch) -> Vec<String> {
        ["swallow", "slow", "refs", "items", "notes", "dups"]
            .iter()
            .map(|table| format!("DROP TABLE IF EXISTS {table}"))
            .collect()
    }
    fn create_tables(&self, _: &Scratch) -> Vec<String> {
        vec![
            "CREATE TABLE items (tenant INT NOT NULL, id INT NOT NULL, name VARCHAR(100) NULL, qty INT NULL, PRIMARY KEY (tenant, id))".into(),
            "CREATE TABLE refs (id INT PRIMARY KEY, tenant INT NOT NULL, item_id INT NOT NULL, FOREIGN KEY (tenant, item_id) REFERENCES items (tenant, id))".into(),
            "CREATE TABLE notes (owner VARCHAR(20) NULL, body VARCHAR(50) NULL)".into(),
            "CREATE TABLE dups (k INT, v INT)".into(),
        ]
    }
    fn table(&self, _: &Scratch, table: &str) -> String {
        table.into()
    }
    fn numbers(&self, n: u64) -> String {
        format!(
            "WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < {n}) \
             SELECT n FROM s ORDER BY n"
        )
    }
    fn slow_query(&self, seconds: u32) -> String {
        // A counting CTE of `seconds` x 20M rows: interruptible by
        // `sqlite3_interrupt`, and finite on its own (about `seconds` s).
        let rows = u64::from(seconds) * 20_000_000;
        format!(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {rows}) \
             SELECT count(*) FROM c"
        )
    }
    fn backend_id_query(&self) -> String {
        "SELECT 1".into()
    }
    fn interrupt_backend_statement(&self, _: &str) -> String {
        "SELECT 1".into()
    }
    fn write_statements(&self, _: &Scratch) -> Vec<String> {
        vec![
            "INSERT INTO items (tenant, id, name, qty) VALUES (9, 1, 'w1', 1)".into(),
            "INSERT INTO items (tenant, id, name, qty) VALUES (9, 2, 'w2', 2)".into(),
            "INSERT INTO items (tenant, id, name, qty) VALUES (9, 3, 'w3', 3)".into(),
        ]
    }
    fn write_returning_statements(&self, _: &Scratch) -> Vec<String> {
        vec![
            "INSERT INTO items (tenant, id, name, qty) VALUES (8, 1, 'r1', 1) RETURNING tenant, id"
                .into(),
        ]
    }
    fn grant_statement(&self, _: &Scratch) -> String {
        "GRANT SELECT ON items TO nobody".into()
    }
    fn slow_mutation_setup(&self, _: &Scratch, _uri: &str) -> Option<Vec<String>> {
        Some(vec![
            "CREATE TABLE slow (id INT)".into(),
            "CREATE TRIGGER slow_insert BEFORE INSERT ON slow BEGIN SELECT count(*) FROM (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 400000000) SELECT x FROM c); END".into(),
        ])
    }
    fn bulk_object_statements(&self, _: &Scratch, count: u32) -> Option<Vec<String>> {
        // One transaction: thousands of CREATE TABLEs would otherwise each sync.
        let mut statements = vec!["BEGIN".to_owned()];
        statements.extend((1..=count).map(|i| format!("CREATE TABLE b{i} (c INT)")));
        statements.push("COMMIT".into());
        Some(statements)
    }
    fn bulk_object_cleanup(&self, _: &Scratch, count: u32) -> Vec<String> {
        let mut statements = vec!["BEGIN".to_owned()];
        statements.extend((1..=count).map(|i| format!("DROP TABLE IF EXISTS b{i}")));
        statements.push("COMMIT".into());
        statements
    }
    fn returning_write(&self, _: &Scratch, tenant: u32) -> Option<String> {
        Some(format!(
            "INSERT INTO items (tenant, id, name, qty) VALUES ({tenant}, 1, 'a', 1), ({tenant}, 2, 'b', 2), ({tenant}, 3, 'c', 3) RETURNING tenant, id"
        ))
    }
    fn zero_row_insert_setup(&self, _: &Scratch) -> Option<Vec<String>> {
        Some(vec![
            "CREATE TABLE swallow (id INT)".into(),
            "CREATE TRIGGER swallow_ignore BEFORE INSERT ON swallow BEGIN SELECT RAISE(IGNORE); END"
                .into(),
        ])
    }
    fn navigator_tables_request(&self, _: &Scratch) -> Value {
        json!({
            "parent": "database:main",
            "database": "main",
            "payload": {"database": "main"},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, _: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some("main".into()),
            schema: None,
            object: table.into(),
        }
    }
    fn mutation_target(&self, _: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: None,
            object: table.into(),
            identity: json!({}),
        }
    }
    fn drop_database(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

/// DuckDB: the scratch is a schema in the file's database. The connection URI must point at a
/// *file* (the suite opens several connections; each `:memory:` connection is its own database).
/// Applies in full except what DuckDB has no SQL for: `CREATE DATABASE`, interrupting another
/// session, triggers (so no slow or zero-row mutation can be set up), data-modifying CTEs, and
/// joining a user transaction after a failed statement (it aborts the whole transaction, and
/// there are no savepoints to undo only that statement).
#[derive(Debug, Default, Clone, Copy)]
pub struct DuckdbFixture;

impl SqlFixture for DuckdbFixture {
    fn label(&self) -> &str {
        "duckdb"
    }
    fn driver_id(&self) -> &str {
        "duckdb"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        true
    }
    fn supports_create_database(&self) -> bool {
        false
    }
    fn supports_external_interrupt(&self) -> bool {
        false
    }
    fn supports_transactions(&self) -> bool {
        false
    }
    fn current_database_query(&self) -> String {
        "SELECT current_database()".into()
    }
    fn create_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("CREATE SCHEMA {}", scratch.name)]
    }
    fn drop_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("DROP SCHEMA IF EXISTS {} CASCADE", scratch.name)]
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        let s = &scratch.name;
        vec![
            format!("CREATE TABLE {s}.items (tenant INT NOT NULL, id INT NOT NULL, name VARCHAR(100) NULL, qty INT NULL, PRIMARY KEY (tenant, id))"),
            format!("CREATE TABLE {s}.refs (id INT PRIMARY KEY, tenant INT NOT NULL, item_id INT NOT NULL, FOREIGN KEY (tenant, item_id) REFERENCES {s}.items (tenant, id))"),
            format!("CREATE TABLE {s}.notes (owner VARCHAR(20) NULL, body VARCHAR(50) NULL)"),
            format!("CREATE TABLE {s}.dups (k INT, v INT)"),
        ]
    }
    fn table(&self, scratch: &Scratch, table: &str) -> String {
        format!("{}.{table}", scratch.name)
    }
    fn numbers(&self, n: u64) -> String {
        format!("SELECT i AS n FROM range(1, {n} + 1) t(i) ORDER BY n")
    }
    fn slow_query(&self, seconds: u32) -> String {
        // A cross join of two ranges: about half a billion pairs a second on a desktop, so
        // `seconds` s; interruptible, and finite on its own.
        let side = (f64::from(seconds).sqrt() * 23_000.0) as u64;
        format!("SELECT sum(a.range * b.range) FROM range({side}) a, range({side}) b")
    }
    fn backend_id_query(&self) -> String {
        "SELECT 1".into()
    }
    fn interrupt_backend_statement(&self, _: &str) -> String {
        "SELECT 1".into()
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let items = self.table(scratch, "items");
        (1..=3)
            .map(|i| format!("INSERT INTO {items} (tenant, id, name, qty) VALUES (9, {i}, 'w{i}', {i})"))
            .collect()
    }
    fn write_returning_statements(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!(
            "INSERT INTO {} (tenant, id, name, qty) VALUES (8, 1, 'r1', 1) RETURNING tenant, id",
            self.table(scratch, "items")
        )]
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!("GRANT SELECT ON {} TO nobody", self.table(scratch, "items"))
    }
    fn bulk_object_statements(&self, scratch: &Scratch, count: u32) -> Option<Vec<String>> {
        let mut statements = vec!["BEGIN".to_owned()];
        statements.extend((1..=count).map(|i| format!("CREATE TABLE {}.b{i} (c INT)", scratch.name)));
        statements.push("COMMIT".into());
        Some(statements)
    }
    fn returning_write(&self, scratch: &Scratch, tenant: u32) -> Option<String> {
        Some(format!(
            "INSERT INTO {} (tenant, id, name, qty) VALUES ({tenant}, 1, 'a', 1), ({tenant}, 2, 'b', 2), ({tenant}, 3, 'c', 3) RETURNING tenant, id",
            self.table(scratch, "items")
        ))
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.database,
            "payload": {"database": scratch.database, "schema": scratch.name},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.database.clone()),
            schema: Some(scratch.name.clone()),
            object: table.into(),
        }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: None,
            object: table.into(),
            identity: json!({"schema": scratch.name}),
        }
    }
    fn drop_database(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

/// ClickHouse: the scratch is a database. There are no transactions, foreign
/// keys or data-modifying CTEs; `items` is created with the block-number column
/// lightweight `UPDATE` needs, and `notes`/`dups` have a sorting key because
/// the driver edits rows only in MergeTree tables that have one.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClickHouseFixture;

impl SqlFixture for ClickHouseFixture {
    fn label(&self) -> &str {
        "clickhouse"
    }
    fn driver_id(&self) -> &str {
        "clickhouse"
    }
    fn identifier_quote(&self) -> &str {
        "`"
    }
    fn supports_schemas(&self) -> bool {
        false
    }
    fn supports_transactions(&self) -> bool {
        false
    }
    fn supports_foreign_keys(&self) -> bool {
        false
    }
    fn delete_all(&self, table: &str) -> String {
        format!("TRUNCATE TABLE {table}")
    }
    fn current_database_query(&self) -> String {
        "SELECT currentDatabase()".into()
    }
    fn create_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("CREATE DATABASE {}", scratch.name)]
    }
    fn drop_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("DROP DATABASE IF EXISTS {} SYNC", scratch.name)]
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        let s = &scratch.name;
        vec![
            format!("CREATE TABLE {s}.items (tenant Int32, id Int32, name Nullable(String), qty Nullable(Int32)) ENGINE = MergeTree ORDER BY (tenant, id) SETTINGS enable_block_number_column = 1, enable_block_offset_column = 1"),
            format!("CREATE TABLE {s}.refs (id Int32, tenant Int32, item_id Int32) ENGINE = MergeTree ORDER BY id"),
            format!("CREATE TABLE {s}.notes (owner Nullable(String), body Nullable(String)) ENGINE = MergeTree ORDER BY owner SETTINGS allow_nullable_key = 1"),
            format!("CREATE TABLE {s}.dups (k Int32, v Int32) ENGINE = MergeTree ORDER BY k"),
        ]
    }
    fn table(&self, scratch: &Scratch, table: &str) -> String {
        format!("{}.{table}", scratch.name)
    }
    fn numbers(&self, n: u64) -> String {
        format!("SELECT number + 1 AS n FROM numbers({n}) ORDER BY n")
    }
    fn slow_query(&self, seconds: u32) -> String {
        // A scan that cannot finish in time and prints nothing until it does;
        // the server stops it after `seconds` on its own.
        format!(
            "SELECT count() FROM numbers(1000000000000) WHERE cityHash64(number) % 1000003 = 7 \
             SETTINGS max_execution_time = {seconds}, max_threads = 2"
        )
    }
    /// The connection's query-id token: every query id of one connection is
    /// `tablex-<token>-<operation>-<statement>`.
    fn backend_id_query(&self) -> String {
        "SELECT splitByChar('-', queryID())[2]".into()
    }
    fn interrupt_backend_statement(&self, id: &str) -> String {
        format!("KILL QUERY WHERE startsWith(query_id, 'tablex-{id}-')")
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        vec![
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 1, 'w1', 1)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 2, 'w2', 2)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 3, 'w3', 3)"),
        ]
    }
    /// No `INSERT ... RETURNING` and no data-modifying CTE.
    fn write_returning_statements(&self, _: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!("GRANT SELECT ON {} TO cf_nobody", self.table(scratch, "items"))
    }
    fn returning_write(&self, scratch: &Scratch, tenant: u32) -> Option<String> {
        let t = self.table(scratch, "items");
        Some(format!(
            "INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 1, 'a', 1), ({tenant}, 2, 'b', 2), ({tenant}, 3, 'c', 3); \
             SELECT tenant, id FROM {t} WHERE tenant = {tenant} ORDER BY id"
        ))
    }
    fn bulk_object_statements(&self, scratch: &Scratch, count: u32) -> Option<Vec<String>> {
        let s = &scratch.name;
        // Memory tables are created in a few milliseconds; scripts of 500
        // statements keep the number of requests the suite makes small. The
        // scratch database is dropped as a whole afterwards.
        Some(
            (1..=count)
                .step_by(500)
                .map(|from| {
                    (from..(from + 500).min(count + 1))
                        .map(|i| format!("CREATE TABLE {s}.b{i} (c UInt8) ENGINE = Memory"))
                        .collect::<Vec<_>>()
                        .join(";\n")
                })
                .collect(),
        )
    }
    // `slow_mutation_setup` stays `None` (the `mutation_cancelled` skip): an
    // INSERT can only be slowed through materialized views or sleeping
    // functions, and ClickHouse observes `KILL QUERY` there only at block
    // boundaries (measured: a killed insert through 6 x `sleep(3)` views still
    // ran 18 s), so no insert is both long and interruptible.
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.name,
            "payload": {"database": scratch.name},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.name.clone()),
            schema: None,
            object: table.into(),
        }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: Some(scratch.name.clone()),
            object: table.into(),
            identity: json!({}),
        }
    }
    fn drop_database(&self, name: &str) -> Vec<String> {
        vec![format!("DROP DATABASE IF EXISTS {name} SYNC")]
    }
}

/// SQL Server: the scratch is a schema in the connection's database.
///
/// The test database must read committed data from a snapshot (`READ_COMMITTED_SNAPSHOT ON`,
/// which [`admin_setup`](SqlFixture::admin_setup) switches on): a plain `READ COMMITTED` reader
/// *waits* for another session's uncommitted row, and the suite's checks that "another
/// connection does not see the mutation before COMMIT" would block instead of count. No SQL
/// statement interrupts one running query of another session without ending the session
/// (`KILL` ends it), so the interrupt scenario is skipped. An `INSTEAD OF INSERT` trigger still
/// reports the rows the insert would have written, so the zero-row insert scenario is skipped
/// too, and T-SQL has no data-modifying CTE.
#[derive(Debug, Default, Clone, Copy)]
pub struct MssqlFixture;

impl SqlFixture for MssqlFixture {
    fn label(&self) -> &str {
        "mssql"
    }
    fn driver_id(&self) -> &str {
        "mssql"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        true
    }
    fn supports_external_interrupt(&self) -> bool {
        false
    }
    fn begin(&self) -> &str {
        "BEGIN TRANSACTION"
    }
    fn admin_uri(&self, uri: &str) -> Option<String> {
        Some(uri.to_owned())
    }
    fn admin_setup(&self, _uri: &str) -> Vec<String> {
        // A system database cannot be altered; use a dedicated one (see the module docs).
        vec!["IF DB_ID() > 4 EXEC('ALTER DATABASE CURRENT SET READ_COMMITTED_SNAPSHOT ON WITH ROLLBACK IMMEDIATE')".into()]
    }
    fn current_database_query(&self) -> String {
        "SELECT DB_NAME()".into()
    }
    fn create_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("CREATE SCHEMA {}", scratch.name)]
    }
    fn drop_scratch(&self, scratch: &Scratch) -> Vec<String> {
        let s = &scratch.name;
        // No `DROP SCHEMA .. CASCADE`: the tables go first (`refs` before `items`).
        let mut statements: Vec<String> = ["refs", "items", "notes", "dups", "slow", "swallow"]
            .iter()
            .map(|table| format!("DROP TABLE IF EXISTS {s}.{table}"))
            .collect();
        statements.push(format!("DROP SCHEMA IF EXISTS {s}"));
        statements
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        let s = &scratch.name;
        vec![
            format!("CREATE TABLE {s}.items (tenant INT NOT NULL, id INT NOT NULL, name VARCHAR(100) NULL, qty INT NULL, PRIMARY KEY (tenant, id))"),
            format!("CREATE TABLE {s}.refs (id INT PRIMARY KEY, tenant INT NOT NULL, item_id INT NOT NULL, FOREIGN KEY (tenant, item_id) REFERENCES {s}.items (tenant, id))"),
            format!("CREATE TABLE {s}.notes (owner VARCHAR(20) NULL, body VARCHAR(50) NULL)"),
            format!("CREATE TABLE {s}.dups (k INT, v INT)"),
        ]
    }
    fn table(&self, scratch: &Scratch, table: &str) -> String {
        format!("{}.{table}", scratch.name)
    }
    fn numbers(&self, n: u64) -> String {
        // Three catalog views cross joined: far more than 100 005 rows. `TOP` makes the
        // `ORDER BY` legal inside a CTE or a derived table, where the suite also uses it.
        format!(
            "SELECT TOP ({n}) n FROM (SELECT ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n \
             FROM sys.all_objects a CROSS JOIN sys.all_objects b CROSS JOIN sys.all_objects c) AS numbers ORDER BY n"
        )
    }
    fn slow_query(&self, seconds: u32) -> String {
        format!(
            "WAITFOR DELAY '{:02}:{:02}:{:02}'",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    }
    fn backend_id_query(&self) -> String {
        "SELECT @@SPID".into()
    }
    fn interrupt_backend_statement(&self, id: &str) -> String {
        format!("KILL {id}")
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        vec![
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 1, 'w1', 1)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 2, 'w2', 2)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 3, 'w3', 3)"),
        ]
    }
    fn write_returning_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        vec![
            format!("INSERT INTO {t} (tenant, id, name, qty) OUTPUT inserted.tenant, inserted.id VALUES (8, 1, 'r1', 1)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) OUTPUT inserted.tenant, inserted.id SELECT 8, 2, 'r2', 2"),
        ]
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!("GRANT SELECT ON {} TO PUBLIC", self.table(scratch, "items"))
    }
    fn returning_write(&self, scratch: &Scratch, tenant: u32) -> Option<String> {
        let t = self.table(scratch, "items");
        Some(format!(
            "INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 1, 'a', 1), ({tenant}, 2, 'b', 2), ({tenant}, 3, 'c', 3); \
             SELECT tenant, id FROM {t} WHERE tenant = {tenant} ORDER BY id"
        ))
    }
    fn bulk_object_statements(&self, scratch: &Scratch, count: u32) -> Option<Vec<String>> {
        let s = &scratch.name;
        // One loop per 1 000 tables keeps every batch short.
        Some(
            (1..=count)
                .step_by(1000)
                .map(|from| {
                    let to = (from + 999).min(count);
                    format!(
                        "DECLARE @i INT = {from}; WHILE @i <= {to} BEGIN \
                         EXEC('CREATE TABLE {s}.b' + @i + ' (c INT)'); SET @i += 1; END"
                    )
                })
                .collect(),
        )
    }
    fn bulk_object_cleanup(&self, scratch: &Scratch, count: u32) -> Vec<String> {
        let s = &scratch.name;
        (1..=count)
            .step_by(1000)
            .map(|from| {
                let to = (from + 999).min(count);
                format!(
                    "DECLARE @i INT = {from}; WHILE @i <= {to} BEGIN \
                     EXEC('DROP TABLE IF EXISTS {s}.b' + @i); SET @i += 1; END"
                )
            })
            .collect()
    }
    fn slow_mutation_setup(&self, scratch: &Scratch, _uri: &str) -> Option<Vec<String>> {
        let s = &scratch.name;
        Some(vec![
            format!("CREATE TABLE {s}.slow (id INT)"),
            format!("CREATE TRIGGER {s}.slow_insert ON {s}.slow AFTER INSERT AS WAITFOR DELAY '00:00:20'"),
        ])
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.database,
            "payload": {"database": scratch.database, "schema": scratch.name},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.database.clone()),
            schema: Some(scratch.name.clone()),
            object: table.into(),
        }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: None,
            object: table.into(),
            identity: json!({"schema": scratch.name}),
        }
    }
    fn drop_database(&self, name: &str) -> Vec<String> {
        vec![format!("DROP DATABASE IF EXISTS {name}")]
    }
}

/// Oracle: the scratch is a user (a schema), created and dropped by the privileged test user.
///
/// The test URI must be a user that may create and drop users, grant on its tables and run
/// `ALTER SYSTEM CANCEL SQL` (`SYSTEM`). Oracle folds an unquoted name to upper case, so the
/// scratch and its tables are upper case on the server and [`norm`](SqlFixture::norm) maps them
/// back to the suite's spelling. There is no `CREATE DATABASE`; Oracle has no data-modifying CTE
/// and no `INSERT ... RETURNING` of a result set, and an `INSTEAD OF` trigger's row count cannot
/// express the zero-row insert.
#[derive(Debug, Default, Clone, Copy)]
pub struct OracleFixture;

impl SqlFixture for OracleFixture {
    fn label(&self) -> &str {
        "oracle"
    }
    fn driver_id(&self) -> &str {
        "oracle"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        true
    }
    fn supports_create_database(&self) -> bool {
        false
    }
    fn norm(&self, name: &str) -> String {
        name.to_lowercase()
    }
    fn begin(&self) -> &str {
        "SET TRANSACTION READ WRITE"
    }
    fn admin_uri(&self, uri: &str) -> Option<String> {
        Some(uri.to_owned())
    }
    fn admin_setup(&self, _uri: &str) -> Vec<String> {
        // The first `DBMS_METADATA.GET_DDL` of a table with a primary and a foreign key on a fresh
        // server takes seconds (the server parses the metadata queries): warm it up, so the
        // "metadata is not blocked" timing measures the driver and not that.
        vec![
            "BEGIN EXECUTE IMMEDIATE 'DROP TABLE tablex_warm_c PURGE'; EXCEPTION WHEN OTHERS THEN NULL; END;".into(),
            "BEGIN EXECUTE IMMEDIATE 'DROP TABLE tablex_warm_p PURGE'; EXCEPTION WHEN OTHERS THEN NULL; END;".into(),
            "CREATE TABLE tablex_warm_p (a NUMBER(10) PRIMARY KEY, b VARCHAR2(10))".into(),
            "CREATE TABLE tablex_warm_c (a NUMBER(10) PRIMARY KEY, p NUMBER(10) REFERENCES tablex_warm_p (a), CHECK (a > 0))".into(),
            "SELECT DBMS_METADATA.GET_DDL('TABLE', 'TABLEX_WARM_C') FROM dual".into(),
            "DROP TABLE tablex_warm_c PURGE".into(),
            "DROP TABLE tablex_warm_p PURGE".into(),
        ]
    }
    fn current_database_query(&self) -> String {
        "SELECT SYS_CONTEXT('USERENV', 'CON_NAME') FROM dual".into()
    }
    fn scratch_name(&self, unique: &str) -> String {
        format!("CF_{}", unique.to_uppercase())
    }
    fn create_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![
            format!("CREATE USER {} IDENTIFIED BY \"Tablex_cf_1\"", scratch.name),
            format!("GRANT UNLIMITED TABLESPACE TO {}", scratch.name),
        ]
    }
    fn drop_scratch(&self, scratch: &Scratch) -> Vec<String> {
        // Idempotent: ORA-01918 (the user does not exist) is the answer to a second drop.
        vec![format!(
            "BEGIN EXECUTE IMMEDIATE 'DROP USER {} CASCADE'; EXCEPTION WHEN OTHERS THEN IF SQLCODE != -1918 THEN RAISE; END IF; END;",
            scratch.name
        )]
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        let s = &scratch.name;
        vec![
            format!("CREATE TABLE {s}.items (tenant NUMBER(10) NOT NULL, id NUMBER(10) NOT NULL, name VARCHAR2(100) NULL, qty NUMBER(10) NULL, PRIMARY KEY (tenant, id))"),
            format!("CREATE TABLE {s}.refs (id NUMBER(10) PRIMARY KEY, tenant NUMBER(10) NOT NULL, item_id NUMBER(10) NOT NULL, FOREIGN KEY (tenant, item_id) REFERENCES {s}.items (tenant, id))"),
            format!("CREATE TABLE {s}.notes (owner VARCHAR2(20) NULL, body VARCHAR2(50) NULL)"),
            format!("CREATE TABLE {s}.dups (k NUMBER(10), v NUMBER(10))"),
        ]
    }
    fn table(&self, scratch: &Scratch, table: &str) -> String {
        format!("{}.{table}", scratch.name)
    }
    fn numbers(&self, n: u64) -> String {
        format!("SELECT level AS n FROM dual CONNECT BY level <= {n} ORDER BY n")
    }
    fn slow_query(&self, seconds: u32) -> String {
        // A three-way join of `n` rows each, with a condition no row meets: CPU work of about
        // `seconds` on the test server (about 40 million combinations a second), finite, and
        // broken by a cancel or a `CANCEL SQL` while it runs (a wait on a lock or in
        // `DBMS_SESSION.SLEEP` is not broken by the in-band interrupt the client sends).
        let n = (f64::from(seconds) * 4e7).cbrt().ceil() as u64;
        format!(
            "WITH t AS (SELECT level AS l FROM dual CONNECT BY level <= {n}) \
             SELECT COUNT(*) AS r FROM t a, t b, t c WHERE a.l + b.l + c.l < 0"
        )
    }
    fn backend_id_query(&self) -> String {
        "SELECT SYS_CONTEXT('USERENV', 'SID') || ',' || s.serial# FROM v$session s WHERE s.sid = SYS_CONTEXT('USERENV', 'SID')".into()
    }
    fn interrupt_backend_statement(&self, id: &str) -> String {
        format!("ALTER SYSTEM CANCEL SQL '{id}'")
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        vec![
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 1, 'w1', 1)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 2, 'w2', 2)"),
            format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 3, 'w3', 3)"),
        ]
    }
    fn write_returning_statements(&self, _scratch: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!("GRANT SELECT ON {} TO PUBLIC", self.table(scratch, "items"))
    }
    fn returning_write(&self, scratch: &Scratch, tenant: u32) -> Option<String> {
        let t = self.table(scratch, "items");
        Some(format!(
            "INSERT INTO {t} (tenant, id, name, qty) SELECT {tenant}, level, 'n' || level, level FROM dual CONNECT BY level <= 3; \
             SELECT tenant, id FROM {t} WHERE tenant = {tenant} ORDER BY id"
        ))
    }
    fn bulk_object_statements(&self, scratch: &Scratch, count: u32) -> Option<Vec<String>> {
        let s = &scratch.name;
        // One loop per 1 000 tables keeps every call short.
        Some(
            (1..=count)
                .step_by(1000)
                .map(|from| {
                    let to = (from + 999).min(count);
                    format!(
                        "BEGIN FOR i IN {from}..{to} LOOP EXECUTE IMMEDIATE 'CREATE TABLE {s}.b' || i || ' (c NUMBER)'; END LOOP; END;"
                    )
                })
                .collect(),
        )
    }
    fn slow_mutation_setup(&self, scratch: &Scratch, _uri: &str) -> Option<Vec<String>> {
        let s = &scratch.name;
        Some(vec![
            format!("CREATE TABLE {s}.slow (id NUMBER(10))"),
            format!(
                "CREATE OR REPLACE TRIGGER {s}.slow_insert AFTER INSERT ON {s}.slow DECLARE n NUMBER; BEGIN \
                 SELECT COUNT(*) INTO n FROM (SELECT level AS l FROM dual CONNECT BY level <= 800) a, \
                 (SELECT level AS l FROM dual CONNECT BY level <= 800) b, (SELECT level AS l FROM dual CONNECT BY level <= 800) c \
                 WHERE a.l + b.l + c.l < 0; END;"
            ),
        ])
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.database,
            "payload": {"database": scratch.database, "schema": scratch.name},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.database.clone()),
            schema: Some(scratch.name.clone()),
            object: table.to_uppercase(),
        }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: None,
            object: table.to_uppercase(),
            identity: json!({"schema": scratch.name}),
        }
    }
    fn drop_database(&self, _name: &str) -> Vec<String> {
        Vec::new()
    }
}

/// IBM Db2 (LUW): the scratch is a schema, created and dropped by the privileged test user (one with
/// `DBADM`, which may create schemas and cancel activities).
///
/// Db2 folds an unquoted name to upper case, so the scratch and its tables are upper case on the
/// server and [`norm`](SqlFixture::norm) maps them back to the suite's spelling. A schema is dropped
/// by a compound block that drops what is in it first. There is no `CREATE DATABASE` through a
/// connection and no autocommit on the wire: the driver commits after each statement, and a user
/// transaction is opened with `BEGIN TRANSACTION`, which the driver reads itself. A running
/// statement is interrupted from another session through the workload manager
/// (`WLM_CANCEL_ACTIVITY`); an `INSTEAD OF` trigger's row count cannot express the zero-row insert.
#[derive(Debug, Default, Clone, Copy)]
pub struct Db2Fixture;

impl Db2Fixture {
    /// A recursive table of the integers `1..=n`, for the statements that need many rows.
    fn series(n: u64) -> String {
        format!("WITH t (n) AS (VALUES 1 UNION ALL SELECT n + 1 FROM t WHERE n < {n})")
    }
}

impl SqlFixture for Db2Fixture {
    fn label(&self) -> &str {
        "db2"
    }
    fn driver_id(&self) -> &str {
        "db2"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        true
    }
    fn supports_create_database(&self) -> bool {
        false
    }
    fn norm(&self, name: &str) -> String {
        name.to_lowercase()
    }
    fn begin(&self) -> &str {
        "BEGIN TRANSACTION"
    }
    fn select_row(&self, columns: &str) -> String {
        format!("SELECT {columns} FROM sysibm.sysdummy1")
    }
    fn current_database_query(&self) -> String {
        "VALUES CURRENT SERVER".into()
    }
    fn scratch_name(&self, unique: &str) -> String {
        format!("CF_{}", unique.to_uppercase())
    }
    fn create_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("CREATE SCHEMA {}", scratch.name)]
    }
    fn drop_scratch(&self, scratch: &Scratch) -> Vec<String> {
        let s = &scratch.name;
        // Idempotent: nothing to drop and no schema is not an error. Triggers, views and aliases go
        // before the tables they use; a table that others refer to drops its foreign keys with it.
        vec![format!(
            "BEGIN \
               FOR r AS SELECT trigname AS n FROM syscat.triggers WHERE trigschema = '{s}' DO \
                 EXECUTE IMMEDIATE 'DROP TRIGGER {s}.' || r.n; END FOR; \
               FOR r AS SELECT tabname AS n, type AS k FROM syscat.tables WHERE tabschema = '{s}' AND type IN ('V', 'A') DO \
                 EXECUTE IMMEDIATE 'DROP ' || CASE r.k WHEN 'V' THEN 'VIEW ' ELSE 'ALIAS ' END || '{s}.' || r.n; END FOR; \
               FOR r AS SELECT tabname AS n FROM syscat.tables WHERE tabschema = '{s}' AND type IN ('T', 'S') DO \
                 EXECUTE IMMEDIATE 'DROP TABLE {s}.' || r.n; END FOR; \
               FOR r AS SELECT specificname AS n, routinetype AS k FROM syscat.routines WHERE routineschema = '{s}' DO \
                 EXECUTE IMMEDIATE 'DROP SPECIFIC ' || CASE r.k WHEN 'F' THEN 'FUNCTION ' ELSE 'PROCEDURE ' END || '{s}.' || r.n; END FOR; \
               FOR r AS SELECT seqname AS n FROM syscat.sequences WHERE seqschema = '{s}' AND seqtype = 'S' DO \
                 EXECUTE IMMEDIATE 'DROP SEQUENCE {s}.' || r.n; END FOR; \
               IF EXISTS (SELECT 1 FROM syscat.schemata WHERE schemaname = '{s}') THEN \
                 EXECUTE IMMEDIATE 'DROP SCHEMA {s} RESTRICT'; END IF; \
             END"
        )]
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        let s = &scratch.name;
        vec![
            format!("CREATE TABLE {s}.items (tenant INTEGER NOT NULL, id INTEGER NOT NULL, name VARCHAR(100), qty INTEGER, PRIMARY KEY (tenant, id))"),
            format!("CREATE TABLE {s}.refs (id INTEGER NOT NULL PRIMARY KEY, tenant INTEGER NOT NULL, item_id INTEGER NOT NULL, FOREIGN KEY (tenant, item_id) REFERENCES {s}.items (tenant, id))"),
            format!("CREATE TABLE {s}.notes (owner VARCHAR(20), body VARCHAR(50))"),
            format!("CREATE TABLE {s}.dups (k INTEGER, v INTEGER)"),
        ]
    }
    fn table(&self, scratch: &Scratch, table: &str) -> String {
        format!("{}.{table}", scratch.name)
    }
    fn numbers(&self, n: u64) -> String {
        format!("{} SELECT n FROM t ORDER BY n", Self::series(n))
    }
    fn slow_query(&self, seconds: u32) -> String {
        // A three-way join of `n` rows each, with a condition no row meets: CPU work of about
        // `seconds` on the test server, finite, and broken by a cancel or a workload cancel.
        let n = (f64::from(seconds) * 1.5e7).cbrt().ceil() as u64;
        format!(
            "{} SELECT COUNT(*) AS r FROM t a, t b, t c WHERE a.n + b.n + c.n < 0",
            Self::series(n)
        )
    }
    fn backend_id_query(&self) -> String {
        "VALUES MON_GET_APPLICATION_HANDLE()".into()
    }
    fn interrupt_backend_statement(&self, id: &str) -> String {
        format!(
            "BEGIN FOR a AS SELECT application_handle AS h, uow_id AS u, activity_id AS i \
               FROM TABLE (MON_GET_ACTIVITY(NULL, -1)) WHERE application_handle = {id} DO \
               CALL SYSPROC.WLM_CANCEL_ACTIVITY(a.h, a.u, a.i); END FOR; END"
        )
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        (1..=3)
            .map(|id| format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, {id}, 'w{id}', {id})"))
            .collect()
    }
    fn write_returning_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        vec![format!(
            "SELECT tenant, id FROM FINAL TABLE (INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 101, 'r1', 1))"
        )]
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!("GRANT SELECT ON TABLE {} TO PUBLIC", self.table(scratch, "items"))
    }
    fn returning_write(&self, scratch: &Scratch, tenant: u32) -> Option<String> {
        let t = self.table(scratch, "items");
        Some(format!(
            "INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 1, 'n1', 1), ({tenant}, 2, 'n2', 2), ({tenant}, 3, 'n3', 3); \
             SELECT tenant, id FROM {t} WHERE tenant = {tenant} ORDER BY id"
        ))
    }
    fn bulk_object_statements(&self, scratch: &Scratch, count: u32) -> Option<Vec<String>> {
        let s = &scratch.name;
        // Views, not tables: the navigator lists both, and a Db2 table takes whole extents of its
        // tablespace (thousands of them fill the server's disk). One loop per 500 keeps every call
        // and every unit of work short.
        Some(
            (1..=count)
                .step_by(500)
                .map(|from| {
                    let to = (from + 499).min(count);
                    format!(
                        "BEGIN DECLARE i INTEGER DEFAULT {from}; \
                           WHILE i <= {to} DO EXECUTE IMMEDIATE 'CREATE VIEW {s}.b' || i || ' AS SELECT 1 AS c FROM sysibm.sysdummy1'; \
                           SET i = i + 1; END WHILE; END"
                    )
                })
                .collect(),
        )
    }
    fn slow_mutation_setup(&self, scratch: &Scratch, _uri: &str) -> Option<Vec<String>> {
        let s = &scratch.name;
        Some(vec![
            format!("CREATE TABLE {s}.slow (id INTEGER)"),
            // A loop over a three-way join of 250 rows each: about 15 million turns, and the server's
            // interrupt reaches it (as SQL0431N inside a trigger).
            format!(
                "CREATE TRIGGER {s}.slow_insert AFTER INSERT ON {s}.slow REFERENCING NEW AS n FOR EACH ROW MODE DB2SQL \
                 BEGIN DECLARE v BIGINT DEFAULT 0; \
                   FOR r AS SELECT a.colno AS x FROM (SELECT colno FROM syscat.columns FETCH FIRST 250 ROWS ONLY) a, \
                     (SELECT colno FROM syscat.columns FETCH FIRST 250 ROWS ONLY) b, \
                     (SELECT colno FROM syscat.columns FETCH FIRST 250 ROWS ONLY) c DO SET v = v + r.x; END FOR; \
                 END"
            ),
        ])
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.database,
            "payload": {"database": scratch.database, "schema": scratch.name},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.database.clone()),
            schema: Some(scratch.name.clone()),
            object: table.to_uppercase(),
        }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: None,
            object: table.to_uppercase(),
            identity: json!({"schema": scratch.name}),
        }
    }
    fn drop_database(&self, _name: &str) -> Vec<String> {
        Vec::new()
    }
}


/// Firebird (3.0 and later): a database has no schemas before Firebird 6, so the scratch is the
/// database itself and the four fixed tables have their plain names. The scenarios run one after
/// the other, and `drop_scratch` removes every user object of the (dedicated) database, so each
/// starts empty (but for the procedure `cf_seq` that makes a number series: Firebird has no recursion
/// deeper than 1024 and no `generate_series`); a slow query is a join of system tables. A running statement is stopped from another attachment by deleting its row
/// of `MON$STATEMENTS`; a table has no `INSTEAD OF` trigger, so the zero-row insert is not expressed.
/// Firebird has no multi-row `INSERT .. VALUES`: [`insert_rows`](SqlFixture::insert_rows) writes one per row.
#[derive(Debug, Default, Clone, Copy)]
pub struct FirebirdFixture;

/// The table whose presence says that the database is a scratch of the fixture. Its name has no `_`: the
/// navigator scenario filters by a literal `_` and expects no table to match.
const MARKER: &str = "CFSCRATCHMARKER";

impl SqlFixture for FirebirdFixture {
    fn label(&self) -> &str {
        "firebird"
    }
    fn driver_id(&self) -> &str {
        "firebird"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        false
    }
    fn supports_create_database(&self) -> bool {
        false
    }
    fn norm(&self, name: &str) -> String {
        name.to_lowercase()
    }
    fn begin(&self) -> &str {
        "SET TRANSACTION"
    }
    fn select_row(&self, columns: &str) -> String {
        format!("SELECT {columns} FROM RDB$DATABASE")
    }
    /// The last part of the database's path, as the navigator names the database.
    fn current_database_query(&self) -> String {
        "SELECT REVERSE(SUBSTRING(REVERSE(RDB$GET_CONTEXT('SYSTEM', 'DB_NAME')) FROM 1 FOR \
         COALESCE(NULLIF(POSITION('/' IN REVERSE(RDB$GET_CONTEXT('SYSTEM', 'DB_NAME'))), 0) - 1, 1000))) FROM RDB$DATABASE"
            .into()
    }
    fn scratch_name(&self, unique: &str) -> String {
        format!("CF_{}", unique.to_uppercase())
    }
    /// Creates the marker table that says "this database is a test database": `drop_scratch` removes every
    /// user object of the database, and refuses to run where no fixture made that mark.
    fn create_scratch(&self, _scratch: &Scratch) -> Vec<String> {
        vec![format!(
            "EXECUTE BLOCK AS BEGIN IF (NOT EXISTS (SELECT 1 FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = '{MARKER}')) THEN \
               EXECUTE STATEMENT 'CREATE TABLE {MARKER} (id INTEGER)'; END"
        )]
    }
    fn drop_scratch(&self, _scratch: &Scratch) -> Vec<String> {
        // Everything that is in the database: triggers, views, tables (`refs` points at `items`), then
        // procedures. Only where the fixture's marker table is: a database that was never made a scratch
        // (a developer's own, a wrong URI) fails here, with the reason, before anything is dropped.
        vec![format!(
            "EXECUTE BLOCK AS DECLARE VARIABLE n VARCHAR(63); DECLARE VARIABLE refused INTEGER; BEGIN \
               IF (NOT EXISTS (SELECT 1 FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = '{MARKER}')) THEN \
                 refused = CAST('drop_scratch refused: the database has no table {MARKER}, so it was not made a scratch by the fixture' AS INTEGER); \
               FOR SELECT TRIM(RDB$TRIGGER_NAME) FROM RDB$TRIGGERS WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 INTO :n DO \
                 EXECUTE STATEMENT 'DROP TRIGGER \"' || :n || '\"'; \
               FOR SELECT TRIM(RDB$RELATION_NAME) FROM RDB$RELATIONS WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 AND RDB$VIEW_BLR IS NOT NULL INTO :n DO \
                 EXECUTE STATEMENT 'DROP VIEW \"' || :n || '\"'; \
               IF (EXISTS (SELECT 1 FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = 'REFS')) THEN EXECUTE STATEMENT 'DROP TABLE REFS'; \
               FOR SELECT TRIM(RDB$RELATION_NAME) FROM RDB$RELATIONS WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 AND RDB$VIEW_BLR IS NULL INTO :n DO \
                 EXECUTE STATEMENT 'DROP TABLE \"' || :n || '\"'; \
               FOR SELECT TRIM(RDB$PROCEDURE_NAME) FROM RDB$PROCEDURES WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 AND RDB$PROCEDURE_NAME NOT STARTING WITH 'CF_' INTO :n DO \
                 EXECUTE STATEMENT 'DROP PROCEDURE \"' || :n || '\"'; \
             END"
        )]
    }
    fn create_tables(&self, _scratch: &Scratch) -> Vec<String> {
        vec![
            "CREATE TABLE items (tenant INTEGER NOT NULL, id INTEGER NOT NULL, name VARCHAR(100), qty INTEGER, PRIMARY KEY (tenant, id))".into(),
            "CREATE TABLE refs (id INTEGER NOT NULL PRIMARY KEY, tenant INTEGER NOT NULL, item_id INTEGER NOT NULL, FOREIGN KEY (tenant, item_id) REFERENCES items (tenant, id))".into(),
            "CREATE TABLE notes (owner VARCHAR(20), body VARCHAR(50))".into(),
            "CREATE TABLE dups (k INTEGER, v INTEGER)".into(),
        ]
    }
    fn table(&self, _scratch: &Scratch, table: &str) -> String {
        table.to_owned()
    }
    fn insert_rows(&self, target: &str, rows: &[&str]) -> String {
        rows.iter().map(|row| format!("INSERT INTO {target} VALUES {row}")).collect::<Vec<_>>().join("; ")
    }
    /// The same user, once: it creates `cf_seq`, a selectable procedure that returns `1..=n` (Firebird has no
    /// recursion deeper than 1024, and a statement cannot nest a `WITH`).
    fn admin_uri(&self, uri: &str) -> Option<String> {
        Some(uri.to_owned())
    }
    fn admin_setup(&self, _uri: &str) -> Vec<String> {
        vec![
            "CREATE OR ALTER PROCEDURE cf_seq (n INTEGER) RETURNS (v INTEGER) AS BEGIN v = 1; WHILE (v <= n) DO BEGIN SUSPEND; v = v + 1; END END"
                .into(),
        ]
    }
    fn numbers(&self, n: u64) -> String {
        format!("SELECT v AS n FROM cf_seq({n})")
    }
    fn slow_query(&self, seconds: u32) -> String {
        // A three-way join of system tables with a condition no row meets: CPU work of tens of seconds on the
        // test server, finite, and broken by a cancel or by deleting the statement from MON$STATEMENTS.
        let _ = seconds;
        "SELECT COUNT(*) AS r FROM RDB$RELATION_FIELDS a, RDB$RELATION_FIELDS b, RDB$FIELDS c WHERE a.RDB$FIELD_POSITION + b.RDB$FIELD_POSITION + c.RDB$FIELD_TYPE < 0".into()
    }
    fn backend_id_query(&self) -> String {
        "SELECT CURRENT_CONNECTION FROM RDB$DATABASE".into()
    }
    fn interrupt_backend_statement(&self, id: &str) -> String {
        format!("DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = {id} AND MON$STATE = 1")
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        (1..=3)
            .map(|id| format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, {id}, 'w{id}', {id})"))
            .collect()
    }
    fn write_returning_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        vec![format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, 101, 'r1', 1) RETURNING tenant, id")]
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!("GRANT SELECT ON {} TO PUBLIC", self.table(scratch, "items"))
    }
    fn returning_write(&self, scratch: &Scratch, tenant: u32) -> Option<String> {
        let t = self.table(scratch, "items");
        Some(format!(
            "INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 1, 'n1', 1); \
             INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 2, 'n2', 2); \
             INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 3, 'n3', 3); \
             SELECT tenant, id FROM {t} WHERE tenant = {tenant} ORDER BY id"
        ))
    }
    fn bulk_object_statements(&self, _scratch: &Scratch, count: u32) -> Option<Vec<String>> {
        // Views, not tables: the navigator lists both, and a view costs no pages of the database file.
        Some(
            (1..=count)
                .step_by(500)
                .map(|from| {
                    let to = (from + 499).min(count);
                    format!(
                        "EXECUTE BLOCK AS DECLARE VARIABLE i INTEGER = {from}; BEGIN \
                           WHILE (i <= {to}) DO BEGIN EXECUTE STATEMENT 'CREATE VIEW b' || :i || ' AS SELECT 1 AS c FROM RDB$DATABASE'; i = i + 1; END END"
                    )
                })
                .collect(),
        )
    }
    fn slow_mutation_setup(&self, _scratch: &Scratch, _uri: &str) -> Option<Vec<String>> {
        Some(vec![
            "CREATE TABLE slow (id INTEGER)".into(),
            // A loop of about 20 seconds in an insert's trigger; the server's cancel reaches it.
            "CREATE TRIGGER slow_insert FOR slow AFTER INSERT AS DECLARE VARIABLE i BIGINT = 0; BEGIN \
               WHILE (i < 800000000) DO i = i + 1; END"
                .into(),
        ])
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.database,
            "payload": {"database": scratch.database},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.database.clone()),
            schema: None,
            object: table.to_uppercase(),
        }
    }
    fn mutation_target(&self, _scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: None,
            object: table.to_uppercase(),
            identity: Value::Null,
        }
    }
    fn drop_database(&self, _name: &str) -> Vec<String> {
        Vec::new()
    }
}

/// Trino: the scratch is a schema in the connection's catalog, which must be one whose connector
/// can create tables and change rows (Iceberg: the `memory` connector takes inserts only). Trino has
/// no key constraints (`supports_primary_keys`, `supports_foreign_keys`) and no transaction the
/// scenarios can count on, no `RETURNING`, no way to read the id of the running query from SQL (the
/// external-interrupt scenario is skipped), no `CREATE DATABASE` (a catalog is configuration), and
/// takes minutes to create the 5 000 objects the cap scenario needs. A slow query is a cross join of
/// sequences, bounded by a session property in the test URI (`query_max_run_time`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TrinoFixture;

impl TrinoFixture {
    fn quoted(&self, name: &str) -> String {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

impl SqlFixture for TrinoFixture {
    fn label(&self) -> &str {
        "trino"
    }
    fn driver_id(&self) -> &str {
        "trino"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        true
    }
    fn supports_create_database(&self) -> bool {
        false
    }
    fn supports_external_interrupt(&self) -> bool {
        false
    }
    fn supports_transactions(&self) -> bool {
        false
    }
    fn supports_foreign_keys(&self) -> bool {
        false
    }
    fn supports_primary_keys(&self) -> bool {
        false
    }
    fn current_database_query(&self) -> String {
        "SELECT current_catalog".into()
    }
    fn create_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("CREATE SCHEMA {}.{}", self.quoted(&scratch.database), self.quoted(&scratch.name))]
    }
    fn drop_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!(
            "DROP SCHEMA IF EXISTS {}.{} CASCADE",
            self.quoted(&scratch.database),
            self.quoted(&scratch.name)
        )]
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        let table = |name: &str| self.table(scratch, name);
        vec![
            format!("CREATE TABLE {} (tenant integer NOT NULL, id integer NOT NULL, name varchar(100), qty integer)", table("items")),
            format!("CREATE TABLE {} (id integer NOT NULL, tenant integer NOT NULL, item_id integer NOT NULL)", table("refs")),
            format!("CREATE TABLE {} (owner varchar(20), body varchar(50))", table("notes")),
            format!("CREATE TABLE {} (k integer, v integer)", table("dups")),
        ]
    }
    fn table(&self, scratch: &Scratch, table: &str) -> String {
        format!("{}.{}.{}", self.quoted(&scratch.database), self.quoted(&scratch.name), self.quoted(table))
    }
    fn numbers(&self, n: u64) -> String {
        // `sequence` makes at most 10 000 entries: two of them cross to a million.
        format!(
            "SELECT x.i * 1000 + y.j + 1 AS n FROM UNNEST(sequence(0, {})) AS x(i) CROSS JOIN UNNEST(sequence(0, 999)) AS y(j) \
             WHERE x.i * 1000 + y.j + 1 <= {n} ORDER BY n",
            n / 1000
        )
    }
    fn slow_query(&self, seconds: u32) -> String {
        // Far more than `seconds` of CPU for a small cluster; the test URI's `query_max_run_time` ends it
        // if nothing else does.
        let _ = seconds;
        "SELECT count(*) AS r FROM UNNEST(sequence(1, 10000)) AS a(x) CROSS JOIN UNNEST(sequence(1, 10000)) AS b(y) \
         CROSS JOIN UNNEST(sequence(1, 10000)) AS c(z) WHERE (x * y + z) % 7919 = 1"
            .into()
    }
    fn backend_id_query(&self) -> String {
        "SELECT 1".into()
    }
    fn interrupt_backend_statement(&self, _id: &str) -> String {
        "SELECT 1".into()
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        (1..=3)
            .map(|id| format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, {id}, 'w{id}', {id})"))
            .collect()
    }
    fn write_returning_statements(&self, _scratch: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!("GRANT SELECT ON {} TO USER nobody", self.table(scratch, "items"))
    }
    fn returning_write(&self, scratch: &Scratch, tenant: u32) -> Option<String> {
        let t = self.table(scratch, "items");
        Some(format!(
            "INSERT INTO {t} (tenant, id, name, qty) VALUES ({tenant}, 1, 'n1', 1), ({tenant}, 2, 'n2', 2), ({tenant}, 3, 'n3', 3); \
             SELECT tenant, id FROM {t} WHERE tenant = {tenant} ORDER BY id"
        ))
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.database,
            "payload": {"database": scratch.database, "schema": scratch.name},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.database.clone()),
            schema: Some(scratch.name.clone()),
            object: table.to_owned(),
        }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: Some(scratch.database.clone()),
            object: table.to_owned(),
            identity: json!({"schema": scratch.name}),
        }
    }
    fn drop_database(&self, _name: &str) -> Vec<String> {
        Vec::new()
    }
}

/// Apache Cassandra and ScyllaDB (CQL): the scratch is a keyspace (`Scratch::database` is a
/// placeholder: CQL has no current database, and the navigator and mutations are addressed by the
/// keyspace). CQL has no transactions, no foreign keys, no `CREATE DATABASE` the driver offers, no
/// table without a primary key (so `notes` and `dups` have one, and the two scenarios that need
/// keyless tables are skipped), no `RETURNING`, no way to read the id of the running statement,
/// no subqueries, no `WITH`, and no statement that runs for a set time (the cancel and
/// interrupt scenarios are skipped: the driver's own live tests cancel a request held by a stalled
/// proxy). A row source for `numbers` is a table in a shared keyspace the first connection fills
/// (`admin_setup`): the 100 005 rows the paging scenario needs, in one partition.
#[derive(Debug, Default, Clone, Copy)]
pub struct CassandraFixture;

/// The keyspace and the rows `numbers` reads (no scenario lists it: it is not a scratch).
const CASSANDRA_NUMBERS: &str = "cf_numbers";
const CASSANDRA_NUMBER_ROWS: u32 = 100_005;
const CASSANDRA_REPLICATION: &str = "{'class': 'NetworkTopologyStrategy', 'replication_factor': 1}";

impl CassandraFixture {
    fn quoted(&self, name: &str) -> String {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

impl SqlFixture for CassandraFixture {
    fn label(&self) -> &str {
        "cassandra"
    }
    fn driver_id(&self) -> &str {
        "cassandra"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        false
    }
    fn supports_create_database(&self) -> bool {
        false
    }
    fn supports_external_interrupt(&self) -> bool {
        false
    }
    fn supports_transactions(&self) -> bool {
        false
    }
    fn supports_foreign_keys(&self) -> bool {
        false
    }
    fn supports_views(&self) -> bool {
        false
    }
    fn supports_keyless_tables(&self) -> bool {
        false
    }
    fn skip_scenario(&self, scenario: &str) -> Option<&'static str> {
        match scenario {
            "query_not_pageable" => Some("the scenario's statements use WITH ... SELECT and a SELECT without a table, which CQL has not"),
            "query_confirmation" => Some("the scenario's harmless statements include DELETE ... WHERE id IN (SELECT ...), which CQL has not"),
            "query_cancelled" | "metadata_not_blocked" | "mutation_cancelled" => {
                Some("CQL has no statement that runs for a set time: the driver's live tests cancel a stalled request")
            }
            _ => None,
        }
    }
    fn delete_all(&self, table: &str) -> String {
        format!("TRUNCATE TABLE {table}")
    }
    fn admin_uri(&self, uri: &str) -> Option<String> {
        Some(uri.to_owned())
    }
    fn admin_setup(&self, _uri: &str) -> Vec<String> {
        let mut statements = vec![
            format!("CREATE KEYSPACE IF NOT EXISTS {CASSANDRA_NUMBERS} WITH replication = {CASSANDRA_REPLICATION}"),
            format!("CREATE TABLE IF NOT EXISTS {CASSANDRA_NUMBERS}.numbers (p int, n int, PRIMARY KEY (p, n))"),
        ];
        // Unlogged batches of one partition, small enough for the servers' batch size limits.
        for first in (1..=CASSANDRA_NUMBER_ROWS).step_by(250) {
            let last = (first + 249).min(CASSANDRA_NUMBER_ROWS);
            let mut batch = String::from("BEGIN UNLOGGED BATCH ");
            for n in first..=last {
                batch.push_str(&format!("INSERT INTO {CASSANDRA_NUMBERS}.numbers (p, n) VALUES (0, {n}); "));
            }
            batch.push_str("APPLY BATCH");
            statements.push(batch);
        }
        statements
    }
    fn current_database_query(&self) -> String {
        // CQL has no current database; the scratch's `database` is not used.
        "SELECT keyspace_name FROM system_schema.keyspaces WHERE keyspace_name = 'system_schema'".into()
    }
    fn create_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!(
            "CREATE KEYSPACE {} WITH replication = {CASSANDRA_REPLICATION}",
            self.quoted(&scratch.name)
        )]
    }
    fn drop_scratch(&self, scratch: &Scratch) -> Vec<String> {
        vec![format!("DROP KEYSPACE IF EXISTS {}", self.quoted(&scratch.name))]
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        let table = |name: &str| self.table(scratch, name);
        vec![
            format!("CREATE TABLE {} (tenant int, id int, name text, qty int, PRIMARY KEY (tenant, id))", table("items")),
            format!("CREATE TABLE {} (id int PRIMARY KEY, tenant int, item_id int)", table("refs")),
            format!("CREATE TABLE {} (owner text PRIMARY KEY, body text)", table("notes")),
            format!("CREATE TABLE {} (k int PRIMARY KEY, v int)", table("dups")),
        ]
    }
    fn table(&self, scratch: &Scratch, table: &str) -> String {
        format!("{}.{}", self.quoted(&scratch.name), self.quoted(table))
    }
    fn select_row(&self, columns: &str) -> String {
        // CQL wants a type for a literal in a selection. The one form both servers take is a function
        // whose argument fixes it: `blobAsInt(intAsBlob(1))`.
        let typed: Vec<String> = columns
            .split(", ")
            .map(|column| {
                let (expression, alias) = match column.split_once(" AS ") {
                    Some((expression, alias)) => (expression, Some(alias)),
                    None => (column, None),
                };
                let cast = match expression.chars().next() {
                    Some('\'') => format!("blobAsText(textAsBlob({expression}))"),
                    Some(first) if first.is_ascii_digit() => format!("blobAsInt(intAsBlob({expression}))"),
                    _ => expression.to_owned(),
                };
                match alias {
                    Some(alias) => format!("{cast} AS {alias}"),
                    None => cast,
                }
            })
            .collect();
        format!("SELECT {} FROM system.local", typed.join(", "))
    }
    fn insert_rows(&self, target: &str, rows: &[&str]) -> String {
        rows.iter()
            .map(|row| format!("INSERT INTO {target} VALUES {row}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
    fn numbers(&self, n: u64) -> String {
        format!("SELECT n FROM {CASSANDRA_NUMBERS}.numbers WHERE p = 0 AND n <= {n}")
    }
    fn slow_query(&self, _seconds: u32) -> String {
        // No statement runs for a set time; the scenarios that need one are skipped.
        "SELECT * FROM system.local".into()
    }
    fn backend_id_query(&self) -> String {
        "SELECT key FROM system.local".into()
    }
    fn interrupt_backend_statement(&self, _id: &str) -> String {
        "SELECT key FROM system.local".into()
    }
    fn write_statements(&self, scratch: &Scratch) -> Vec<String> {
        let t = self.table(scratch, "items");
        (1..=3)
            .map(|id| format!("INSERT INTO {t} (tenant, id, name, qty) VALUES (9, {id}, 'w{id}', {id})"))
            .collect()
    }
    fn write_returning_statements(&self, _scratch: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn grant_statement(&self, scratch: &Scratch) -> String {
        format!("GRANT SELECT ON TABLE {} TO nobody", self.table(scratch, "items"))
    }
    fn create_database_statement(&self, name: &str) -> String {
        format!("CREATE KEYSPACE {name} WITH replication = {CASSANDRA_REPLICATION}")
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.name,
            "payload": {"database": scratch.name},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef {
            database: Some(scratch.name.clone()),
            schema: None,
            object: table.to_owned(),
        }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget {
            database: Some(scratch.name.clone()),
            object: table.to_owned(),
            identity: json!({}),
        }
    }
    fn drop_database(&self, name: &str) -> Vec<String> {
        vec![format!("DROP KEYSPACE IF EXISTS {}", self.quoted(name))]
    }
}

/// How much of the suite fits a search engine: the scenarios that need `CREATE TABLE`, `INSERT`,
/// `DELETE FROM ... WHERE`, a script of several statements or a composite key are skipped with
/// their reason (`skip_scenario`); the live tests of `dbengine-elasticsearch` cover what the
/// engine has instead.
pub(crate) const ES_SKIPPED: [(&str, &str); 14] = [
    ("query_not_pageable", "the SQL endpoint is read-only: the scenario's writes, scripts and `DELETE ... WHERE` cannot be expressed"),
    ("query_nonpageable_truncation", "the SQL endpoint is read-only and runs one statement: no write returns rows"),
    ("query_nested_with_write", "the SQL endpoint has no data-modifying statement or CTE"),
    ("query_script_last_result_set", "the SQL endpoint runs one statement per request"),
    ("query_confirmation", "the scenario's setup and its harmless `DELETE`/`UPDATE ... WHERE` need a SQL write path; console writes are covered by the live tests"),
    ("navigator_payloads", "columns come from the mapping in alphabetical order, all nullable, and the key is `_id`, not a column"),
    ("mutation_crud", "a document is addressed by `_id`, not by the composite key (tenant, id) of the scenario; covered by the live tests"),
    ("mutation_null_key", "a document has no nullable key; covered by the live tests"),
    ("mutation_identity_not_unique", "an `_id` names at most one document"),
    ("mutation_batch", "a batch is validated, not atomic (`_bulk`); covered by the live tests"),
    ("mutation_values_are_bound", "values are typed from the mapping and written as JSON, not bound as SQL parameters; covered by the live tests"),
    ("describe_object", "the key is `_id` and the columns follow the mapping's alphabetical order, not the scenario's (tenant, id) key"),
    ("mutation_in_user_transaction", "there are no transactions"),
    ("mutation_cancelled", "a bulk request is not a cancellable task; the grace period is covered by unit tests"),
];

fn elasticsearch_bulk_numbers() -> Vec<String> {
    // 100 005 documents `{"n": 1}` .. `{"n": 100005}`, in requests of 10 000: re-indexing is
    // idempotent, so a run never meets the leftovers of the last one.
    let total = 100_005_u32;
    let mut statements = Vec::new();
    let mut first = 1;
    while first <= total {
        let last = (first + 9_999).min(total);
        let mut text = String::from("POST cfnumbers/_bulk?refresh=true\n");
        for n in first..=last {
            text.push_str(&format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"n\":{n}}}\n"));
        }
        statements.push(text);
        first = last + 1;
    }
    statements
}

/// A statement of the search engine's own language: the console request that runs for a long time
/// (a filter script over every document of `cfnumbers`, within painless's limit of a million loop
/// statements per document), bounded by the server's own `timeout`.
fn elasticsearch_slow_query() -> String {
    "GET cfnumbers/_search {\"timeout\":\"60s\",\"size\":1,\"track_total_hits\":true,\"query\":{\"bool\":{\"filter\":{\"script\":{\"script\":{\"lang\":\"painless\",\"source\":\"double s = 0; for (int i = 0; i < 3000; i++) { for (int j = 0; j < 200; j++) { s += Math.sqrt(i + j); } } return s > 0;\"}}}}}}"
        .into()
}

const ES_TABLES: &str = "items,refs,notes,dups";

macro_rules! search_engine_fixture {
    ($name:ident, $label:literal, $doc:literal, $skipped:expr) => {
        #[doc = $doc]
        #[derive(Debug, Default, Clone, Copy)]
        pub struct $name;

        impl SqlFixture for $name {
            fn label(&self) -> &str {
                $label
            }
            fn driver_id(&self) -> &str {
                "elasticsearch"
            }
            fn identifier_quote(&self) -> &str {
                "\""
            }
            fn supports_schemas(&self) -> bool {
                false
            }
            fn supports_create_database(&self) -> bool {
                false
            }
            fn supports_transactions(&self) -> bool {
                false
            }
            fn supports_foreign_keys(&self) -> bool {
                false
            }
            fn supports_primary_keys(&self) -> bool {
                false
            }
            fn skip_scenario(&self, scenario: &str) -> Option<&'static str> {
                ES_SKIPPED.iter().chain($skipped).find(|(name, _)| *name == scenario).map(|(_, why)| *why)
            }
            fn admin_uri(&self, uri: &str) -> Option<String> {
                Some(uri.to_owned())
            }
            fn admin_setup(&self, _uri: &str) -> Vec<String> {
                elasticsearch_bulk_numbers()
            }
            fn current_database_query(&self) -> String {
                // The navigator's one database is the cluster's name.
                "GET /_cluster/health?filter_path=cluster_name".into()
            }
            fn create_scratch(&self, _scratch: &Scratch) -> Vec<String> {
                // The cluster has one namespace of indices: a scenario's tables are the four
                // indices of the contract, removed first in case a run left them behind.
                vec![format!("DELETE {ES_TABLES}?ignore_unavailable=true")]
            }
            fn drop_scratch(&self, _scratch: &Scratch) -> Vec<String> {
                vec![format!("DELETE {ES_TABLES}?ignore_unavailable=true")]
            }
            fn create_tables(&self, _scratch: &Scratch) -> Vec<String> {
                let fields = |properties: &str| format!("{{\"mappings\":{{\"properties\":{{{properties}}}}}}}");
                vec![
                    format!("PUT items {}", fields("\"tenant\":{\"type\":\"integer\"},\"id\":{\"type\":\"integer\"},\"name\":{\"type\":\"keyword\"},\"qty\":{\"type\":\"integer\"}")),
                    format!("PUT refs {}", fields("\"id\":{\"type\":\"integer\"},\"tenant\":{\"type\":\"integer\"},\"item_id\":{\"type\":\"integer\"}")),
                    format!("PUT notes {}", fields("\"owner\":{\"type\":\"keyword\"},\"body\":{\"type\":\"keyword\"}")),
                    format!("PUT dups {}", fields("\"k\":{\"type\":\"integer\"},\"v\":{\"type\":\"integer\"}")),
                ]
            }
            fn table(&self, _scratch: &Scratch, table: &str) -> String {
                table.to_owned()
            }
            fn delete_all(&self, table: &str) -> String {
                format!("POST {table}/_delete_by_query?refresh=true {{\"query\":{{\"match_all\":{{}}}}}}")
            }
            fn numbers(&self, n: u64) -> String {
                format!("SELECT n FROM cfnumbers WHERE n <= {n} ORDER BY n")
            }
            fn slow_query(&self, _seconds: u32) -> String {
                elasticsearch_slow_query()
            }
            fn backend_id_query(&self) -> String {
                "GET /_cluster/health?filter_path=cluster_name".into()
            }
            fn interrupt_backend_statement(&self, _id: &str) -> String {
                // Cancels every running search of the (dedicated test) cluster.
                "POST _tasks/_cancel?actions=indices:data/read/*".into()
            }
            fn write_statements(&self, _scratch: &Scratch) -> Vec<String> {
                (1..=3)
                    .map(|id| format!("POST items/_doc?refresh=true {{\"tenant\":9,\"id\":{id},\"name\":\"w{id}\",\"qty\":{id}}}"))
                    .collect()
            }
            fn write_returning_statements(&self, _scratch: &Scratch) -> Vec<String> {
                Vec::new()
            }
            fn grant_statement(&self, _scratch: &Scratch) -> String {
                "PUT _security/role/cf_nobody {}".into()
            }
            fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
                json!({
                    "parent": null,
                    "database": scratch.database,
                    "payload": {"database": scratch.database},
                    "cursor": null,
                    "limit": 0
                })
            }
            fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
                SqlObjectRef {
                    database: Some(scratch.database.clone()),
                    schema: None,
                    object: table.to_owned(),
                }
            }
            fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
                MutationTarget {
                    database: Some(scratch.database.clone()),
                    object: table.to_owned(),
                    identity: json!({}),
                }
            }
            fn drop_database(&self, _name: &str) -> Vec<String> {
                Vec::new()
            }
        }
    };
}

pub(crate) const OPENSEARCH_SKIPPED: &[(&str, &str)] =
    &[("navigator_filter", "the server's own indices (`top_queries-...`) contain `_`: the filter scenario expects none")];

search_engine_fixture!(
    ElasticsearchFixture,
    "elasticsearch",
    "Elasticsearch (8.x): see `ES_SKIPPED` for what a search engine cannot run of the suite.",
    &[]
);

search_engine_fixture!(
    OpenSearchFixture,
    "opensearch",
    "OpenSearch (2.x), served by the same driver. The server keeps indices of its own (`top_queries-*`) that the navigator lists.",
    OPENSEARCH_SKIPPED
);

/// What of the suite DynamoDB cannot run: PartiQL has no `COUNT`, no `WITH`, no script and no unconditional `DELETE`, and no
/// statement runs for a set time. The live tests of `dbengine-dynamodb` cover what it has instead.
pub(crate) const DYNAMODB_SKIPPED: [(&str, &str); 6] = [
    ("query_not_pageable", "PartiQL has no WITH and no COUNT(*); paging refusals of writes are covered by the driver's tests"),
    ("query_script_last_result_set", "DynamoDB runs one statement per request"),
    ("query_confirmation", "PartiQL deletes one item by its whole key: there is no unconditional DELETE to confirm and run"),
    ("query_cancelled", "no statement runs for a set time; a cancel of a silent server is covered by the driver's unit tests"),
    ("mutation_crud", "the scenario counts rows with COUNT(*), which PartiQL has not; covered by the live tests"),
    ("mutation_batch", "the scenario counts with COUNT(*) and changes one row twice, which a transaction cannot; covered by the live tests"),
];

/// Amazon DynamoDB. Tables belong to the account, not to a namespace of their own, and no statement creates one: the test creates
/// them before the run (`items(tenant N, id N)`, `refs(id N)`, `notes(owner S)`, `dups(k N)`, `cfone(k N)` with the item
/// `{k: 1, a: 1, b: 'x', region: <region>}` and `cfnumbers(p N, n N)` holding `n` = 1..=100005 under `p` = 0).
#[derive(Debug, Default, Clone, Copy)]
pub struct DynamoDbFixture;

/// The items of `items` a scenario leaves behind, removed with its scratch.
const DYNAMODB_KEYS: [(u32, u32); 4] = [(0, 0), (4, 1), (4, 2), (4, 3)];

impl SqlFixture for DynamoDbFixture {
    fn label(&self) -> &str {
        "dynamodb"
    }
    fn driver_id(&self) -> &str {
        "dynamodb"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        false
    }
    fn supports_create_database(&self) -> bool {
        false
    }
    fn supports_transactions(&self) -> bool {
        false
    }
    fn supports_foreign_keys(&self) -> bool {
        false
    }
    fn supports_views(&self) -> bool {
        false
    }
    fn supports_keyless_tables(&self) -> bool {
        false
    }
    fn supports_external_interrupt(&self) -> bool {
        false
    }
    fn skip_scenario(&self, scenario: &str) -> Option<&'static str> {
        DYNAMODB_SKIPPED.iter().find(|(name, _)| *name == scenario).map(|(_, why)| *why)
    }
    fn current_database_query(&self) -> String {
        // The navigator's one database is the region.
        "SELECT region FROM \"cfone\" WHERE k = 1".into()
    }
    fn create_scratch(&self, _scratch: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn drop_scratch(&self, _scratch: &Scratch) -> Vec<String> {
        DYNAMODB_KEYS.iter().map(|(tenant, id)| format!("DELETE FROM \"items\" WHERE tenant = {tenant} AND id = {id}")).collect()
    }
    fn create_tables(&self, scratch: &Scratch) -> Vec<String> {
        // Attributes exist where an item has them: one item gives `items` its `name` and `qty`.
        let mut statements = self.drop_scratch(scratch);
        statements.push("INSERT INTO \"items\" VALUE {'tenant': 0, 'id': 0, 'name': 'sample', 'qty': 0}".into());
        statements
    }
    fn table(&self, _scratch: &Scratch, table: &str) -> String {
        format!("\"{table}\"")
    }
    fn select_row(&self, _columns: &str) -> String {
        "SELECT a, b FROM \"cfone\" WHERE k = 1".into()
    }
    fn numbers(&self, n: u64) -> String {
        format!("SELECT n FROM \"cfnumbers\" WHERE p = 0 AND n <= {n}")
    }
    fn slow_query(&self, _seconds: u32) -> String {
        "SELECT a FROM \"cfone\" WHERE k = 1".into()
    }
    fn backend_id_query(&self) -> String {
        self.slow_query(0)
    }
    fn interrupt_backend_statement(&self, _id: &str) -> String {
        self.slow_query(0)
    }
    fn write_statements(&self, _scratch: &Scratch) -> Vec<String> {
        (1..=3).map(|id| format!("INSERT INTO \"items\" VALUE {{'tenant': 9, 'id': {id}}}")).collect()
    }
    fn write_returning_statements(&self, _scratch: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn grant_statement(&self, _scratch: &Scratch) -> String {
        "GRANT SELECT ON items TO nobody".into()
    }
    fn navigator_tables_request(&self, scratch: &Scratch) -> Value {
        json!({
            "parent": null,
            "database": scratch.database,
            "payload": {"database": scratch.database},
            "cursor": null,
            "limit": 0
        })
    }
    fn object_ref(&self, scratch: &Scratch, table: &str) -> SqlObjectRef {
        SqlObjectRef { database: Some(scratch.database.clone()), schema: None, object: table.to_owned() }
    }
    fn mutation_target(&self, scratch: &Scratch, table: &str) -> MutationTarget {
        MutationTarget { database: Some(scratch.database.clone()), object: table.to_owned(), identity: json!({}) }
    }
    fn drop_database(&self, _name: &str) -> Vec<String> {
        Vec::new()
    }
}
