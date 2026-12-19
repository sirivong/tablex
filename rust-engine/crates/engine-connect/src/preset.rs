//! Connection presets: a database that speaks the protocol of one of the drivers (TiDB speaks
//! MySQL, CockroachDB speaks PostgreSQL, ...) is a **preset on top of that driver kind**, not a
//! driver of its own. A preset names the kind, the port and user a new connection starts with, and
//! the [`Quirk`]s of the engine: what the protocol's usual catalog queries or admin commands ask for
//! and the engine does not have, so the app turns that feature off instead of showing an error.
//!
//! The choice is saved as `"preset": "<id>"` at the top of the record's `network_settings_json`
//! (the record's `db_type` stays the driver kind). An older tablex reads such a record as a plain
//! connection of that kind: it ignores the key and keeps it when it saves the other settings, see
//! [`crate::tunnel::ssh::SshSettings::write_into`]. A newer tablex finding an id it does not know
//! reads the connection as the plain kind as well.

use crate::records::ConnectionKind;
use serde_json::Value;

/// Something the protocol's own tooling assumes and this engine lacks. A feature that needs it is
/// off for the preset (or goes another way), never an error message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quirk {
    /// No `Process List`: the engine has no session list the kind's query can read, or cannot end a statement it lists.
    NoProcessList,
    /// The server has no `pg_get_triggerdef`: the PostgreSQL driver lists triggers without their definition.
    NoTriggerDefinitions,
    /// The server has no `pg_attribute.attgenerated` (a PostgreSQL before 12 underneath): no column is a generated one.
    NoGeneratedColumns,
    /// `transaction_timestamp()` and `statement_timestamp()` differ outside a transaction block, so a PostgreSQL
    /// driver cannot tell with them whether one is open: it asks `SHOW transaction_status`.
    TransactionStatusVariable,
    /// The server rejects the `expireAfterSeconds` index option: the New Index form has no TTL field.
    NoTtlIndexes,
    /// The server has no partitioned tables (no `pg_class.relispartition`): the Partitions folder and tab are not offered, and the
    /// partitions of a table are not left out of the Tables list.
    NoPartitions,
    /// A unique-key table has no `PRIMARY` key, but the server enforces the unique key and updates by it (Apache Doris): the MySQL
    /// driver reads the unique key columns as the primary key, so the grid edits by them.
    UniqueKeyIsPrimary,
    /// The server prepares only a one-row `SELECT` by key (Apache Doris), or no `UPDATE` (StarRocks): the MySQL driver sends the catalog reads and the keyed
    /// changes as text, with the values inline.
    NoPreparedStatements,
    /// The server takes no `LIMIT` on `UPDATE` and `DELETE` (StarRocks, Apache Doris): the MySQL driver leaves it off a keyed change.
    NoDmlLimit,
    /// The server has neither `transaction_timestamp()` nor `SHOW transaction_status` (Materialize, QuestDB): the PostgreSQL driver
    /// cannot tell whether a session is inside a transaction, and takes it for outside one.
    NoTransactionProbe,
    /// The server's `pg_catalog` is partial (Materialize, QuestDB): the PostgreSQL driver reads schemas, tables, views and columns from
    /// `information_schema` and reads no keys, indexes or triggers, and the navigator lists no functions, sequences, types or
    /// extensions.
    InformationSchemaCatalog,
    /// The server takes no `LIMIT .. OFFSET ..` on a subquery with a column alias list (QuestDB): the PostgreSQL driver runs a read as
    /// written and skips the rows before the page itself.
    NoSubqueryPaging,
    /// The server has no `START TRANSACTION READ ONLY` (StarRocks, Apache Doris): the MySQL driver runs a later page of a read without the
    /// read-only scope.
    NoReadOnlyScope,
    /// The server's plan is not the one the kind's `EXPLAIN` prints (OceanBase has its own text and JSON plan, Databend a text tree): Explain says
    /// so instead of failing to read the plan.
    NoExplain,
    /// No native dump tool reads the server (PGlite: `pg_dump` needs a connection of its own, and the server takes one at a time; Databend:
    /// `mysqldump` needs catalog tables it lacks): Backup and Restore are not offered.
    NoBackup,
    /// The server has TLS only when its operator set it up (self-hosted OceanBase, Databend and openGauss, a PolarDB cluster with SSL turned on), or not at all (PGlite): a new connection
    /// to a remote host starts with the TLS tab on Default, not on Require.
    NoDefaultTls,
    /// The server's role catalog is not the kind's (openGauss has no `rolbypassrls` and its own grant model): Users & Privileges is not offered.
    NoAccounts,
    /// The server's dependency catalogs are not the kind's (openGauss has no `to_regclass` and prints a function as a row set): the
    /// Dependencies dialog is not offered.
    NoDependencies,
}

impl Quirk {
    /// The id the driver is told in the connect request (`quirks`), for a quirk a driver works around.
    pub const fn driver_id(self) -> Option<&'static str> {
        match self {
            Self::NoProcessList
            | Self::NoTtlIndexes
            | Self::NoPartitions
            | Self::NoExplain
            | Self::NoBackup
            | Self::NoDefaultTls
            | Self::NoAccounts
            | Self::NoDependencies => None,
            Self::UniqueKeyIsPrimary => Some("unique-key-is-primary"),
            Self::NoPreparedStatements => Some("no-prepared-statements"),
            Self::NoDmlLimit => Some("no-dml-limit"),
            Self::NoTransactionProbe => Some("no-transaction-probe"),
            Self::InformationSchemaCatalog => Some("information-schema-catalog"),
            Self::NoSubqueryPaging => Some("no-subquery-paging"),
            Self::NoReadOnlyScope => Some("no-read-only-scope"),
            Self::NoTriggerDefinitions => Some("no-trigger-definitions"),
            Self::NoGeneratedColumns => Some("no-generated-columns"),
            Self::TransactionStatusVariable => Some("transaction-status-variable"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    /// What is persisted. Lowercase ASCII, never renamed once shipped.
    pub id: &'static str,
    pub label: &'static str,
    /// The driver that serves it.
    pub kind: ConnectionKind,
    /// The port of a new connection.
    pub port: u16,
    /// The user of a new connection (`""` = none suggested).
    pub user: &'static str,
    /// The database of a new connection (`""` = the driver's own default).
    pub database: &'static str,
    /// The service takes only TLS connections, or has TLS on by default (a managed cloud service). A new connection starts
    /// with it on: the Secure switch of a Redis connection (`rediss://`). PostgreSQL, MySQL and SQL Server connections to a
    /// remote host already start with TLS.
    pub tls: bool,
    pub quirks: &'static [Quirk],
}

impl Preset {
    pub fn has(&self, quirk: Quirk) -> bool {
        self.quirks.contains(&quirk)
    }

    /// The quirks a driver is told about when it connects.
    pub fn driver_quirks(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.quirks.iter().filter_map(|quirk| quirk.driver_id())
    }
}

/// The key of `network_settings_json` that holds the preset id.
pub const KEY: &str = "preset";

/// Every preset that has been checked against a live server (PolarDB is cloud-only: its two are checked against the vendor's
/// product page, which says it is fully compatible with MySQL and with PostgreSQL), in the order the New Connection dialog lists them.
pub const PRESETS: &[Preset] = &[
    Preset {
        id: "tidb",
        label: "TiDB",
        kind: ConnectionKind::Mysql,
        port: 4000,
        user: "root",
        database: "",
        tls: false,
        quirks: &[],
    },
    Preset {
        id: "yugabytedb",
        label: "YugabyteDB",
        kind: ConnectionKind::Postgres,
        port: 5433,
        user: "yugabyte",
        database: "yugabyte",
        tls: false,
        quirks: &[Quirk::NoGeneratedColumns],
    },
    Preset {
        id: "cockroachdb",
        label: "CockroachDB",
        kind: ConnectionKind::Postgres,
        port: 26257,
        user: "root",
        database: "defaultdb",
        tls: false,
        quirks: &[Quirk::NoProcessList, Quirk::NoTriggerDefinitions, Quirk::TransactionStatusVariable],
    },
    Preset {
        id: "valkey",
        label: "Valkey",
        kind: ConnectionKind::Redis,
        port: 6379,
        user: "",
        database: "",
        tls: false,
        quirks: &[],
    },
    Preset {
        id: "ferretdb",
        label: "FerretDB",
        kind: ConnectionKind::Mongodb,
        port: 27017,
        user: "",
        database: "",
        tls: false,
        quirks: &[Quirk::NoTtlIndexes],
    },
    Preset {
        id: "timescaledb",
        label: "TimescaleDB",
        kind: ConnectionKind::Postgres,
        port: 5432,
        user: "postgres",
        database: "",
        tls: false,
        quirks: &[],
    },
    Preset {
        id: "dolt",
        label: "Dolt",
        kind: ConnectionKind::Mysql,
        port: 3306,
        user: "root",
        database: "",
        tls: false,
        quirks: &[Quirk::NoProcessList],
    },
    Preset {
        id: "dragonfly",
        label: "Dragonfly",
        kind: ConnectionKind::Redis,
        port: 6379,
        user: "",
        database: "",
        tls: false,
        quirks: &[],
    },
    Preset {
        id: "keydb",
        label: "KeyDB",
        kind: ConnectionKind::Redis,
        port: 6379,
        user: "",
        database: "",
        tls: false,
        quirks: &[],
    },
    Preset {
        id: "redshift",
        label: "Amazon Redshift",
        kind: ConnectionKind::Postgres,
        port: 5439,
        user: "awsuser",
        database: "dev",
        tls: true,
        quirks: &[Quirk::NoProcessList, Quirk::NoTriggerDefinitions, Quirk::NoGeneratedColumns, Quirk::NoPartitions],
    },
    Preset {
        id: "neon",
        label: "Neon",
        kind: ConnectionKind::Postgres,
        port: 5432,
        user: "neondb_owner",
        database: "neondb",
        tls: true,
        quirks: &[],
    },
    Preset {
        id: "supabase",
        label: "Supabase",
        kind: ConnectionKind::Postgres,
        port: 5432,
        user: "postgres",
        database: "postgres",
        tls: true,
        quirks: &[],
    },
    Preset {
        id: "materialize",
        label: "Materialize",
        kind: ConnectionKind::Postgres,
        port: 6875,
        user: "materialize",
        database: "materialize",
        tls: false,
        quirks: &[Quirk::NoProcessList, Quirk::NoPartitions, Quirk::NoTransactionProbe, Quirk::InformationSchemaCatalog],
    },
    Preset {
        id: "questdb",
        label: "QuestDB",
        kind: ConnectionKind::Postgres,
        port: 8812,
        user: "admin",
        database: "qdb",
        tls: false,
        quirks: &[Quirk::NoProcessList, Quirk::NoPartitions, Quirk::NoTransactionProbe, Quirk::InformationSchemaCatalog, Quirk::NoSubqueryPaging],
    },
    Preset {
        id: "starrocks",
        label: "StarRocks",
        kind: ConnectionKind::Mysql,
        port: 9030,
        user: "root",
        database: "",
        tls: false,
        quirks: &[Quirk::NoProcessList, Quirk::NoPreparedStatements, Quirk::NoDmlLimit, Quirk::NoReadOnlyScope],
    },
    Preset {
        id: "doris",
        label: "Apache Doris",
        kind: ConnectionKind::Mysql,
        port: 9030,
        user: "root",
        database: "",
        tls: false,
        quirks: &[Quirk::NoProcessList, Quirk::UniqueKeyIsPrimary, Quirk::NoPreparedStatements, Quirk::NoDmlLimit, Quirk::NoReadOnlyScope],
    },
    Preset {
        id: "singlestore",
        label: "SingleStore",
        kind: ConnectionKind::Mysql,
        port: 3306,
        user: "root",
        database: "",
        tls: false,
        quirks: &[],
    },
    Preset {
        id: "planetscale",
        label: "PlanetScale",
        kind: ConnectionKind::Mysql,
        port: 3306,
        user: "",
        database: "",
        tls: true,
        quirks: &[Quirk::NoProcessList],
    },
    Preset {
        id: "azuresql",
        label: "Azure SQL Database",
        kind: ConnectionKind::Mssql,
        port: 1433,
        user: "",
        database: "",
        tls: true,
        quirks: &[],
    },
    Preset {
        id: "elasticache",
        label: "Amazon ElastiCache",
        kind: ConnectionKind::Redis,
        port: 6379,
        user: "",
        database: "",
        tls: true,
        quirks: &[],
    },
    Preset {
        id: "memorydb",
        label: "Amazon MemoryDB",
        kind: ConnectionKind::Redis,
        port: 6379,
        user: "",
        database: "",
        tls: true,
        quirks: &[],
    },
    Preset {
        id: "oceanbase",
        label: "OceanBase",
        kind: ConnectionKind::Mysql,
        port: 2881,
        user: "root@test",
        database: "",
        tls: false,
        quirks: &[Quirk::NoExplain, Quirk::NoDefaultTls],
    },
    Preset {
        id: "databend",
        label: "Databend",
        kind: ConnectionKind::Mysql,
        port: 3307,
        user: "root",
        database: "",
        tls: false,
        quirks: &[Quirk::NoProcessList, Quirk::NoPreparedStatements, Quirk::NoDmlLimit, Quirk::NoReadOnlyScope, Quirk::NoExplain, Quirk::NoBackup, Quirk::NoDefaultTls],
    },
    Preset {
        id: "pglite",
        label: "PGlite",
        kind: ConnectionKind::Postgres,
        port: 5432,
        user: "postgres",
        database: "postgres",
        tls: false,
        quirks: &[Quirk::NoProcessList, Quirk::NoBackup, Quirk::NoDefaultTls],
    },
    Preset {
        id: "polardbmysql",
        label: "PolarDB for MySQL",
        kind: ConnectionKind::Mysql,
        port: 3306,
        user: "",
        database: "",
        tls: false,
        quirks: &[Quirk::NoDefaultTls],
    },
    Preset {
        id: "polardbpostgres",
        label: "PolarDB for PostgreSQL",
        kind: ConnectionKind::Postgres,
        port: 5432,
        user: "",
        database: "",
        tls: false,
        quirks: &[Quirk::NoDefaultTls],
    },
    Preset {
        id: "opengauss",
        label: "openGauss",
        kind: ConnectionKind::Postgres,
        port: 5432,
        user: "gaussdb",
        database: "postgres",
        tls: false,
        quirks: &[Quirk::NoPartitions, Quirk::NoBackup, Quirk::NoAccounts, Quirk::NoDependencies, Quirk::NoDefaultTls],
    },
    // Speaks CQL on the Cassandra driver (the keyspaces, tables, views and types of `system_schema`, which Scylla has too).
    Preset {
        id: "scylladb",
        label: "ScyllaDB",
        kind: ConnectionKind::Cassandra,
        port: 9042,
        user: "",
        database: "",
        tls: false,
        quirks: &[],
    },
    // Speaks the REST API of Elasticsearch: the same driver, which tells the server by what it answers, and its SQL (`_plugins/_sql`).
    Preset {
        id: "opensearch",
        label: "OpenSearch",
        kind: ConnectionKind::Elasticsearch,
        port: 9200,
        user: "admin",
        database: "",
        tls: true,
        quirks: &[],
    },
];

/// The connect request a driver gets: the URI, and the preset's quirks the driver works around (`quirks`). A
/// driver that does not know a quirk, or any, ignores the key.
pub fn driver_connect_request(uri: &str, preset: Option<&Preset>) -> String {
    let quirks: Vec<&str> = preset.map(|preset| preset.driver_quirks().collect()).unwrap_or_default();
    if quirks.is_empty() {
        serde_json::json!({ "uri": uri }).to_string()
    } else {
        serde_json::json!({ "uri": uri, "quirks": quirks }).to_string()
    }
}

pub fn by_id(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.id == id)
}

/// The preset a connection's `network_settings_json` names, if it is one this version knows.
pub fn of_network_json(network_settings_json: &str) -> Option<&'static Preset> {
    let root: Value = serde_json::from_str(network_settings_json).ok()?;
    by_id(root.get(KEY)?.as_str()?)
}

/// `network_settings_json` with the preset set (`None` removes it); every other key stays. A text
/// that is not a JSON object is returned as it is: the caller repairs it elsewhere.
pub fn write_into(network_settings_json: &str, preset: Option<&Preset>) -> String {
    let mut root = match serde_json::from_str::<Value>(network_settings_json) {
        Ok(Value::Object(root)) => root,
        _ if network_settings_json.trim().is_empty() => serde_json::Map::new(),
        _ => return network_settings_json.to_owned(),
    };
    match preset {
        Some(preset) => root.insert(KEY.into(), Value::String(preset.id.into())),
        None => root.remove(KEY),
    };
    Value::Object(root).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_lowercase_and_each_names_a_supported_kind() {
        for (index, preset) in PRESETS.iter().enumerate() {
            assert!(preset.id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()), "{}", preset.id);
            assert!(preset.kind.is_supported() && !preset.kind.is_file_database());
            assert!(PRESETS[index + 1..].iter().all(|other| other.id != preset.id), "{} twice", preset.id);
        }
    }

    #[test]
    fn the_id_round_trips_through_the_network_settings_and_keeps_other_keys() {
        let preset = by_id("tidb").unwrap();
        let written = write_into(r#"{"ssh":{"isEnabled":true},"future":1}"#, Some(preset));
        assert_eq!(of_network_json(&written), Some(preset));
        let value: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(value["ssh"]["isEnabled"], true);
        assert_eq!(value["future"], 1);
        let cleared: Value = serde_json::from_str(&write_into(&written, None)).unwrap();
        assert!(cleared.get(KEY).is_none() && cleared["future"] == 1);
        assert_eq!(of_network_json(&write_into("", Some(preset))), Some(preset));
    }

    #[test]
    fn the_driver_is_told_only_the_quirks_it_works_around() {
        let cockroach = by_id("cockroachdb").unwrap();
        assert!(cockroach.has(Quirk::NoProcessList) && cockroach.has(Quirk::NoTriggerDefinitions));
        assert_eq!(cockroach.driver_quirks().collect::<Vec<_>>(), ["no-trigger-definitions", "transaction-status-variable"]);
        assert_eq!(by_id("yugabytedb").unwrap().driver_quirks().collect::<Vec<_>>(), ["no-generated-columns"]);
        assert_eq!(by_id("tidb").unwrap().driver_quirks().count(), 0);
        let request = |preset| serde_json::from_str::<Value>(&driver_connect_request("postgresql://h", preset)).unwrap();
        assert_eq!(request(None), serde_json::json!({ "uri": "postgresql://h" }));
        assert_eq!(
            request(Some(cockroach)),
            serde_json::json!({ "uri": "postgresql://h", "quirks": ["no-trigger-definitions", "transaction-status-variable"] })
        );
    }

    #[test]
    fn a_service_preset_names_its_driver_and_what_a_new_connection_starts_with() {
        use ConnectionKind::{Cassandra, Elasticsearch, Mssql, Mysql, Postgres, Redis};
        for (id, kind, port, user, database, tls) in [
            ("redshift", Postgres, 5439, "awsuser", "dev", true),
            ("neon", Postgres, 5432, "neondb_owner", "neondb", true),
            ("supabase", Postgres, 5432, "postgres", "postgres", true),
            ("materialize", Postgres, 6875, "materialize", "materialize", false),
            ("questdb", Postgres, 8812, "admin", "qdb", false),
            ("singlestore", Mysql, 3306, "root", "", false),
            ("starrocks", Mysql, 9030, "root", "", false),
            ("doris", Mysql, 9030, "root", "", false),
            ("oceanbase", Mysql, 2881, "root@test", "", false),
            ("databend", Mysql, 3307, "root", "", false),
            ("pglite", Postgres, 5432, "postgres", "postgres", false),
            ("polardbmysql", Mysql, 3306, "", "", false),
            ("polardbpostgres", Postgres, 5432, "", "", false),
            ("opengauss", Postgres, 5432, "gaussdb", "postgres", false),
            ("planetscale", Mysql, 3306, "", "", true),
            ("azuresql", Mssql, 1433, "", "", true),
            ("elasticache", Redis, 6379, "", "", true),
            ("memorydb", Redis, 6379, "", "", true),
            ("scylladb", Cassandra, 9042, "", "", false),
            ("opensearch", Elasticsearch, 9200, "admin", "", true),
        ] {
            let preset = by_id(id).unwrap_or_else(|| panic!("{id} is a preset"));
            assert_eq!((preset.kind, preset.port, preset.user, preset.database, preset.tls), (kind, port, user, database, tls), "{id}");
        }
    }

    /// What a server lacks is a quirk only where a feature of the app or a statement of a driver would break. Redshift is a PostgreSQL 8
    /// fork: no session list the Process List reads, no triggers, no generated columns, no partitioned tables. PlanetScale is a
    /// Vitess cluster behind a MySQL endpoint: it does not list or end the sessions of a connection. Materialize and QuestDB speak the
    /// PostgreSQL protocol over a partial `pg_catalog`; StarRocks and Apache Doris the MySQL one over a partial `information_schema`
    /// and a SQL that prepares and updates less. OceanBase prints its own plan, Databend a text tree: neither is read as the kind's
    /// plan. Databend also has no `PROCESSLIST` table or status counters, takes no prepared statement and no `LIMIT` on a change, and
    /// `mysqldump` stops on it; PGlite is a single backend that has no sessions to list and no statistics, and `pg_dump` needs a
    /// connection of its own and a server version it knows. PolarDB is the vendor's MySQL and PostgreSQL service: nothing is off but
    /// TLS by default, which the cluster has only once its SSL is turned on. openGauss is a PostgreSQL 9.2 fork the driver tells by its
    /// `version()` and reads the catalog of in its own way; what is off is what the app reads or runs in the kind's way: the partitions
    /// (no `pg_inherits` tables), `pg_dump`, the role catalog and the dependency catalogs.
    #[test]
    fn the_service_presets_turn_off_what_their_server_lacks() {
        use Quirk::*;
        for (id, quirks) in [
            ("redshift", &[NoProcessList, NoTriggerDefinitions, NoGeneratedColumns, NoPartitions][..]),
            ("planetscale", &[NoProcessList]),
            ("materialize", &[NoProcessList, NoPartitions, NoTransactionProbe, InformationSchemaCatalog]),
            ("questdb", &[NoProcessList, NoPartitions, NoTransactionProbe, InformationSchemaCatalog, NoSubqueryPaging]),
            ("starrocks", &[NoProcessList, NoPreparedStatements, NoDmlLimit, NoReadOnlyScope]),
            ("doris", &[NoProcessList, UniqueKeyIsPrimary, NoPreparedStatements, NoDmlLimit, NoReadOnlyScope]),
            ("oceanbase", &[NoExplain, NoDefaultTls]),
            ("databend", &[NoProcessList, NoPreparedStatements, NoDmlLimit, NoReadOnlyScope, NoExplain, NoBackup, NoDefaultTls]),
            ("pglite", &[NoProcessList, NoBackup, NoDefaultTls]),
            ("polardbmysql", &[NoDefaultTls]),
            ("polardbpostgres", &[NoDefaultTls]),
            ("opengauss", &[NoPartitions, NoBackup, NoAccounts, NoDependencies, NoDefaultTls]),
            ("neon", &[]),
            ("supabase", &[]),
            ("singlestore", &[]),
            ("azuresql", &[]),
            ("elasticache", &[]),
            ("memorydb", &[]),
            ("scylladb", &[]),
            ("opensearch", &[]),
        ] {
            assert_eq!(by_id(id).unwrap().quirks, quirks, "{id}");
        }
        let told = |id: &str| by_id(id).unwrap().driver_quirks().collect::<Vec<_>>();
        assert_eq!(told("redshift"), ["no-trigger-definitions", "no-generated-columns"]);
        assert_eq!(told("materialize"), ["no-transaction-probe", "information-schema-catalog"]);
        assert_eq!(told("questdb"), ["no-transaction-probe", "information-schema-catalog", "no-subquery-paging"]);
        assert_eq!(told("starrocks"), ["no-prepared-statements", "no-dml-limit", "no-read-only-scope"]);
        assert_eq!(told("doris"), ["unique-key-is-primary", "no-prepared-statements", "no-dml-limit", "no-read-only-scope"]);
        // OceanBase and PGlite are told nothing: the MySQL and the PostgreSQL driver read them as the plain kind. Databend's catalog reads
        // and keyed changes go as text; the rest of what is off is the app's (Explain, Backup, TLS, Process List).
        // openGauss too: the driver tells it by `version()`, which is how a plain PostgreSQL connection to it works as well.
        assert_eq!(
            [told("oceanbase"), told("pglite"), told("polardbmysql"), told("polardbpostgres"), told("opengauss")].iter().map(Vec::len).sum::<usize>(),
            0
        );
        assert_eq!(told("databend"), ["no-prepared-statements", "no-dml-limit", "no-read-only-scope"]);
        // The drivers that take a quirk are the PostgreSQL and the MySQL one; the others are told nothing.
        for preset in PRESETS.iter().filter(|preset| !matches!(preset.kind, ConnectionKind::Postgres | ConnectionKind::Mysql)) {
            assert_eq!(preset.driver_quirks().count(), 0, "{}", preset.id);
        }
        // An older driver ignores the key and every id it does not know (the connect request is the same JSON), so a preset that
        // needs a newer driver connects with an older one as a plain server of its kind.
        let request: Value = serde_json::from_str(&driver_connect_request("mysql://h:9030", by_id("doris"))).unwrap();
        assert_eq!(request["uri"], "mysql://h:9030");
        assert_eq!(request["quirks"], serde_json::json!(["unique-key-is-primary", "no-prepared-statements", "no-dml-limit", "no-read-only-scope"]));
    }

    #[test]
    fn an_unknown_id_or_damaged_text_reads_as_no_preset() {
        assert_eq!(of_network_json(r#"{"preset":"from-the-future"}"#), None);
        assert_eq!(of_network_json(r#"{"preset":5}"#), None);
        assert_eq!(of_network_json("not json"), None);
        assert_eq!(of_network_json("{}"), None);
        assert_eq!(write_into("not json", by_id("tidb")), "not json");
    }
}
