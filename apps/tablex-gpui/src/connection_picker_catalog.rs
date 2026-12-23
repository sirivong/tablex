use crate::connections::ConnectionKind;
use engine_connect::preset::{self, Preset};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PickerCategory {
    Relational,
    Analytics,
    Lightweight,
    DocsCacheSearch,
    GraphVector,
    TimeSeries,
    MessageQueues,
    RegistryConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PickerEntry {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) category: PickerCategory,
    pub(crate) kind: Option<ConnectionKind>,
    pub(crate) monogram: &'static str,
}

impl PickerEntry {
    /// The database this tile stands for on top of its kind's driver (TiDB on MySQL, ...).
    pub(crate) fn preset(self) -> Option<&'static Preset> {
        preset::by_id(self.id)
    }
}

impl PickerCategory {
    pub(crate) const fn all() -> [Self; 8] {
        [
            Self::Relational,
            Self::Analytics,
            Self::Lightweight,
            Self::DocsCacheSearch,
            Self::GraphVector,
            Self::TimeSeries,
            Self::MessageQueues,
            Self::RegistryConfig,
        ]
    }

    /// The English name (scenario telemetry and tests); the dialog draws the interface-language one.
    #[cfg(any(test, feature = "ui-scenarios"))]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Relational => "Relational",
            Self::Analytics => "Analytics",
            Self::Lightweight => "Lightweight",
            Self::DocsCacheSearch => "Docs/Cache/Search",
            Self::GraphVector => "Graph/Vector",
            Self::TimeSeries => "Time series",
            Self::MessageQueues => "Message queues",
            Self::RegistryConfig => "Registry/Config",
        }
    }
}

impl PickerCategory {
    /// True when the category lists at least one connection kind the app can
    /// open today; empty categories are hidden from the picker.
    pub(crate) fn has_available(self, drivers: &DriverAvailability) -> bool {
        available_entries(self, drivers).next().is_some()
    }
}

/// Where a kind's driver stands, for the picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DriverPresence {
    /// Usable now (the driver is installed).
    Ready,
    /// Not installed but in the driver catalog: the tile hints that it downloads first.
    Download,
    /// Not installed and not in the driver catalog, which was not fetched during this run and may
    /// predate the driver: shown like `Download`.
    Unlisted,
    /// No driver at all: hidden.
    Missing,
}

/// What the picker knows about drivers. `Unknown` (the driver store has not
/// been read yet) lists every supported kind, as before drivers were
/// downloadable.
#[derive(Clone, Debug, Default)]
pub(crate) struct DriverAvailability {
    known: Option<(HashSet<String>, HashSet<String>)>,
    /// Ids the catalog lists, when it was not fetched during this run: a driver in neither it nor
    /// the installed set may be newer than it.
    stale_listed: Option<HashSet<String>>,
}

impl DriverAvailability {
    /// `installed`: ids of installed, enabled drivers; `downloadable`: ids the
    /// catalog offers for install.
    pub(crate) fn known(installed: HashSet<String>, downloadable: HashSet<String>) -> Self {
        Self {
            known: Some((installed, downloadable)),
            stale_listed: None,
        }
    }

    /// The catalog behind this was not fetched during this run; `listed`: every driver id it
    /// lists (whatever its state).
    pub(crate) fn with_stale_catalog(mut self, listed: HashSet<String>) -> Self {
        self.stale_listed = Some(listed);
        self
    }

    /// Whether a supported kind's driver is neither installed nor in the stale catalog.
    pub(crate) fn has_unlisted(&self) -> bool {
        CATALOG
            .iter()
            .any(|entry| entry.kind.is_some_and(|kind| entry.is_supported() && self.presence(kind) == DriverPresence::Unlisted))
    }

    fn presence(&self, kind: ConnectionKind) -> DriverPresence {
        let Some((installed, downloadable)) = &self.known else {
            return DriverPresence::Ready;
        };
        let id = kind.driver_id();
        if installed.contains(id) {
            DriverPresence::Ready
        } else if downloadable.contains(id) {
            DriverPresence::Download
        } else if self.stale_listed.as_ref().is_some_and(|listed| !listed.contains(id)) {
            DriverPresence::Unlisted
        } else {
            DriverPresence::Missing
        }
    }
}

impl PickerEntry {
    /// A kind the app can open: supported, and its driver installed,
    /// downloadable, or not needed.
    pub(crate) fn is_available(self, drivers: &DriverAvailability) -> bool {
        self.kind.is_some_and(|kind| {
            kind.is_supported() && drivers.presence(kind) != DriverPresence::Missing
        })
    }

    pub(crate) fn needs_download(self, drivers: &DriverAvailability) -> bool {
        self.kind
            .is_some_and(|kind| matches!(drivers.presence(kind), DriverPresence::Download | DriverPresence::Unlisted))
    }

    /// Whether the app supports the kind at all (ignoring drivers).
    pub(crate) fn is_supported(self) -> bool {
        self.kind.is_some_and(|kind| kind.is_supported())
    }
}

const CATALOG: [PickerEntry; 54] = [
    PickerEntry {
        id: "mysql",
        label: "MySQL",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mysql),
        monogram: "MY",
    },
    PickerEntry {
        id: "postgres",
        label: "PostgreSQL",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Postgres),
        monogram: "PG",
    },
    PickerEntry {
        id: "sql-server",
        label: "SQL Server",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mssql),
        monogram: "SQL",
    },
    PickerEntry {
        id: "oracle",
        label: "Oracle",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Oracle),
        monogram: "OR",
    },
    PickerEntry {
        id: "mariadb",
        label: "MariaDB",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mariadb),
        monogram: "MA",
    },
    PickerEntry {
        id: "firebird",
        label: "Firebird",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Firebird),
        monogram: "FB",
    },
    PickerEntry {
        id: "cockroachdb",
        label: "CockroachDB",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Postgres),
        monogram: "CR",
    },
    PickerEntry {
        id: "tidb",
        label: "TiDB",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mysql),
        monogram: "TI",
    },
    PickerEntry {
        id: "oceanbase",
        label: "OceanBase",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mysql),
        monogram: "OB",
    },
    PickerEntry {
        id: "polardbmysql",
        label: "PolarDB for MySQL",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mysql),
        monogram: "PD",
    },
    PickerEntry {
        id: "polardbpostgres",
        label: "PolarDB for PostgreSQL",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Postgres),
        monogram: "PD",
    },
    PickerEntry {
        id: "opengauss",
        label: "openGauss",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Postgres),
        monogram: "OG",
    },
    PickerEntry {
        id: "yugabytedb",
        label: "YugabyteDB",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Postgres),
        monogram: "YB",
    },
    PickerEntry {
        id: "db2",
        label: "IBM Db2",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Db2),
        monogram: "DB",
    },
    PickerEntry {
        id: "informix",
        label: "Informix",
        category: PickerCategory::Relational,
        kind: None,
        monogram: "IF",
    },
    PickerEntry {
        id: "jdbcx",
        label: "JDBCX",
        category: PickerCategory::Relational,
        kind: None,
        monogram: "JX",
    },
    PickerEntry {
        id: "cloud-spanner",
        label: "Cloud Spanner",
        category: PickerCategory::Relational,
        kind: None,
        monogram: "CS",
    },
    PickerEntry {
        id: "iris",
        label: "IRIS",
        category: PickerCategory::Relational,
        kind: None,
        monogram: "IR",
    },
    PickerEntry {
        id: "intersystems-cache",
        label: "InterSystems Caché",
        category: PickerCategory::Relational,
        kind: None,
        monogram: "IC",
    },
    PickerEntry {
        id: "custom-mysql",
        label: "Custom (MySQL)",
        category: PickerCategory::Relational,
        kind: None,
        monogram: "MY",
    },
    PickerEntry {
        id: "dolt",
        label: "Dolt",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mysql),
        monogram: "DO",
    },
    PickerEntry {
        id: "singlestore",
        label: "SingleStore",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mysql),
        monogram: "S2",
    },
    PickerEntry {
        id: "planetscale",
        label: "PlanetScale",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mysql),
        monogram: "PS",
    },
    PickerEntry {
        id: "neon",
        label: "Neon",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Postgres),
        monogram: "NE",
    },
    PickerEntry {
        id: "supabase",
        label: "Supabase",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Postgres),
        monogram: "SB",
    },
    PickerEntry {
        id: "azuresql",
        label: "Azure SQL Database",
        category: PickerCategory::Relational,
        kind: Some(ConnectionKind::Mssql),
        monogram: "AZ",
    },
    PickerEntry {
        id: "custom-postgresql",
        label: "Custom (PostgreSQL)",
        category: PickerCategory::Relational,
        kind: None,
        monogram: "PG",
    },
    PickerEntry {
        id: "clickhouse",
        label: "ClickHouse",
        category: PickerCategory::Analytics,
        kind: Some(ConnectionKind::Clickhouse),
        monogram: "CH",
    },
    PickerEntry {
        id: "duckdb",
        label: "DuckDB",
        category: PickerCategory::Analytics,
        kind: Some(ConnectionKind::Duckdb),
        monogram: "DK",
    },
    PickerEntry {
        id: "trino",
        label: "Trino",
        category: PickerCategory::Analytics,
        kind: Some(ConnectionKind::Trino),
        monogram: "TR",
    },
    PickerEntry {
        id: "redshift",
        label: "Amazon Redshift",
        category: PickerCategory::Analytics,
        kind: Some(ConnectionKind::Postgres),
        monogram: "RS",
    },
    PickerEntry {
        id: "starrocks",
        label: "StarRocks",
        category: PickerCategory::Analytics,
        kind: Some(ConnectionKind::Mysql),
        monogram: "SR",
    },
    PickerEntry {
        id: "doris",
        label: "Apache Doris",
        category: PickerCategory::Analytics,
        kind: Some(ConnectionKind::Mysql),
        monogram: "DR",
    },
    PickerEntry {
        id: "databend",
        label: "Databend",
        category: PickerCategory::Analytics,
        kind: Some(ConnectionKind::Mysql),
        monogram: "BD",
    },
    PickerEntry {
        id: "materialize",
        label: "Materialize",
        category: PickerCategory::Analytics,
        kind: Some(ConnectionKind::Postgres),
        monogram: "MZ",
    },
    PickerEntry {
        id: "timescaledb",
        label: "TimescaleDB",
        category: PickerCategory::TimeSeries,
        kind: Some(ConnectionKind::Postgres),
        monogram: "TS",
    },
    PickerEntry {
        id: "questdb",
        label: "QuestDB",
        category: PickerCategory::TimeSeries,
        kind: Some(ConnectionKind::Postgres),
        monogram: "QD",
    },
    PickerEntry {
        id: "sqlite",
        label: "SQLite",
        category: PickerCategory::Lightweight,
        kind: Some(ConnectionKind::Sqlite),
        monogram: "SQ",
    },
    PickerEntry {
        id: "pglite",
        label: "PGlite",
        category: PickerCategory::Lightweight,
        kind: Some(ConnectionKind::Postgres),
        monogram: "PL",
    },
    PickerEntry {
        id: "mongodb",
        label: "MongoDB",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Mongodb),
        monogram: "MO",
    },
    PickerEntry {
        id: "redis",
        label: "Redis",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Redis),
        monogram: "RE",
    },
    PickerEntry {
        id: "valkey",
        label: "Valkey",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Redis),
        monogram: "VK",
    },
    PickerEntry {
        id: "cassandra",
        label: "Apache Cassandra",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Cassandra),
        monogram: "CA",
    },
    PickerEntry {
        id: "scylladb",
        label: "ScyllaDB",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Cassandra),
        monogram: "SC",
    },
    PickerEntry {
        id: "dynamodb",
        label: "Amazon DynamoDB",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Dynamodb),
        monogram: "DY",
    },
    PickerEntry {
        id: "elasticsearch",
        label: "Elasticsearch",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Elasticsearch),
        monogram: "ES",
    },
    PickerEntry {
        id: "opensearch",
        label: "OpenSearch",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Elasticsearch),
        monogram: "OS",
    },
    PickerEntry {
        id: "kafka",
        label: "Apache Kafka",
        category: PickerCategory::MessageQueues,
        kind: Some(ConnectionKind::Kafka),
        monogram: "KA",
    },
    PickerEntry {
        id: "nats",
        label: "NATS",
        category: PickerCategory::MessageQueues,
        kind: Some(ConnectionKind::Nats),
        monogram: "NA",
    },
    PickerEntry {
        id: "ferretdb",
        label: "FerretDB",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Mongodb),
        monogram: "FE",
    },
    PickerEntry {
        id: "dragonfly",
        label: "Dragonfly",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Redis),
        monogram: "DF",
    },
    PickerEntry {
        id: "keydb",
        label: "KeyDB",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Redis),
        monogram: "KD",
    },
    PickerEntry {
        id: "elasticache",
        label: "Amazon ElastiCache",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Redis),
        monogram: "EC",
    },
    PickerEntry {
        id: "memorydb",
        label: "Amazon MemoryDB",
        category: PickerCategory::DocsCacheSearch,
        kind: Some(ConnectionKind::Redis),
        monogram: "MD",
    },
];

pub(crate) fn entries(category: PickerCategory) -> impl Iterator<Item = PickerEntry> {
    CATALOG
        .iter()
        .copied()
        .filter(move |entry| entry.category == category)
}

/// Entries of `category` the app can open today (the picker shows only these;
/// the full catalog keeps its order for when more kinds become supported).
pub(crate) fn available_entries<'a>(
    category: PickerCategory,
    drivers: &'a DriverAvailability,
) -> impl Iterator<Item = PickerEntry> + 'a {
    entries(category).filter(move |entry| entry.is_available(drivers))
}

#[cfg(test)]
pub(crate) fn all_entries() -> &'static [PickerEntry] {
    &CATALOG
}

pub(crate) fn logo_asset(id: &str) -> Option<&'static str> {
    match id {
        "mysql" | "custom-mysql" => Some("icons/mysql.svg"),
        "mariadb" => Some("icons/mariadb.svg"),
        "sql-server" => Some("icons/sql-server.svg"),
        "oracle" => Some("icons/oracle.svg"),
        "firebird" => Some("icons/firebird.svg"),
        "trino" => Some("icons/trino.svg"),
        "cassandra" => Some("icons/cassandra.svg"),
        "scylladb" => Some("icons/scylladb.svg"),
        "dynamodb" => Some("icons/dynamodb.svg"),
        "elasticsearch" => Some("icons/elasticsearch.svg"),
        "opensearch" => Some("icons/opensearch.svg"),
        "nats" => Some("icons/nats.svg"),
        "cockroachdb" => Some("icons/cockroachlabs.svg"),
        "cloud-spanner" => Some("icons/cloud-spanner.svg"),
        "db2" => Some("icons/db2.svg"),
        "informix" => Some("icons/informix.svg"),
        "iris" | "intersystems-cache" => Some("icons/iris.svg"),
        "dolt" => Some("icons/dolt.svg"),
        "custom-postgresql" => Some("icons/postgres.svg"),
        "tidb" => Some("icons/tidb.svg"),
        "yugabytedb" => Some("icons/yugabytedb.svg"),
        "singlestore" => Some("icons/singlestore.svg"),
        "planetscale" => Some("icons/planetscale.svg"),
        "neon" => Some("icons/neon.svg"),
        "supabase" => Some("icons/supabase.svg"),
        "azuresql" => Some("icons/azure-sql.svg"),
        "doris" => Some("icons/apache-doris.svg"),
        "timescaledb" => Some("icons/timescale.svg"),
        "ferretdb" => Some("icons/ferretdb.svg"),
        "materialize" => Some("icons/materialize.svg"),
        "questdb" => Some("icons/questdb.svg"),
        "starrocks" => Some("icons/starrocks.svg"),
        "oceanbase" => Some("icons/oceanbase.svg"),
        "databend" => Some("icons/databend.svg"),
        "pglite" => Some("icons/pglite.svg"),
        "valkey" => Some("icons/valkey.svg"),
        "redshift" => Some("icons/redshift.svg"),
        "elasticache" => Some("icons/elasticache.svg"),
        "memorydb" => Some("icons/memorydb.svg"),
        "opengauss" => Some("icons/opengauss.svg"),
        "dragonfly" => Some("icons/dragonfly.svg"),
        "keydb" => Some("icons/keydb.svg"),
        "polardbmysql" | "polardbpostgres" => Some("icons/polardb.svg"),
        _ => None,
    }
}

/// The tile of the driver kind itself (a preset's tile is found by [`entry_for_choice`]).
pub(crate) fn entry_for_kind(kind: ConnectionKind) -> Option<PickerEntry> {
    CATALOG
        .iter()
        .copied()
        .find(|entry| entry.kind == Some(kind) && entry.preset().is_none())
}

/// The tile of what is chosen: the preset's own, else the kind's.
pub(crate) fn entry_for_choice(kind: ConnectionKind, chosen: Option<&Preset>) -> Option<PickerEntry> {
    match chosen {
        Some(chosen) => CATALOG.iter().copied().find(|entry| entry.id == chosen.id),
        None => entry_for_kind(kind),
    }
}

pub(crate) fn monogram_of(id: &str) -> &'static str {
    CATALOG.iter().find(|entry| entry.id == id).map_or("", |entry| entry.monogram)
}

pub(crate) fn matches_query(entry: PickerEntry, query: &str) -> bool {
    query.is_empty() || entry.label.to_ascii_lowercase().contains(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_keeps_relational_order_and_density() {
        let labels = entries(PickerCategory::Relational)
            .map(|entry| entry.label)
            .collect::<Vec<_>>();
        assert_eq!(labels.len(), 27);
        assert_eq!(
            labels,
            vec![
                "MySQL",
                "PostgreSQL",
                "SQL Server",
                "Oracle",
                "MariaDB",
                "Firebird",
                "CockroachDB",
                "TiDB",
                "OceanBase",
                "PolarDB for MySQL",
                "PolarDB for PostgreSQL",
                "openGauss",
                "YugabyteDB",
                "IBM Db2",
                "Informix",
                "JDBCX",
                "Cloud Spanner",
                "IRIS",
                "InterSystems Caché",
                "Custom (MySQL)",
                "Dolt",
                "SingleStore",
                "PlanetScale",
                "Neon",
                "Supabase",
                "Azure SQL Database",
                "Custom (PostgreSQL)",
            ]
        );
    }

    #[test]
    fn every_preset_has_one_tile_of_its_kind_and_the_service_ones_sit_in_their_category() {
        for preset in preset::PRESETS {
            let tiles: Vec<_> = all_entries().iter().filter(|entry| entry.id == preset.id).collect();
            assert_eq!(tiles.len(), 1, "{}", preset.id);
            assert_eq!((tiles[0].kind, tiles[0].label), (Some(preset.kind), preset.label), "{}", preset.id);
            assert!(tiles[0].is_available(&DriverAvailability::default()), "{}", preset.id);
        }
        for (id, category) in [
            ("singlestore", PickerCategory::Relational),
            ("planetscale", PickerCategory::Relational),
            ("neon", PickerCategory::Relational),
            ("supabase", PickerCategory::Relational),
            ("azuresql", PickerCategory::Relational),
            ("redshift", PickerCategory::Analytics),
            ("starrocks", PickerCategory::Analytics),
            ("doris", PickerCategory::Analytics),
            ("databend", PickerCategory::Analytics),
            ("oceanbase", PickerCategory::Relational),
            ("polardbmysql", PickerCategory::Relational),
            ("polardbpostgres", PickerCategory::Relational),
            ("opengauss", PickerCategory::Relational),
            ("pglite", PickerCategory::Lightweight),
            ("materialize", PickerCategory::Analytics),
            ("questdb", PickerCategory::TimeSeries),
            ("elasticache", PickerCategory::DocsCacheSearch),
            ("memorydb", PickerCategory::DocsCacheSearch),
            ("scylladb", PickerCategory::DocsCacheSearch),
            ("cassandra", PickerCategory::DocsCacheSearch),
            ("elasticsearch", PickerCategory::DocsCacheSearch),
            ("dynamodb", PickerCategory::DocsCacheSearch),
            ("kafka", PickerCategory::MessageQueues),
            ("opensearch", PickerCategory::DocsCacheSearch),
            ("nats", PickerCategory::MessageQueues),
        ] {
            assert!(entries(category).any(|entry| entry.id == id), "{id} in {category:?}");
        }
        // A tile of a preset needs the driver of its kind, like the kind's own tile.
        let no_postgres = DriverAvailability::known(ids(&["mysql"]), ids(&[]));
        assert!(!available_entries(PickerCategory::Analytics, &no_postgres).any(|entry| entry.id == "redshift"));
        assert!(available_entries(PickerCategory::Relational, &no_postgres).any(|entry| entry.id == "planetscale"));
        assert!(available_entries(PickerCategory::Analytics, &no_postgres).any(|entry| entry.id == "starrocks"));
        assert!(available_entries(PickerCategory::Analytics, &no_postgres).any(|entry| entry.id == "databend"));
        assert!(!available_entries(PickerCategory::Lightweight, &no_postgres).any(|entry| entry.id == "pglite"));
    }

    #[test]
    fn catalog_exposes_only_known_available_kinds() {
        assert!(entry_for_kind(ConnectionKind::Postgres)
            .expect("PostgreSQL should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Sqlite)
            .expect("SQLite should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Mongodb)
            .expect("MongoDB should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Mysql)
            .expect("MySQL should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Mariadb)
            .expect("MariaDB should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Clickhouse)
            .expect("ClickHouse should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Mssql)
            .expect("SQL Server should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Oracle)
            .expect("Oracle should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Db2)
            .expect("Db2 should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Firebird)
            .expect("Firebird should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Trino)
            .expect("Trino should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Cassandra)
            .expect("Cassandra should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(entry_for_kind(ConnectionKind::Redis)
            .expect("Redis should be catalogued")
            .is_available(&DriverAvailability::default()));
        assert!(!all_entries()
            .iter()
            .find(|entry| entry.id == "jdbcx")
            .expect("JDBCX should be catalogued")
            .is_available(&DriverAvailability::default()));
    }

    #[test]
    fn catalog_keeps_all_sidebar_categories_in_reference_order() {
        assert_eq!(
            PickerCategory::all()
                .into_iter()
                .map(PickerCategory::label)
                .collect::<Vec<_>>(),
            vec![
                "Relational",
                "Analytics",
                "Lightweight",
                "Docs/Cache/Search",
                "Graph/Vector",
                "Time series",
                "Message queues",
                "Registry/Config",
            ]
        );
    }

    fn ids(items: &[&str]) -> HashSet<String> {
        items.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn download_only_kinds_follow_the_installed_set_and_the_driver_catalog() {
        let entry = |kind| entry_for_kind(kind).expect("catalogued");
        let (mysql, postgres) = (entry(ConnectionKind::Mysql), entry(ConnectionKind::Postgres));

        // Nothing known yet: every supported kind is listed, none hinting a download.
        let unknown = DriverAvailability::default();
        assert!(mysql.is_available(&unknown) && !mysql.needs_download(&unknown));

        // Known, MySQL only downloadable: listed, hinting the download.
        let catalog = DriverAvailability::known(ids(&[]), ids(&["mysql"]));
        assert!(mysql.is_available(&catalog) && mysql.needs_download(&catalog));
        // PostgreSQL needs its driver like every kind: not offered while it is
        // neither installed nor in the catalog.
        assert!(!postgres.is_available(&catalog));

        // Installed: listed, no hint.
        let installed = DriverAvailability::known(ids(&["mysql"]), ids(&[]));
        assert!(mysql.is_available(&installed) && !mysql.needs_download(&installed));

        // No driver at all (not installed, not in the catalog): hidden.
        let none = DriverAvailability::known(ids(&[]), ids(&[]));
        assert!(!mysql.is_available(&none), "a kind with no driver stays hidden");
        assert!(!postgres.is_available(&none));
        assert!(!PickerCategory::Relational.has_available(&none), "no driver for any kind of the category");
        assert!(!PickerCategory::DocsCacheSearch.has_available(&DriverAvailability::known(ids(&[]), ids(&[]))), "no driver for any kind of the category");
        assert!(available_entries(PickerCategory::Relational, &catalog).any(|e| e.id == "mysql"));
        assert!(!available_entries(PickerCategory::Relational, &none).any(|e| e.id == "mysql"));
    }

    #[test]
    fn a_driver_missing_from_a_stale_catalog_is_offered_until_a_fresh_one_lacks_it() {
        let entry = |kind| entry_for_kind(kind).expect("catalogued");
        let (db2, mysql) = (entry(ConnectionKind::Db2), entry(ConnectionKind::Mysql));
        // The catalog of an earlier run lists mysql only: Db2 is shown, hinting the download.
        let stale = DriverAvailability::known(ids(&[]), ids(&["mysql"])).with_stale_catalog(ids(&["mysql"]));
        assert!(db2.is_available(&stale) && db2.needs_download(&stale));
        assert!(mysql.is_available(&stale) && mysql.needs_download(&stale));
        assert!(stale.has_unlisted());
        assert!(available_entries(PickerCategory::Relational, &stale).any(|e| e.id == "db2"));
        // Listed but without a build for this system: hidden even then.
        let unbuilt = DriverAvailability::known(ids(&[]), ids(&["mysql"])).with_stale_catalog(ids(&["mysql", "db2"]));
        assert!(!db2.is_available(&unbuilt));
        // Installed: a plain tile.
        let installed = DriverAvailability::known(ids(&["db2"]), ids(&[])).with_stale_catalog(ids(&[]));
        assert!(db2.is_available(&installed) && !db2.needs_download(&installed));
        // A fresh catalog without it: hidden, nothing to look for.
        let fresh = DriverAvailability::known(ids(&[]), ids(&["mysql"]));
        assert!(!db2.is_available(&fresh) && !fresh.has_unlisted());
        // Presets over an installed driver (Neon on PostgreSQL) do not depend on the catalog.
        let postgres = DriverAvailability::known(ids(&[ConnectionKind::Postgres.driver_id()]), ids(&[])).with_stale_catalog(ids(&[]));
        assert!(available_entries(PickerCategory::Relational, &postgres).any(|e| e.id == "neon" && !e.needs_download(&postgres)));
        // No catalog and nothing installed: every kind, none hinting a download.
        let unknown = DriverAvailability::default();
        assert!(db2.is_available(&unknown) && !db2.needs_download(&unknown) && !unknown.has_unlisted());
    }
}
