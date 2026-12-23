//! Upgrade compatibility of the app database (`tablex.db`) and of what is in it: the data dir of an
//! earlier release (`fixtures/compat/<version>/tablex/`, see `fixtures/compat/README.md`) must load
//! with the current code, keep every row and value through a round trip, and still open the saved
//! secrets. The fixtures hold made-up data only. Never point these tests at a real data dir, and
//! never at the OS credential store: the master key is an in-memory item here.
//!
//! `generate_fixture_set` (ignored) writes the data dir of a release, see the README; the app's
//! documents (session, update check, diagram layouts, conversations) are added to it by the generator of
//! tablex-gpui, which owns their formats.

use engine_connect::credentials::{jump_account, CredentialError, CredentialStore, SecretKind};
use engine_connect::key_home::{self, Home, KeyHomeStore};
use engine_connect::new_connection;
use engine_connect::records::{self, ConnectionKind, SavedConnection};
use engine_connect::secret_store::EncryptedStore;
use engine_storage::aggregate::{self, SavedAggregate};
use engine_storage::connection::{self, ProjectRecord, SavedConnectionRecord};
use engine_storage::{app_db, history, pinned_nodes, view_state};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// The releases whose fixture sets are checked. Append the version when its fixtures are added.
/// The data of a release only grows: change no value below once a fixture set holds it, add new
/// rows (the checks look each expected row up, so a later set may hold more).
const VERSIONS: &[&str] = &["v0.1.10", "v0.1.11", "v0.1.12", "v0.1.13", "v0.1.14", "v0.1.15", "v0.1.16", "v0.1.17", "v0.1.18", "v0.1.19", "v0.1.20", "v0.1.21", "v0.1.22", "v0.1.23", "v0.1.24", "v0.1.25", "v0.1.26"];

/// The master key of the fixtures' secrets: made up, used only here (base64 of 32 bytes `0x24`).
const FIXTURE_KEY: &str = "JCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQ=";

const SHOP: &str = "AAAAAAAA-0000-4000-8000-000000000001";
const LOCAL: &str = "AAAAAAAA-0000-4000-8000-000000000002";
const ANALYTICS: &str = "AAAAAAAA-0000-4000-8000-000000000003";
const ORDERS: &str = "AAAAAAAA-0000-4000-8000-000000000004";
const CACHE: &str = "AAAAAAAA-0000-4000-8000-000000000005";
const EVENTS: &str = "AAAAAAAA-0000-4000-8000-000000000006";
const LEGACY: &str = "AAAAAAAA-0000-4000-8000-000000000007";
const UNKNOWN_TYPE: &str = "AAAAAAAA-0000-4000-8000-000000000008";

/// The SSH tunnel of the shop connection as the app writes it (no secrets: those are in the
/// secrets table).
const SSH_JSON: &str = r#"{"ssh":{"isEnabled":true,"host":"bastion.example.com","port":2200,"user":"deploy","authMethod":"key","privateKeyPath":"/keys/id_example","remoteHost":"10.0.0.9","remotePort":"5432","saveSecrets":true},"proxy":{"isEnabled":false}}"#;

/// Everything below is the data of the fixture sets; the generator writes it, the tests read it
/// back. Values are made up (example.com hosts, fake names).
#[allow(clippy::too_many_arguments)] // one parameter per column of the saved record the fixture writes
fn record(
    id: &str,
    name: &str,
    uri: &str,
    db_type: &str,
    color: &str,
    pinned: bool,
    connection_type: &str,
    overrides: &str,
    network: &str,
) -> SavedConnectionRecord {
    SavedConnectionRecord {
        id: id.into(),
        name: name.into(),
        uri: uri.into(),
        db_type: db_type.into(),
        color_hex: color.into(),
        save_password: !connection_type.is_empty() && id != LOCAL,
        save_proxy_password: false,
        network_settings_json: network.into(),
        is_pinned: pinned,
        last_connected: Some(1_700_000_000.5),
        created_at: 1_690_000_000.25,
        updated_at: 1_700_000_100.75,
        connection_type: connection_type.into(),
        overrides_json: overrides.into(),
    }
}

fn connections() -> Vec<SavedConnectionRecord> {
    vec![
        record(SHOP, "Shop (production)", "postgresql://shop_app@pg.example.com:5432/shop", "postgresql", "#E11D48", true, "production", r#"{"query.query_timeout_secs":30}"#, SSH_JSON),
        record(LOCAL, "Local file", "sqlite:///Users/example/data/demo.db", "sqlite", "", false, "", "", "{}"),
        record(ANALYTICS, "Analytics", "mysql://reader@mysql.example.com:3306/analytics", "mysql", "#0EA5E9", false, "test", "", r#"{"ssh":{"isEnabled":false},"proxy":{"isEnabled":false}}"#),
        record(ORDERS, "Orders store", "mongodb://mongo.example.com:27017/orders?replicaSet=rs0", "mongodb", "#22C55E", false, "development", "", "{}"),
        record(CACHE, "Cache", "redis://:@redis.example.com:6379", "redis", "#F59E0B", false, "", "", "{}"),
        record(EVENTS, "Events", "clickhouse://default@ch.example.com:9000/events", "clickhouse", "", false, "", "", "{}"),
        record(LEGACY, "Old reports", "mariadb://root@maria.example.com:3306/legacy", "mariadb", "#A855F7", false, "", "", "{}"),
        // A type an earlier build did not drive (Oracle, driven since 0.1.16): kept, never deleted.
        record(UNKNOWN_TYPE, "Unsupported server", "oracle://app@ora.example.com:1521/xe", "oracle", "#64748B", false, "", "", "{}"),
    ]
}

/// Whether a set was written by `version` or later: the data of a release is only expected of the
/// sets from that release on (an earlier set cannot hold what the release introduced).
fn since(version: &str, first: &str) -> bool {
    let at = |name: &str| VERSIONS.iter().position(|known| *known == name).unwrap_or_else(|| panic!("{name} is not in VERSIONS"));
    at(version) >= at(first)
}

const FILES: &str = "AAAAAAAA-0000-4000-8000-000000000009";
const WAREHOUSE: &str = "AAAAAAAA-0000-4000-8000-00000000000A";

/// Connections of the types v0.1.12 added (DuckDB, SQL Server), with the agent access of a connection
/// as an override. Expected in the sets from v0.1.12 on.
fn connections_v0_1_12() -> Vec<SavedConnectionRecord> {
    vec![
        record(FILES, "Scratch files", "duckdb:///home/example/data/scratch.duckdb?mode=ro", "duckdb", "#14B8A6", false, "development", r#"{"agent.access":"read"}"#, "{}"),
        record(WAREHOUSE, "Warehouse", "sqlserver://reporting@mssql.example.com:1433/warehouse?encrypt=true", "mssql", "#6366F1", false, "test", "", "{}"),
    ]
}

/// A run of the query history with what v0.1.12 added: `(connection, database, collection, statement,
/// error, duration_ms, kind, rows, time)`.
type RunRow = (&'static str, &'static str, &'static str, &'static str, Option<&'static str>, i64, &'static str, i64, f64);

const RUNS_V0_1_12: &[RunRow] = &[
    (SHOP, "shop", "", "SELECT id, total FROM orders WHERE status = 'open'", None, 42, "query", 17, 1_700_000_300.0),
    (SHOP, "shop", "", "SELECT * FROM missing_table", Some("relation \"missing_table\" does not exist"), 3, "query", 0, 1_700_000_400.0),
    (SHOP, "shop", "", "UPDATE orders SET status = 'done' WHERE id = 7", None, 12, "data_change", 1, 1_700_000_500.0),
    (SHOP, "shop", "", "CREATE INDEX idx_orders_status ON orders (status)", None, 850, "schema_change", 0, 1_700_000_600.0),
    (CACHE, "0", "", "GET session:abc", None, 1, "redis_command", 1, 1_700_000_700.0),
];

const REPLICA: &str = "AAAAAAAA-0000-4000-8000-00000000000B";
const MIRROR: &str = "AAAAAAAA-0000-4000-8000-00000000000C";
const METRICS: &str = "AAAAAAAA-0000-4000-8000-00000000000D";
const ARCHIVE: &str = "AAAAAAAA-0000-4000-8000-00000000000E";
const SHOP_COPY: &str = "AAAAAAAA-0000-4000-8000-00000000000F";

/// What v0.1.13 saves that the releases before did not: the TLS option a new connection to a remote
/// host carries in its URI (`sslmode=require`, `ssl-mode=REQUIRED`, `secure=true`), a MongoDB database
/// name with an at sign, and the agent access a copy of a connection keeps when its source had less.
/// Expected in the sets from v0.1.13 on.
fn connections_v0_1_13() -> Vec<SavedConnectionRecord> {
    vec![
        record(REPLICA, "Reports replica", "postgresql://reporting@pg-replica.example.com:5432/reports?sslmode=require", "postgresql", "#10B981", false, "test", "", "{}"),
        record(MIRROR, "Billing mirror", "mysql://reader@mysql-mirror.example.com:3306/billing?ssl-mode=REQUIRED", "mysql", "", false, "test", "", "{}"),
        record(METRICS, "Metrics", "clickhouse://default@ch-metrics.example.com:8443/metrics?secure=true", "clickhouse", "#EAB308", false, "development", "", "{}"),
        record(ARCHIVE, "Orders archive", "mongodb://mongo-archive.example.com:27017/orders@2026", "mongodb", "", false, "development", "", "{}"),
        record(SHOP_COPY, "Shop (production) copy", "postgresql://shop_app@pg.example.com:5432/shop", "postgresql", "#E11D48", false, "production", r#"{"agent.access":"schema","query.query_timeout_secs":30}"#, "{}"),
    ]
}

/// The runs v0.1.13 wrote: Redis commands filed as a read or a data change (v0.1.12 filed them as
/// `redis_command`), and a statement with its password masked before it was saved.
const RUNS_V0_1_13: &[RunRow] = &[
    (CACHE, "0", "", "GET session:def", None, 1, "query", 1, 1_700_000_800.0),
    (CACHE, "0", "", "SET session:def 1", None, 1, "data_change", 1, 1_700_000_900.0),
    (SHOP, "shop", "", "SELECT dblink_connect('host=pg2.example.com user=app password=***')", None, 9, "query", 1, 1_700_001_000.0),
];

/// A connection that is not saved any more: its runs keep the name it had (`query_history.conn_name`, 0.1.15).
const RETIRED: &str = "AAAAAAAA-0000-4000-8000-000000000010";

/// A run of v0.1.15 with the name of its connection: `(connection, name, database, statement, rows, time)`.
/// Expected in the sets from v0.1.15 on; the runs of the releases before carry no name.
const RUNS_V0_1_15: &[(&str, &str, &str, &str, i64, f64)] = &[
    (SHOP, "Shop (production)", "shop", "SELECT count(*) FROM orders", 1, 1_700_001_100.0),
    (CACHE, "Cache", "0", "GET session:ghi", 1, 1_700_001_200.0),
    (RETIRED, "Retired staging", "staging", "SELECT 1 AS still_named", 1, 1_700_001_300.0),
];

/// What v0.1.16 saves that the releases before did not. Expected in the sets from v0.1.16 on.
const TIDB: &str = "AAAAAAAA-0000-4000-8000-000000000011";
const COCKROACH: &str = "AAAAAAAA-0000-4000-8000-000000000012";
const BERLIN: &str = "AAAAAAAA-0000-4000-8000-000000000013";
const LINKED: &str = "AAAAAAAA-0000-4000-8000-000000000014";

/// The SSH profile `LINKED` points at (`ssh_profiles`, migration 9).
const PROFILE: &str = "shared-bastion";
const PROFILE_NAME: &str = "Shared bastion (via gate)";

/// The master password of the v0.1.16 set's `master.vault`: made up, used only here and by the generator. The vault holds
/// `FIXTURE_KEY` (the key the secrets are sealed with), so the vault-on set reads the same secrets as the others.
const FIXTURE_PASSWORD: &str = "example-master-password";

/// The route of the profile: a bastion with a key file and one jump host. No secret in it.
fn profile_route() -> engine_connect::tunnel::ssh::SshSettings {
    use engine_connect::tunnel::route::JumpSettings;
    use engine_connect::tunnel::ssh::{SshAuthMethod, SshSettings};
    SshSettings {
        enabled: true,
        host: "bastion.example.com".into(),
        port: "2200".into(),
        user: "deploy".into(),
        auth: SshAuthMethod::KeyFile,
        key_path: "/keys/id_shared".into(),
        jumps: vec![JumpSettings { host: "gate.example.com".into(), user: "hop".into(), ..Default::default() }],
        ..Default::default()
    }
}

/// The network settings of `LINKED`: its own remote end, the link to the profile and the snapshot of the route beside it.
fn linked_network() -> String {
    use engine_connect::tunnel::profile::SshProfile;
    use engine_connect::tunnel::ssh::SshSettings;
    let profile = SshProfile::new(PROFILE.into(), PROFILE_NAME.into(), &profile_route(), 1_700_000_000.0);
    SshSettings { enabled: true, remote_host: "billing-db.internal.example.com".into(), remote_port: "5432".into(), ..Default::default() }
        .linked_to(&profile)
        .write_into("{}")
}

/// The overrides of `BERLIN`, as the connection dialog writes them: the zone the grid shows date-times in and the
/// time zone of the connection's sessions.
fn berlin_overrides() -> String {
    use engine_connect::profile::{OverrideValue, Overrides, DATETIME_ZONE, SESSION_TIME_ZONE};
    let mut overrides = Overrides::default();
    overrides.set(DATETIME_ZONE, OverrideValue::Text("Europe/Berlin".into()));
    overrides.set(SESSION_TIME_ZONE, OverrideValue::Text("+02:00".into()));
    overrides.to_json()
}

/// Connections of v0.1.16: two presets (the driver kind stays in `db_type`, the preset id is a key of the network
/// settings), one with the time zone overrides, and one that links to an SSH profile.
fn connections_v0_1_16() -> Vec<SavedConnectionRecord> {
    use engine_connect::preset;
    vec![
        record(TIDB, "Orders TiDB", "mysql://root@tidb.example.com:4000/orders", "mysql", "#F97316", false, "development", "", &preset::write_into("{}", preset::by_id("tidb"))),
        record(COCKROACH, "Ledger CockroachDB", "postgresql://root@crdb.example.com:26257/defaultdb?sslmode=require", "postgresql", "", false, "test", "", &preset::write_into("{}", preset::by_id("cockroachdb"))),
        record(BERLIN, "Reports (Berlin time)", "postgresql://reporting@pg-berlin.example.com:5432/reports", "postgresql", "#8B5CF6", false, "test", &berlin_overrides(), "{}"),
        record(LINKED, "Billing via shared bastion", "postgresql://billing@billing-db.internal.example.com:5432/billing", "postgresql", "#EF4444", false, "production", "", &linked_network()),
    ]
}

/// The secrets of the SSH profile, under its own account (never a connection's): `(kind, account, value)`.
fn secrets_v0_1_16() -> Vec<(SecretKind, String, &'static str)> {
    let account = engine_connect::credentials::profile_account(PROFILE);
    vec![
        (SecretKind::SshPassphrase, account.clone(), "example-profile-passphrase"),
        (SecretKind::SshPassword, jump_account(&account, 0), "example-profile-jump-password"),
    ]
}

/// What v0.1.17 saves that the releases before did not. Expected in the sets from v0.1.17 on.
const REDSHIFT: &str = "AAAAAAAA-0000-4000-8000-000000000015";
const STARROCKS: &str = "AAAAAAAA-0000-4000-8000-000000000016";
const QUESTDB: &str = "AAAAAAAA-0000-4000-8000-000000000017";
const AZURE: &str = "AAAAAAAA-0000-4000-8000-000000000018";
const ELASTICACHE: &str = "AAAAAAAA-0000-4000-8000-000000000019";
const WALLET: &str = "AAAAAAAA-0000-4000-8000-00000000001A";

/// The presets 0.1.17 added that the set holds a connection of: `(connection, preset id, driver kind)`.
const PRESETS_V0_1_17: [(&str, &str, ConnectionKind); 5] = [
    (REDSHIFT, "redshift", ConnectionKind::Postgres),
    (STARROCKS, "starrocks", ConnectionKind::Mysql),
    (QUESTDB, "questdb", ConnectionKind::Postgres),
    (AZURE, "azuresql", ConnectionKind::Mssql),
    (ELASTICACHE, "elasticache", ConnectionKind::Redis),
];

/// Connections of v0.1.17: five of the twelve presets it added (the driver kind stays in `db_type`, the preset id is the one
/// key `preset` of the network settings, nothing of its quirks is saved), and an Oracle one with a wallet, whose wallet password
/// is in the secret store and not in the URI.
fn connections_v0_1_17() -> Vec<SavedConnectionRecord> {
    use engine_connect::preset;
    let with = |id: &str| preset::write_into("{}", preset::by_id(id));
    vec![
        record(REDSHIFT, "Warehouse Redshift", "postgresql://awsuser@redshift.example.com:5439/dev?sslmode=require", "postgresql", "#2563EB", false, "test", "", &with("redshift")),
        record(STARROCKS, "Events StarRocks", "mysql://root@starrocks.example.com:9030/events?ssl-mode=REQUIRED", "mysql", "", false, "development", "", &with("starrocks")),
        record(QUESTDB, "Ticks QuestDB", "postgresql://admin@questdb.example.com:8812/qdb", "postgresql", "#D946EF", false, "development", "", &with("questdb")),
        record(AZURE, "Sales Azure SQL", "sqlserver://sales_app@sales.example.com:1433/sales?encrypt=true", "mssql", "#0EA5E9", false, "test", "", &with("azuresql")),
        record(ELASTICACHE, "Sessions ElastiCache", "rediss://sessions.example.com:6379", "redis", "", false, "test", "", &with("elasticache")),
        record(WALLET, "Ledger Oracle (wallet)", "oracle://ledger_app@ora-wallet.example.com:2484/ledger?tls=true&wallet=/wallets/ledger", "oracle", "#F97316", false, "production", "", "{}"),
    ]
}

/// The wallet password of `WALLET` (`SecretKind::WalletPassword`, new in 0.1.17), under the connection's own account.
fn secrets_v0_1_17() -> Vec<(SecretKind, String, &'static str)> {
    vec![(SecretKind::WalletPassword, WALLET.into(), "example-wallet-password")]
}

/// What v0.1.18 saves that the releases before did not. Expected in the sets from v0.1.18 on.
const DB2: &str = "AAAAAAAA-0000-4000-8000-00000000001B";
const GENERATED_NAME: &str = "AAAAAAAA-0000-4000-8000-00000000001C";

/// Connections of v0.1.18: an IBM Db2 one (how it encrypts is in the URI, the password is not) and one whose name the app
/// generated for an empty one (an ordinary name, with dots and a dash).
fn connections_v0_1_18() -> Vec<SavedConnectionRecord> {
    vec![
        record(DB2, "Inventory Db2", "db2://db2inst1@db2.example.com:50000/SAMPLE?tls=true&server_name=db2.example.com&security=encrypted&currentSchema=APP", "db2", "#2563EB", false, "test", "", "{}"),
        record(GENERATED_NAME, "shop-12.5-3f9a", "postgresql://shop_app@pg-125.example.com:5432/shop", "postgresql", "", false, "development", "", "{}"),
    ]
}

/// The password of `DB2`, under the connection's own account.
fn secrets_v0_1_18() -> Vec<(SecretKind, String, &'static str)> {
    vec![(SecretKind::Database, DB2.into(), "example-db2-password")]
}

/// Pins of v0.1.18, which writes the id of a provider row below the top level scoped by its parent's
/// (`<length of the parent's id>:<parent's id>/<driver id>`, `navigator::provider_child_id`): a MongoDB collection of the
/// `orders` database, and a node below that collection. `(connection, node)` as `NavigatorNodeId::pin_key` writes them.
const PINS_V0_1_18: &[(&str, &str)] = &[
    (ORDERS, r#"["node","6:orders/carts"]"#),
    (ORDERS, r#"["node","14:6:orders/carts/indexes"]"#),
];

/// What v0.1.19 saves that the releases before did not. Expected in the sets from v0.1.19 on.
const SENTINEL: &str = "AAAAAAAA-0000-4000-8000-00000000001D";
const CLUSTER: &str = "AAAAAAAA-0000-4000-8000-00000000001E";
const GUARDED: &str = "AAAAAAAA-0000-4000-8000-00000000001F";

/// The overrides of `GUARDED`, as the connection dialog writes them: the agent's access, its own "Ask before agent changes"
/// level and the databases that count as production for an agent.
fn guarded_overrides() -> String {
    use engine_connect::profile::{OverrideValue, Overrides, AGENT_ACCESS, AGENT_CHANGES, AGENT_PRODUCTION_DATABASES};
    let mut overrides = Overrides::default();
    overrides.set(AGENT_ACCESS, OverrideValue::Text("read_write".into()));
    overrides.set(AGENT_CHANGES, OverrideValue::Text("schema_and_dangerous".into()));
    overrides.set(AGENT_PRODUCTION_DATABASES, OverrideValue::Text("shop,reporting".into()));
    overrides.to_json()
}

/// Connections of v0.1.19: a Redis one behind Sentinels (`mode=sentinel`, the monitored `master`, the other Sentinels in `nodes`,
/// their user name in `sentinel_user`, no password in the URI), a Redis cluster (`mode=cluster`, the other nodes in `nodes`), and
/// a PostgreSQL one whose overrides hold the agent's level of asking and its production databases.
fn connections_v0_1_19() -> Vec<SavedConnectionRecord> {
    vec![
        record(SENTINEL, "Sessions (Sentinel)", "redis://app@sentinel-1.example.com:26379?mode=sentinel&master=main&nodes=sentinel-2.example.com:26379,sentinel-3.example.com:26379&sentinel_user=watch", "redis", "#DC2626", false, "production", "", "{}"),
        record(CLUSTER, "Queues (cluster)", "redis://queue@cluster-1.example.com:7000?mode=cluster&nodes=cluster-2.example.com:7000,cluster-3.example.com:7000", "redis", "#14B8A6", false, "test", "", "{}"),
        record(GUARDED, "Reporting (agent asks)", "postgresql://reporting@pg-guarded.example.com:5432/reporting", "postgresql", "#0891B2", false, "development", &guarded_overrides(), "{}"),
    ]
}

/// The secrets of v0.1.19: the password of the Sentinels (a kind of its own, never in the URI) beside the data nodes' password.
fn secrets_v0_1_19() -> Vec<(SecretKind, String, &'static str)> {
    vec![
        (SecretKind::Database, SENTINEL.into(), "example-redis-password"),
        (SecretKind::SentinelPassword, SENTINEL.into(), "example-sentinel-password"),
    ]
}

/// What v0.1.21 saves that the releases before did not. Expected in the sets from v0.1.21 on.
const FIREBIRD: &str = "AAAAAAAA-0000-4000-8000-000000000020";
const OCEANBASE: &str = "AAAAAAAA-0000-4000-8000-000000000021";
const DATABEND: &str = "AAAAAAAA-0000-4000-8000-000000000022";
const PGLITE: &str = "AAAAAAAA-0000-4000-8000-000000000023";

/// The presets 0.1.21 added: `(connection, preset id, driver kind)`.
const PRESETS_V0_1_21: [(&str, &str, ConnectionKind); 3] = [
    (OCEANBASE, "oceanbase", ConnectionKind::Mysql),
    (DATABEND, "databend", ConnectionKind::Mysql),
    (PGLITE, "pglite", ConnectionKind::Postgres),
];

/// Connections of v0.1.21: a Firebird one (the database is a path after the first `/`, an absolute one starts with a second `/`;
/// wire encryption is the `wire_crypt` option, the password is not in the URI) and the three presets 0.1.21 added (the driver
/// kind stays in `db_type`, the preset id is the one key `preset` of the network settings).
fn connections_v0_1_21() -> Vec<SavedConnectionRecord> {
    use engine_connect::preset;
    let with = |id: &str| preset::write_into("{}", preset::by_id(id));
    vec![
        record(FIREBIRD, "Ledger Firebird", "firebird://SYSDBA@firebird.example.com:3050//var/lib/firebird/data/ledger.fdb?wire_crypt=required", "firebird", "#EA580C", false, "test", "", "{}"),
        record(OCEANBASE, "Billing OceanBase", "mysql://root@oceanbase.example.com:2881/billing", "mysql", "", false, "development", "", &with("oceanbase")),
        record(DATABEND, "Metrics Databend", "mysql://root@databend.example.com:3307/metrics", "mysql", "#84CC16", false, "development", "", &with("databend")),
        record(PGLITE, "Scratch PGlite", "postgresql://postgres@localhost:5432/postgres", "postgresql", "", false, "development", "", &with("pglite")),
    ]
}

/// The password of `FIREBIRD`, under the connection's own account.
fn secrets_v0_1_21() -> Vec<(SecretKind, String, &'static str)> {
    vec![(SecretKind::Database, FIREBIRD.into(), "example-firebird-password")]
}

/// What v0.1.23 saves that the releases before did not. Expected in the sets from v0.1.23 on.
const TRINO: &str = "AAAAAAAA-0000-4000-8000-000000000024";
const CASSANDRA: &str = "AAAAAAAA-0000-4000-8000-000000000025";
const SCYLLADB: &str = "AAAAAAAA-0000-4000-8000-000000000026";

/// Connections of v0.1.23: a Trino one (the catalog and the schema are the path, TLS and the CA file are options of the URI, the password
/// is not in it), a Cassandra one (a list of contact points with their ports, the keyspace as the path, the datacenter and the consistency
/// level as options, the password is not in the URI) and a ScyllaDB one (the Cassandra kind with the `scylladb` preset, the one key
/// `preset` of the network settings).
fn connections_v0_1_23() -> Vec<SavedConnectionRecord> {
    use engine_connect::preset;
    vec![
        record(TRINO, "Lake Trino", "trino://alice@trino.example.com:8443/iceberg/sales?secure=true&ca_cert=%2Fetc%2Fssl%2Fexample-ca.pem", "trino", "#DD00A1", false, "test", "", "{}"),
        record(CASSANDRA, "Events Cassandra", "cassandra://app@cass1.example.com:9042,cass2.example.com:9043/events?datacenter=dc1&consistency=quorum", "cassandra", "#1287B1", false, "development", "", "{}"),
        record(SCYLLADB, "Metrics ScyllaDB", "cassandra://scylla@scylla1.example.com:9042/metrics?datacenter=dc2", "cassandra", "", false, "development", "", &preset::write_into("{}", preset::by_id("scylladb"))),
    ]
}

/// The passwords of `TRINO` and `CASSANDRA`, under each connection's own account.
fn secrets_v0_1_23() -> Vec<(SecretKind, String, &'static str)> {
    vec![
        (SecretKind::Database, TRINO.into(), "example-trino-password"),
        (SecretKind::Database, CASSANDRA.into(), "example-cassandra-password"),
    ]
}

/// What v0.1.24 saves that the releases before did not. Expected in the sets from v0.1.24 on.
const ELASTICSEARCH: &str = "AAAAAAAA-0000-4000-8000-000000000027";
const ELASTICSEARCH_KEYED: &str = "AAAAAAAA-0000-4000-8000-000000000028";
const OPENSEARCH: &str = "AAAAAAAA-0000-4000-8000-000000000029";
const OPENSEARCH_URL: &str = "AAAAAAAA-0000-4000-8000-00000000002A";

/// Connections of v0.1.24, all of the Elasticsearch kind: one with a password over HTTPS with a CA file, a path prefix and the system
/// indices listed; one whose secret is an API key (`api_key=` without a value) and whose certificate is not checked; an OpenSearch one
/// with the `opensearch` preset; and an `opensearch://` URL with no preset, no TLS and no password, as an agent adds it from a URI.
/// The options are in the order the connection form writes them.
fn connections_v0_1_24() -> Vec<SavedConnectionRecord> {
    use engine_connect::preset;
    vec![
        record(ELASTICSEARCH, "Search Elasticsearch", "elasticsearch://elastic@es.example.com:9200/search?system_indices=true&secure=true&ca_cert=%2Fetc%2Fssl%2Fexample-ca.pem", "elasticsearch", "#FEC514", false, "test", "", "{}"),
        record(ELASTICSEARCH_KEYED, "Logs Elasticsearch", "elasticsearch://es-logs.example.com:9243?tls_verify=false&secure=true&api_key=", "elasticsearch", "#00BFB3", false, "development", "", "{}"),
        record(OPENSEARCH, "Catalog OpenSearch", "opensearch://admin@opensearch.example.com:9200?secure=true", "elasticsearch", "#005EB8", false, "development", "", &preset::write_into("{}", preset::by_id("opensearch"))),
        record(OPENSEARCH_URL, "Scratch OpenSearch", "opensearch://opensearch-dev.example.com:9200", "elasticsearch", "", false, "", "", "{}"),
    ]
}

/// The passwords of `ELASTICSEARCH` and `OPENSEARCH` and the API key of `ELASTICSEARCH_KEYED` (with characters a URI escapes), each
/// under the connection's own account, all of the kind `SecretKind::Database`.
fn secrets_v0_1_24() -> Vec<(SecretKind, String, &'static str)> {
    vec![
        (SecretKind::Database, ELASTICSEARCH.into(), "example-elasticsearch-password"),
        (SecretKind::Database, ELASTICSEARCH_KEYED.into(), "example+api/key=="),
        (SecretKind::Database, OPENSEARCH.into(), "example-opensearch-password"),
    ]
}

/// What v0.1.25 saves that the releases before did not. Expected in the sets from v0.1.25 on.
const KAFKA_OPEN: &str = "AAAAAAAA-0000-4000-8000-00000000002B";
const KAFKA_PLAIN: &str = "AAAAAAAA-0000-4000-8000-00000000002C";
const KAFKA_SCRAM256: &str = "AAAAAAAA-0000-4000-8000-00000000002D";
const KAFKA_SCRAM512: &str = "AAAAAAAA-0000-4000-8000-00000000002E";
const KAFKA_MTLS: &str = "AAAAAAAA-0000-4000-8000-00000000002F";
const NATS_OPEN: &str = "AAAAAAAA-0000-4000-8000-000000000030";
const NATS_PASSWORD: &str = "AAAAAAAA-0000-4000-8000-000000000031";
const NATS_TOKEN: &str = "AAAAAAAA-0000-4000-8000-000000000032";
const NATS_NKEY: &str = "AAAAAAAA-0000-4000-8000-000000000033";
const NATS_CREDS: &str = "AAAAAAAA-0000-4000-8000-000000000034";
const NATS_ASKS: &str = "AAAAAAAA-0000-4000-8000-000000000035";

/// Connections of v0.1.25, one for each way to sign in. Kafka: nobody, `plain` over a list of bootstrap servers, `scram-sha-256` over
/// TLS with a CA file, `scram-sha-512` over servers on different ports with the chain alone checked and the internal topics listed,
/// and a client certificate with no user. NATS: nobody, a password (with the other servers of the cluster, over TLS), a token, an
/// NKey seed, a credentials file (the certificate not checked), and a token that is not saved and is asked for. A token and a seed are
/// the connection's password with no user in the URI. The options are in the order the connection form writes them.
fn connections_v0_1_25() -> Vec<SavedConnectionRecord> {
    vec![
        record(KAFKA_OPEN, "Dev Kafka", "kafka://kafka-dev.example.com:9092", "kafka", "", false, "", "", "{}"),
        record(KAFKA_PLAIN, "Orders Kafka", "kafka://app@kafka-1.example.com:9092,kafka-2.example.com:9092/?sasl=plain", "kafka", "#231F20", false, "development", "", "{}"),
        record(KAFKA_SCRAM256, "Billing Kafka", "kafka://billing@kafka-scram.example.com:9093/?sasl=scram-sha-256&tls=true&ca_cert=%2Fetc%2Fssl%2Fexample-ca.pem", "kafka", "", false, "test", "", "{}"),
        record(KAFKA_SCRAM512, "Audit Kafka", "kafka://audit@kafka-a.example.com:9094,kafka-b.example.com:9095/?sasl=scram-sha-512&tls=true&tls_verify=ca&show_internal=true", "kafka", "#B91C1C", false, "production", "", "{}"),
        record(KAFKA_MTLS, "Ledger Kafka (certificate)", "kafka://kafka-mtls.example.com:9093/?tls=true&client_cert=%2Fetc%2Fssl%2Fexample-client.pem&client_key=%2Fetc%2Fssl%2Fexample-client-key.pem", "kafka", "", false, "", "", "{}"),
        record(NATS_OPEN, "Dev NATS", "nats://nats-dev.example.com:4222", "nats", "", false, "", "", "{}"),
        record(NATS_PASSWORD, "Events NATS", "nats://app@nats.example.com:4222?auth=password&servers=nats-2.example.com%3A4222%2Cnats-3.example.com%3A4222&secure=true", "nats", "#27AAE1", false, "test", "", "{}"),
        record(NATS_TOKEN, "Jobs NATS", "nats://nats-token.example.com:4222?auth=token", "nats", "", false, "development", "", "{}"),
        record(NATS_NKEY, "Edge NATS", "nats://nats-nkey.example.com:4222?auth=nkey", "nats", "#375C93", false, "development", "", "{}"),
        record(NATS_CREDS, "Fleet NATS", "nats://nats-creds.example.com:4222?auth=creds&creds=%2Fetc%2Fnats%2Fexample.creds&tls_verify=false&secure=true", "nats", "", false, "", "", "{}"),
        record(NATS_ASKS, "Support NATS", "nats://nats-asks.example.com:4222?auth=token", "nats", "", false, "", "", "{}"),
    ]
}

/// The passwords of `KAFKA_PLAIN`, both SCRAM connections and `NATS_PASSWORD`, the token of `NATS_TOKEN` and the seed of `NATS_NKEY`
/// (made up, and too short to be taken for a real one), each under the connection's own account, all of the kind `SecretKind::Database`.
fn secrets_v0_1_25() -> Vec<(SecretKind, String, &'static str)> {
    vec![
        (SecretKind::Database, KAFKA_PLAIN.into(), "example-kafka-password"),
        (SecretKind::Database, KAFKA_SCRAM256.into(), "example/scram@pass?word#"),
        (SecretKind::Database, KAFKA_SCRAM512.into(), "example-scram512-password"),
        (SecretKind::Database, NATS_PASSWORD.into(), "example-nats-password"),
        (SecretKind::Database, NATS_TOKEN.into(), "example+nats/token="),
        (SecretKind::Database, NATS_NKEY.into(), "SUEXAMPLENOTAREALSEED"),
    ]
}

/// What v0.1.26 saves that the releases before did not. Expected in the sets from v0.1.26 on.
const DYNAMODB_KEY: &str = "AAAAAAAA-0000-4000-8000-000000000036";
const DYNAMODB_TEMPORARY: &str = "AAAAAAAA-0000-4000-8000-000000000037";
const DYNAMODB_PROFILE: &str = "AAAAAAAA-0000-4000-8000-000000000038";
const DYNAMODB_ENDPOINT: &str = "AAAAAAAA-0000-4000-8000-000000000039";

/// Connections of v0.1.26, all DynamoDB ones (the host of the URI is a region): an access key, temporary keys (`session_token=`
/// without a value in the saved URI, which says that there is a token in the credential store), a profile of the AWS files and no key,
/// and an access key for another endpoint.
fn connections_v0_1_26() -> Vec<SavedConnectionRecord> {
    vec![
        record(DYNAMODB_KEY, "Orders DynamoDB", "dynamodb://AKIDEXAMPLE@eu-west-1", "dynamodb", "#4053D6", false, "production", "", "{}"),
        record(DYNAMODB_TEMPORARY, "Sessions DynamoDB (temporary)", "dynamodb://ASIAEXAMPLE@us-east-1?session_token=", "dynamodb", "", false, "test", "", "{}"),
        record(DYNAMODB_PROFILE, "Analytics DynamoDB (profile)", "dynamodb://eu-central-1?profile=example-analytics", "dynamodb", "#C925D1", false, "", "", "{}"),
        record(DYNAMODB_ENDPOINT, "Local DynamoDB", "dynamodb://AKIDEXAMPLE@us-east-1?endpoint=http%3A%2F%2Fdynamodb.example.com%3A8000", "dynamodb", "", false, "development", "", "{}"),
    ]
}

/// The secret access keys of the three connections with a key (kind `SecretKind::Database`) and the session token of the temporary
/// one (`SecretKind::SessionToken`, new in 0.1.26), each under the connection's own account.
fn secrets_v0_1_26() -> Vec<(SecretKind, String, &'static str)> {
    vec![
        (SecretKind::Database, DYNAMODB_KEY.into(), "example/aws+secret=key"),
        (SecretKind::Database, DYNAMODB_TEMPORARY.into(), "example/temporary+secret"),
        (SecretKind::SessionToken, DYNAMODB_TEMPORARY.into(), "example+session/token=="),
        (SecretKind::Database, DYNAMODB_ENDPOINT.into(), "example-endpoint-secret"),
    ]
}

/// The secrets a set of `version` holds.
fn secrets_of(version: &str) -> Vec<(SecretKind, String, &'static str)> {
    let mut all = secrets();
    if since(version, "v0.1.16") {
        all.extend(secrets_v0_1_16());
    }
    if since(version, "v0.1.17") {
        all.extend(secrets_v0_1_17());
    }
    if since(version, "v0.1.18") {
        all.extend(secrets_v0_1_18());
    }
    if since(version, "v0.1.19") {
        all.extend(secrets_v0_1_19());
    }
    if since(version, "v0.1.21") {
        all.extend(secrets_v0_1_21());
    }
    if since(version, "v0.1.23") {
        all.extend(secrets_v0_1_23());
    }
    if since(version, "v0.1.24") {
        all.extend(secrets_v0_1_24());
    }
    if since(version, "v0.1.25") {
        all.extend(secrets_v0_1_25());
    }
    if since(version, "v0.1.26") {
        all.extend(secrets_v0_1_26());
    }
    all
}

/// A virtual key (`virtual_keys`, migration 11): `(connection, kind, database, schema, table, name, columns, target
/// database, schema, table, columns, created_at)`.
type KeyRow = (&'static str, engine_storage::virtual_keys::Kind, &'static str, &'static str, &'static str, &'static str, &'static [&'static str], &'static str, &'static str, &'static str, &'static [&'static str], f64);

/// A primary key on a table without one, a foreign key between two tables, and a unique key on a database without
/// schemas (the part the engine has no use for is empty).
fn virtual_keys_v0_1_16() -> Vec<KeyRow> {
    use engine_storage::virtual_keys::Kind;
    vec![
        (SHOP, Kind::Primary, "shop", "public", "order_exports", "order_exports_pk", &["id"], "", "", "", &[], 1_700_002_000.0),
        (SHOP, Kind::Foreign, "shop", "public", "order_exports", "order_exports_customer", &["customer_id"], "shop", "public", "customers", &["id"], 1_700_002_100.0),
        (ANALYTICS, Kind::Unique, "analytics", "", "daily_totals", "daily_totals_uq", &["day", "metric"], "", "", "", &[], 1_700_002_200.0),
    ]
}

fn projects() -> Vec<ProjectRecord> {
    vec![
        ProjectRecord { id: "General".into(), name: "General".into(), path: String::new(), uses_default_location: true, created_at: 1_690_000_000.0, updated_at: 1_690_000_000.0 },
        ProjectRecord { id: "reports".into(), name: "Reports".into(), path: "/Users/example/reports".into(), uses_default_location: false, created_at: 1_691_000_000.0, updated_at: 1_692_000_000.0 },
    ]
}

fn aggregates() -> Vec<SavedAggregate> {
    vec![
        SavedAggregate {
            id: "agg-1".into(),
            conn_uuid: ORDERS.into(),
            database: "orders".into(),
            collection: "carts".into(),
            name: "Open carts by user".into(),
            kind: "aggregate".into(),
            pipeline_json: r#"[{"$match":{"open":true}},{"$group":{"_id":"$user","n":{"$sum":1}}}]"#.into(),
            created_at: 1_695_000_000.0,
            updated_at: 1_695_000_500.0,
            options_json: Some(r#"{"allowDiskUse":true,"maxTimeMs":5000}"#.into()),
        },
        SavedAggregate {
            id: "agg-2".into(),
            conn_uuid: ORDERS.into(),
            database: "orders".into(),
            collection: String::new(),
            name: "Database stats".into(),
            kind: "aggregate".into(),
            pipeline_json: "[]".into(),
            created_at: 1_695_100_000.0,
            updated_at: 1_695_100_000.0,
            options_json: None,
        },
    ]
}

/// `(connection, database, collection, filter, project, sort, skip, limit, max_time_ms, result_count)`.
type HistoryRow = (&'static str, &'static str, &'static str, &'static str, &'static str, &'static str, i64, i64, i64, i64);

const HISTORY: &[HistoryRow] = &[
    (ORDERS, "orders", "carts", r#"{"open":true}"#, r#"{"user":1}"#, r#"{"_id":-1}"#, 0, 50, 1000, 12),
    (ORDERS, "orders", "carts", r#"{"open":false}"#, "", "", 10, 20, 0, 3),
    (ORDERS, "orders", "users", r#"{"name":"Ada Example"}"#, "", "", 0, 0, 0, 1),
];

const VIEW_STATE: &[(&str, &str)] = &[
    (SHOP, r#"{"expanded":["shop","shop.public"],"selected":"shop.public.orders"}"#),
    (ORDERS, r#"{"expanded":["orders"]}"#),
];

/// `(connection, node)` as `NavigatorNodeId::pin_key` writes them.
const PINS: &[(&str, &str)] = &[
    (SHOP, r#"["database","shop"]"#),
    (SHOP, r#"["object","shop","public","orders"]"#),
    (ORDERS, r#"["node","orders.carts"]"#),
];

/// The secrets of the fixtures: `(kind, account, value)`. Fake values.
fn secrets() -> Vec<(SecretKind, String, &'static str)> {
    vec![
        (SecretKind::Database, SHOP.into(), "example-db-password-1"),
        (SecretKind::Database, ANALYTICS.into(), "example-db-password-3"),
        (SecretKind::Proxy, SHOP.into(), "example-proxy-password"),
        (SecretKind::SshPassword, SHOP.into(), "example-ssh-password"),
        (SecretKind::SshPassphrase, SHOP.into(), "example-ssh-passphrase"),
        (SecretKind::SshPassword, jump_account(SHOP, 0), "example-jump-password"),
        (SecretKind::AiApiKey, "anthropic".into(), "example-not-a-real-key"),
    ]
}

/// The OS credential store, in memory: the master key only.
#[derive(Default)]
struct Os {
    items: Mutex<HashMap<(String, String), String>>,
}

fn service(kind: SecretKind) -> String {
    format!("{kind:?}")
}

impl CredentialStore for Os {
    fn load(&self, kind: SecretKind, account: &str) -> Result<Option<String>, CredentialError> {
        Ok(self.items.lock().unwrap().get(&(service(kind), account.to_owned())).cloned())
    }
    fn write(&self, kind: SecretKind, account: &str, password: &str) -> Result<(), CredentialError> {
        self.items.lock().unwrap().insert((service(kind), account.to_owned()), password.to_owned());
        Ok(())
    }
    fn delete(&self, kind: SecretKind, account: &str) -> Result<(), CredentialError> {
        self.items.lock().unwrap().remove(&(service(kind), account.to_owned()));
        Ok(())
    }
}

fn secret_store(db: &Path) -> EncryptedStore {
    let os = Os::default();
    os.write(SecretKind::MasterKey, "master-key", FIXTURE_KEY).unwrap();
    EncryptedStore::new(Box::new(os), Some(db.to_path_buf()))
}

/// The tests of this binary share one data dir (the stores are process-wide) and take turns.
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn fixture_root(version: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/compat").join(version)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A copy of a release's fixture data dir, used as `TABLEX_DATA_DIR` of this process. The stores
/// keep one database per process, so each release is checked in a process of its own (see
/// `every_released_version_...`).
fn use_fixture(version: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixture_root(version).join("tablex"), &dir.path().join("tablex"));
    std::env::set_var(engine_storage::paths::DATA_DIR_ENV, dir.path());
    let db = dir.path().join("tablex").join(app_db::FILE_NAME);
    (dir, db)
}

/// Writes the data dir of a release into `$TABLEX_COMPAT_OUT/tablex/tablex.db`, with the
/// connections, projects, aggregates, history, view state, pins, sealed
/// secrets above. Run at the release commit:
/// `TABLEX_COMPAT_OUT=<repo>/fixtures/compat/vX.Y.Z cargo test -p engine-connect --test upgrade_compat generate_fixture_set -- --ignored`
#[test]
#[ignore = "writes the fixture set of a release (see fixtures/compat/README.md)"]
fn generate_fixture_set() {
    let _turn = serial();
    let out = PathBuf::from(std::env::var_os("TABLEX_COMPAT_OUT").expect("TABLEX_COMPAT_OUT names the output dir"));
    assert!(out.is_absolute(), "TABLEX_COMPAT_OUT must be absolute");
    assert!(!out.join("tablex").join(app_db::FILE_NAME).exists(), "the fixture set exists already");
    std::env::set_var(engine_storage::paths::DATA_DIR_ENV, &out);
    let db = app_db::default_path();

    connection::upsert_connections_batch(&connections()).unwrap();
    for project in projects() {
        connection::upsert_project(&project).unwrap();
    }
    connection::add_project_connection("reports", SHOP).unwrap();
    connection::add_project_connection("reports", ANALYTICS).unwrap();
    for aggregate in aggregates() {
        aggregate::upsert_aggregate_with_options(&aggregate).unwrap();
    }
    for (conn, database, collection, filter, project, sort, skip, limit, max_time, count) in HISTORY {
        history::save_entry(conn, database, collection, filter, project, sort, *skip, *limit, *max_time, *count).unwrap();
    }
    // Since v0.1.12: connections of the new types and the runs with their status, duration and kind.
    connection::upsert_connections_batch(&connections_v0_1_12()).unwrap();
    let history_conn = app_db::open(&db).unwrap();
    // Since v0.1.13: connections with a TLS option or an at sign in the database name, a copy with the
    // lower agent access of its source, and the runs filed the new way.
    connection::upsert_connections_batch(&connections_v0_1_13()).unwrap();
    for (conn_uuid, database, collection, filter, error, duration, kind, rows, at) in RUNS_V0_1_12.iter().chain(RUNS_V0_1_13) {
        let run = history::Record {
            conn_uuid,
            database,
            collection,
            filter,
            project: "",
            sort: "",
            skip: 0,
            limit: 0,
            max_time_ms: 0,
            result_count: *rows,
            error: *error,
            duration_ms: Some(*duration),
            kind,
            conn_name: None,
        };
        history::record_in(&history_conn, &run, *at).unwrap();
    }
    // Since v0.1.15: the runs keep the name of their connection (one of a connection that is gone).
    for (conn_uuid, name, database, filter, rows, at) in RUNS_V0_1_15 {
        let run = history::Record {
            conn_uuid,
            database,
            collection: "",
            filter,
            project: "",
            sort: "",
            skip: 0,
            limit: 0,
            max_time_ms: 0,
            result_count: *rows,
            error: None,
            duration_ms: Some(2),
            kind: "query",
            conn_name: Some(name),
        };
        history::record_in(&history_conn, &run, *at).unwrap();
    }
    drop(history_conn);
    // Since v0.1.16: the SSH profile (saved before the connection links to it, as the app does), the connections with
    // a preset, time zone overrides and the link, and the virtual keys.
    {
        use engine_connect::tunnel::profile::{self as ssh_profile, SshProfile};
        use engine_storage::virtual_keys::{self, VirtualKey};
        ssh_profile::save(&db, &SshProfile::new(PROFILE.into(), PROFILE_NAME.into(), &profile_route(), 1_700_000_000.0)).unwrap();
        connection::upsert_connections_batch(&connections_v0_1_16()).unwrap();
        for (conn, kind, database, schema, table, name, columns, ref_database, ref_schema, ref_table, ref_columns, at) in virtual_keys_v0_1_16() {
            let strings = |list: &[&str]| list.iter().map(|text| (*text).to_owned()).collect::<Vec<_>>();
            let key = VirtualKey {
                id: 0,
                database: database.into(),
                schema: schema.into(),
                table: table.into(),
                kind,
                name: name.into(),
                columns: strings(columns),
                ref_database: ref_database.into(),
                ref_schema: ref_schema.into(),
                ref_table: ref_table.into(),
                ref_columns: strings(ref_columns),
            };
            virtual_keys::add(&db, conn, &key, at).unwrap();
        }
    }
    // Since v0.1.17: five of the new presets and an Oracle connection with a wallet (its password is a secret of its own).
    connection::upsert_connections_batch(&connections_v0_1_17()).unwrap();
    // Since v0.1.18: a Db2 connection and one with a generated name.
    connection::upsert_connections_batch(&connections_v0_1_18()).unwrap();
    // Since v0.1.19: Redis behind Sentinels, a Redis cluster, and a connection with the agent's overrides.
    connection::upsert_connections_batch(&connections_v0_1_19()).unwrap();
    // Since v0.1.21: a Firebird connection and the three presets OceanBase, Databend and PGlite.
    connection::upsert_connections_batch(&connections_v0_1_21()).unwrap();
    // Since v0.1.23: a Trino connection, a Cassandra one with a list of contact points and a ScyllaDB one.
    connection::upsert_connections_batch(&connections_v0_1_23()).unwrap();
    // Since v0.1.24: Elasticsearch with a password and with an API key, OpenSearch with its preset and as a plain URL.
    connection::upsert_connections_batch(&connections_v0_1_24()).unwrap();
    // Since v0.1.25: Kafka and NATS, one connection for each way to sign in.
    connection::upsert_connections_batch(&connections_v0_1_25()).unwrap();
    // Since v0.1.26: DynamoDB with an access key, temporary keys, a profile and another endpoint.
    connection::upsert_connections_batch(&connections_v0_1_26()).unwrap();
    for (conn, state) in VIEW_STATE {
        view_state::save_state(conn, state).unwrap();
    }
    for (conn, node) in PINS {
        pinned_nodes::pin(&db, conn, node).unwrap();
    }
    // Since v0.1.18: pins of rows with a parent-scoped provider id.
    for (conn, node) in PINS_V0_1_18 {
        pinned_nodes::pin(&db, conn, node).unwrap();
    }
    let store = secret_store(&db);
    for (kind, account, value) in secrets_of("v0.1.26") {
        store.write(kind, &account, value).unwrap();
    }
    // Since v0.1.11 (Linux without a keyring): the key in a file of the data dir, chosen once.
    let data_dir = db.parent().unwrap();
    std::fs::write(data_dir.join(key_home::CHOICE_FILE), "file").unwrap();
    std::fs::write(data_dir.join(key_home::KEY_FILE), FIXTURE_KEY).unwrap();
    // Since v0.1.16: the master password turned on. The app's own store moves the key (the same `FIXTURE_KEY`, so the
    // secrets above stay readable) from `master.key` into `master.vault`, locked by `FIXTURE_PASSWORD`; the choice file stays.
    let homes = KeyHomeStore::new(Os::default(), Some(data_dir.to_path_buf()), true);
    assert!(homes.vault_enable(FIXTURE_PASSWORD).unwrap().is_empty());
    assert!(!data_dir.join(key_home::KEY_FILE).exists(), "the key left its file");
    // One file: fold the write-ahead log in so no `-wal` / `-shm` is left beside it.
    let conn = app_db::open(&db).unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
}

fn assert_connections(version: &str) {
    let loaded = connection::list_connections().unwrap();
    assert!(loaded.len() >= connections().len(), "{version}: no saved connection is missing");
    for expected in connections() {
        let found = loaded.iter().find(|record| record.id == expected.id);
        assert_eq!(found, Some(&expected), "{version}: saved connection {}", expected.name);
    }
    // The store's order: pinned first, then by name.
    let order: Vec<_> = loaded.iter().map(|record| (!record.is_pinned, record.name.to_lowercase())).collect();
    assert!(order.windows(2).all(|pair| pair[0] <= pair[1]), "{version}: pinned first, then by name");
    // The reading the app does of every record.
    let by_id: HashMap<_, _> = loaded.iter().map(|record| (record.id.as_str(), SavedConnection::from_record(record))).collect();
    let shop = &by_id[SHOP];
    assert_eq!((shop.kind, shop.save_password, shop.is_pinned, shop.disabled, shop.ssh_tunnel), (ConnectionKind::Postgres, true, true, false, true));
    assert_eq!(by_id[LOCAL].kind, ConnectionKind::Sqlite);
    assert_eq!(by_id[ORDERS].kind, ConnectionKind::Mongodb);
    assert_eq!(by_id[CACHE].kind, ConnectionKind::Redis);
    assert_eq!(by_id[EVENTS].kind, ConnectionKind::Clickhouse);
    assert_eq!(by_id[LEGACY].kind, ConnectionKind::Mariadb);
    // The record every released set holds for "a type this build does not drive" is an Oracle one: the
    // releases before the Oracle driver listed it disabled, this build drives it, and it must load
    // as that kind with its data intact.
    assert_eq!((by_id[UNKNOWN_TYPE].kind, by_id[UNKNOWN_TYPE].disabled), (ConnectionKind::Oracle, false), "{version}");
    // A type no build drives is still listed disabled, not dropped.
    let mut unknown = loaded.iter().find(|record| record.id == UNKNOWN_TYPE).unwrap().clone();
    unknown.db_type = "sybase".into();
    assert!(SavedConnection::from_record(&unknown).disabled, "an unknown type is listed disabled, not dropped");
    assert!(!by_id[ANALYTICS].ssh_tunnel);
    assert_eq!(records::try_load_saved_records().unwrap(), loaded);
    if since(version, "v0.1.12") {
        for expected in connections_v0_1_12() {
            assert_eq!(loaded.iter().find(|record| record.id == expected.id), Some(&expected), "{version}: saved connection {}", expected.name);
        }
        let duckdb = &by_id[FILES];
        assert_eq!((duckdb.kind, duckdb.disabled, duckdb.expects_password()), (ConnectionKind::Duckdb, false, false), "{version}");
        let mssql = &by_id[WAREHOUSE];
        assert_eq!((mssql.kind, mssql.disabled), (ConnectionKind::Mssql, false), "{version}");
    }
    if since(version, "v0.1.13") {
        for expected in connections_v0_1_13() {
            let found = loaded.iter().find(|record| record.id == expected.id);
            assert_eq!(found, Some(&expected), "{version}: saved connection {}", expected.name);
            // A saved URI is one the validation takes and the saving leaves as it is.
            let kind = by_id[expected.id.as_str()].kind;
            assert!(records::validate_uri(kind, &expected.uri).is_ok(), "{version}: {}", expected.uri);
            assert_eq!(records::sanitized_uri(&expected.uri).unwrap(), expected.uri, "{version}: {}", expected.uri);
        }
        assert_eq!(by_id[REPLICA].kind, ConnectionKind::Postgres, "{version}");
        assert_eq!(by_id[MIRROR].kind, ConnectionKind::Mysql, "{version}");
        assert_eq!(by_id[METRICS].kind, ConnectionKind::Clickhouse, "{version}");
        assert_eq!(by_id[ARCHIVE].kind, ConnectionKind::Mongodb, "{version}");
        // The TLS option is part of the URI the driver gets.
        assert!(by_id[REPLICA].uri.ends_with("?sslmode=require") && by_id[MIRROR].uri.ends_with("?ssl-mode=REQUIRED") && by_id[METRICS].uri.ends_with("?secure=true"), "{version}");
        // The copy keeps the lower agent access its source's own level gave it; the others stay.
        let copy = loaded.iter().find(|record| record.id == SHOP_COPY).unwrap();
        assert_eq!(copy.overrides_json, r#"{"agent.access":"schema","query.query_timeout_secs":30}"#, "{version}");
        assert_eq!(engine_connect::profile::ConnectionProfile::from_record(copy).agent_level(), Some(engine_connect::profile::AgentLevel::Schema), "{version}");
    }

    if since(version, "v0.1.16") {
        for expected in connections_v0_1_16() {
            assert_eq!(loaded.iter().find(|record| record.id == expected.id), Some(&expected), "{version}: saved connection {}", expected.name);
        }
        // A preset is the one key `preset` of the network settings; the driver kind stays what an older build drives.
        for (id, preset, kind) in [(TIDB, "tidb", ConnectionKind::Mysql), (COCKROACH, "cockroachdb", ConnectionKind::Postgres)] {
            assert_eq!((by_id[id].preset.map(|found| found.id), by_id[id].kind), (Some(preset), kind), "{version}: {id}");
            let record = loaded.iter().find(|record| record.id == id).unwrap();
            assert_eq!(serde_json::from_str::<serde_json::Value>(&record.network_settings_json).unwrap(), serde_json::json!({ "preset": preset }), "{version}");
        }
        // The overrides are stored as the text the dialog writes; an unknown key is skipped by a build that lacks it.
        use engine_connect::profile::{OverrideValue, Overrides, DATETIME_ZONE};
        let berlin = loaded.iter().find(|record| record.id == BERLIN).unwrap();
        assert_eq!(berlin.overrides_json, r#"{"connection.session_time_zone":"+02:00","results.datetime_zone":"Europe/Berlin"}"#, "{version}");
        let overrides = Overrides::from_json(&berlin.overrides_json);
        assert_eq!(overrides.get(DATETIME_ZONE), Some(&OverrideValue::Text("Europe/Berlin".into())), "{version}");
        assert_eq!(overrides.session_time_zone().as_deref(), Some("+02:00"), "{version}");
        assert_eq!(overrides.to_json(), berlin.overrides_json, "{version}: written back as it was");
        let uri = records::with_session_time_zone(berlin.uri.clone(), by_id[BERLIN].kind, "+02:00");
        assert!(uri.ends_with("?options=-c%20TimeZone%3D%3C%2B02%3E-02"), "{version}: {uri}");
    }

    if since(version, "v0.1.17") {
        for expected in connections_v0_1_17() {
            assert_eq!(loaded.iter().find(|record| record.id == expected.id), Some(&expected), "{version}: saved connection {}", expected.name);
            // A saved URI is one the validation takes and the saving leaves as it is (the wallet one holds no wallet password).
            assert!(records::validate_uri(by_id[expected.id.as_str()].kind, &expected.uri).is_ok(), "{version}: {}", expected.uri);
            assert_eq!(records::sanitized_uri(&expected.uri).unwrap(), expected.uri, "{version}: {}", expected.uri);
        }
        // The new presets are the one key `preset`, beside which the driver kind stays what an older build drives.
        for (id, preset, kind) in PRESETS_V0_1_17 {
            assert_eq!((by_id[id].preset.map(|found| found.id), by_id[id].kind), (Some(preset), kind), "{version}: {id}");
            let record = loaded.iter().find(|record| record.id == id).unwrap();
            assert_eq!(serde_json::from_str::<serde_json::Value>(&record.network_settings_json).unwrap(), serde_json::json!({ "preset": preset }), "{version}");
        }
        // The Secure switch of the Redis preset is the scheme of the saved URI; an older build reads `rediss://` as it does here.
        assert!(by_id[ELASTICACHE].uri.starts_with("rediss://"), "{version}");
        assert_eq!((by_id[WALLET].kind, by_id[WALLET].disabled, by_id[WALLET].preset.is_none()), (ConnectionKind::Oracle, false, true), "{version}");
    }

    if since(version, "v0.1.18") {
        for expected in connections_v0_1_18() {
            assert_eq!(loaded.iter().find(|record| record.id == expected.id), Some(&expected), "{version}: saved connection {}", expected.name);
            assert!(records::validate_uri(by_id[expected.id.as_str()].kind, &expected.uri).is_ok(), "{version}: {}", expected.uri);
            assert_eq!(records::sanitized_uri(&expected.uri).unwrap(), expected.uri, "{version}: {}", expected.uri);
        }
        // The Db2 connection is driven, keeps its password apart from the URI, and has no preset.
        assert_eq!((by_id[DB2].kind, by_id[DB2].disabled, by_id[DB2].preset.is_none()), (ConnectionKind::Db2, false, true), "{version}");
        assert!(!by_id[DB2].uri.contains("example-db2-password"), "{version}");
        assert_eq!((by_id[GENERATED_NAME].kind, by_id[GENERATED_NAME].name.as_str()), (ConnectionKind::Postgres, "shop-12.5-3f9a"), "{version}");
    }

    if since(version, "v0.1.19") {
        use engine_connect::profile::{ApprovalLevel, ConnectionProfile, OverrideValue, Overrides, AGENT_CHANGES, AGENT_PRODUCTION_DATABASES};
        for expected in connections_v0_1_19() {
            assert_eq!(loaded.iter().find(|record| record.id == expected.id), Some(&expected), "{version}: saved connection {}", expected.name);
            assert!(records::validate_uri(by_id[expected.id.as_str()].kind, &expected.uri).is_ok(), "{version}: {}", expected.uri);
            assert_eq!(records::sanitized_uri(&expected.uri).unwrap(), expected.uri, "{version}: {}", expected.uri);
        }
        // The deployment is options of the URI; the Sentinels' password is not one of them.
        assert_eq!((by_id[SENTINEL].kind, by_id[CLUSTER].kind), (ConnectionKind::Redis, ConnectionKind::Redis), "{version}");
        assert_eq!((records::redis_mode_of_uri(&by_id[SENTINEL].uri), records::redis_mode_of_uri(&by_id[CLUSTER].uri)), (Some("sentinel"), Some("cluster")), "{version}");
        assert!(records::uri_has_sentinels(&by_id[SENTINEL].uri) && !records::uri_has_sentinels(&by_id[CLUSTER].uri), "{version}");
        assert!(by_id[SENTINEL].uri.contains("master=main&nodes=sentinel-2.example.com:26379,sentinel-3.example.com:26379&sentinel_user=watch"), "{version}");
        assert!(by_id[CLUSTER].uri.contains("nodes=cluster-2.example.com:7000,cluster-3.example.com:7000"), "{version}");
        assert!(records::sentinel_password_option_of_uri(&by_id[SENTINEL].uri).is_none() && !by_id[SENTINEL].uri.contains("example-sentinel-password"), "{version}");
        assert!(records::public_connection_uri(&by_id[SENTINEL].uri).unwrap().contains("sentinel_user=watch"), "{version}: a shared URL keeps the deployment");
        // The overrides are text the dialog writes; the level and the production databases read back and are written as they were.
        let guarded = loaded.iter().find(|record| record.id == GUARDED).unwrap();
        assert_eq!(guarded.overrides_json, r#"{"agent.access":"read_write","agent.changes":"schema_and_dangerous","agent.production_databases":"shop,reporting"}"#, "{version}");
        let overrides = Overrides::from_json(&guarded.overrides_json);
        assert_eq!(overrides.get(AGENT_CHANGES), Some(&OverrideValue::Text("schema_and_dangerous".into())), "{version}");
        assert_eq!(overrides.get(AGENT_PRODUCTION_DATABASES), Some(&OverrideValue::Text("shop,reporting".into())), "{version}");
        assert_eq!((overrides.agent_changes(), overrides.production_databases()), (Some(ApprovalLevel::SchemaAndDangerous), vec!["shop".to_owned(), "reporting".to_owned()]), "{version}");
        assert_eq!(overrides.to_json(), guarded.overrides_json, "{version}: written back as it was");
        assert_eq!(ConnectionProfile::from_record(guarded).overrides.agent_changes(), Some(ApprovalLevel::SchemaAndDangerous), "{version}");
    }
    if since(version, "v0.1.21") {
        for expected in connections_v0_1_21() {
            assert_eq!(loaded.iter().find(|record| record.id == expected.id), Some(&expected), "{version}: saved connection {}", expected.name);
            assert!(records::validate_uri(by_id[expected.id.as_str()].kind, &expected.uri).is_ok(), "{version}: {}", expected.uri);
            assert_eq!(records::sanitized_uri(&expected.uri).unwrap(), expected.uri, "{version}: {}", expected.uri);
        }
        // The Firebird connection is driven, has no preset, keeps its password apart from the URI, and names its database by the file.
        let firebird = &by_id[FIREBIRD];
        assert_eq!((firebird.kind, firebird.disabled, firebird.preset.is_none()), (ConnectionKind::Firebird, false, true), "{version}");
        assert!(!firebird.uri.contains("example-firebird-password"), "{version}");
        assert_eq!(engine_connect::profile::endpoint_of(&firebird.uri).as_deref(), Some("firebird.example.com:3050/ledger.fdb"), "{version}");
        assert_eq!(records::public_connection_uri(&firebird.uri).unwrap(), firebird.uri, "{version}: a shared URL keeps the path and `wire_crypt`");
        // The new presets are the one key `preset`, beside which the driver kind stays what an older build drives.
        for (id, preset, kind) in PRESETS_V0_1_21 {
            assert_eq!((by_id[id].preset.map(|found| found.id), by_id[id].kind), (Some(preset), kind), "{version}: {id}");
            let record = loaded.iter().find(|record| record.id == id).unwrap();
            assert_eq!(serde_json::from_str::<serde_json::Value>(&record.network_settings_json).unwrap(), serde_json::json!({ "preset": preset }), "{version}");
        }
    }
    if since(version, "v0.1.23") {
        for expected in connections_v0_1_23() {
            assert_eq!(loaded.iter().find(|record| record.id == expected.id), Some(&expected), "{version}: saved connection {}", expected.name);
            assert!(records::validate_uri(by_id[expected.id.as_str()].kind, &expected.uri).is_ok(), "{version}: {}", expected.uri);
            assert_eq!(records::sanitized_uri(&expected.uri).unwrap(), expected.uri, "{version}: {}", expected.uri);
            assert_eq!(records::public_connection_uri(&expected.uri).unwrap(), expected.uri, "{version}: a shared URL keeps the routing options");
        }
        // Both are driven, have no password in the URI, and name their endpoint by the first contact point of a list and the catalog or keyspace.
        let (trino, cassandra, scylla) = (&by_id[TRINO], &by_id[CASSANDRA], &by_id[SCYLLADB]);
        assert_eq!((trino.kind, trino.disabled, trino.preset.is_none()), (ConnectionKind::Trino, false, true), "{version}");
        assert_eq!((cassandra.kind, cassandra.disabled, cassandra.preset.is_none()), (ConnectionKind::Cassandra, false, true), "{version}");
        for uri in [&trino.uri, &cassandra.uri, &scylla.uri] {
            assert!(!uri.contains("-password") && records::password_option_of_uri(uri).is_none(), "{version}: {uri}");
        }
        assert_eq!(engine_connect::profile::endpoint_of(&trino.uri).as_deref(), Some("trino.example.com:8443/iceberg"), "{version}");
        assert_eq!(engine_connect::profile::endpoint_of(&cassandra.uri).as_deref(), Some("cass1.example.com:9042,cass2.example.com:9043/events"), "{version}");
        // ScyllaDB is the Cassandra kind and the preset, in the one key `preset` beside which the driver kind stays what an older build drives.
        assert_eq!((scylla.kind, scylla.preset.map(|found| found.id)), (ConnectionKind::Cassandra, Some("scylladb")), "{version}");
        let record = loaded.iter().find(|record| record.id == SCYLLADB).unwrap();
        assert_eq!((record.db_type.as_str(), serde_json::from_str::<serde_json::Value>(&record.network_settings_json).unwrap()), ("cassandra", serde_json::json!({ "preset": "scylladb" })), "{version}");
    }
    if since(version, "v0.1.24") {
        for expected in connections_v0_1_24() {
            let found = loaded.iter().find(|record| record.id == expected.id);
            assert_eq!(found, Some(&expected), "{version}: saved connection {}", expected.name);
            assert!(records::validate_uri(by_id[expected.id.as_str()].kind, &expected.uri).is_ok(), "{version}: {}", expected.uri);
            assert_eq!(records::sanitized_uri(&expected.uri).unwrap(), expected.uri, "{version}: {}", expected.uri);
            assert_eq!(records::public_connection_uri(&expected.uri).unwrap(), expected.uri, "{version}: a shared URL keeps the routing options");
            // One kind for both servers; no password and no API key value in the URI.
            let saved = &by_id[expected.id.as_str()];
            assert_eq!((saved.kind, saved.disabled), (ConnectionKind::Elasticsearch, false), "{version}: {}", expected.name);
            assert!(records::password_option_of_uri(&saved.uri).is_none(), "{version}: {}", saved.uri);
            assert!(secrets_v0_1_24().iter().all(|(_, _, secret)| !saved.uri.contains(secret)), "{version}: {}", saved.uri);
            assert_eq!(records::uri_uses_api_key(&saved.uri), expected.id == ELASTICSEARCH_KEYED, "{version}: {}", saved.uri);
            let preset = (expected.id == OPENSEARCH).then_some("opensearch");
            assert_eq!(saved.preset.map(|found| found.id), preset, "{version}: {}", expected.name);
        }
        // The path is the prefix the cluster is served under, not a database of the endpoint.
        assert_eq!(engine_connect::profile::endpoint_of(&by_id[ELASTICSEARCH].uri).as_deref(), Some("es.example.com:9200"), "{version}");
        // The preset is the one key `preset` beside which the driver kind stays.
        let record = loaded.iter().find(|record| record.id == OPENSEARCH).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&record.network_settings_json).unwrap(), serde_json::json!({ "preset": "opensearch" }), "{version}");
    }
    if since(version, "v0.1.25") {
        for expected in connections_v0_1_25() {
            let found = loaded.iter().find(|record| record.id == expected.id);
            assert_eq!(found, Some(&expected), "{version}: saved connection {}", expected.name);
            assert!(records::validate_uri(by_id[expected.id.as_str()].kind, &expected.uri).is_ok(), "{version}: {}", expected.uri);
            assert_eq!(records::sanitized_uri(&expected.uri).unwrap(), expected.uri, "{version}: {}", expected.uri);
            assert_eq!(records::public_connection_uri(&expected.uri).unwrap(), expected.uri, "{version}: a shared URL keeps the sign-in and the routing");
            let saved = &by_id[expected.id.as_str()];
            let kind = if expected.db_type == "kafka" { ConnectionKind::Kafka } else { ConnectionKind::Nats };
            assert_eq!((saved.kind, saved.disabled, saved.preset.is_none()), (kind, false, true), "{version}: {}", expected.name);
            assert!(records::password_option_of_uri(&saved.uri).is_none(), "{version}: {}", saved.uri);
            assert!(secrets_v0_1_25().iter().all(|(_, _, secret)| !saved.uri.contains(secret)), "{version}: {}", saved.uri);
            // Only the token that is not saved is asked for before the connect: a connection with no sign-in, a certificate or a
            // credentials file asks nothing.
            assert_eq!(saved.expects_password(), expected.id == NATS_ASKS, "{version}: {}", expected.name);
            assert_eq!(saved.save_password, secrets_v0_1_25().iter().any(|(_, account, _)| *account == expected.id), "{version}: {}", expected.name);
        }
        // The servers as written; a path names no database.
        let endpoint = |id: &str| engine_connect::profile::endpoint_of(&by_id[id].uri);
        assert_eq!(endpoint(KAFKA_PLAIN).as_deref(), Some("kafka-1.example.com:9092,kafka-2.example.com:9092"), "{version}");
        assert_eq!(endpoint(KAFKA_SCRAM512).as_deref(), Some("kafka-a.example.com:9094,kafka-b.example.com:9095"), "{version}");
        assert_eq!(endpoint(NATS_PASSWORD).as_deref(), Some("nats.example.com:4222"), "{version}");
    }
    if since(version, "v0.1.26") {
        for expected in connections_v0_1_26() {
            let found = loaded.iter().find(|record| record.id == expected.id);
            assert_eq!(found, Some(&expected), "{version}: saved connection {}", expected.name);
            assert!(records::validate_uri(ConnectionKind::Dynamodb, &expected.uri).is_ok(), "{version}: {}", expected.uri);
            assert_eq!(records::sanitized_uri(&expected.uri).unwrap(), expected.uri, "{version}: {}", expected.uri);
            assert_eq!(records::public_connection_uri(&expected.uri).unwrap(), expected.uri, "{version}: a shared URL keeps the profile, the endpoint and that the keys are temporary");
            let saved = &by_id[expected.id.as_str()];
            assert_eq!((saved.kind, saved.disabled, saved.preset.is_none()), (ConnectionKind::Dynamodb, false, true), "{version}: {}", expected.name);
            assert!(records::password_option_of_uri(&saved.uri).is_none() && records::session_token_option_of_uri(&saved.uri).is_none(), "{version}: {}", saved.uri);
            assert!(secrets_v0_1_26().iter().all(|(_, _, secret)| !saved.uri.contains(secret)), "{version}: {}", saved.uri);
            assert_eq!(records::uri_has_session_token(&saved.uri), expected.id == DYNAMODB_TEMPORARY, "{version}: {}", saved.uri);
            assert_eq!(saved.save_password, expected.id != DYNAMODB_PROFILE, "{version}: {}", expected.name);
            assert!(!saved.expects_password(), "{version}: {}", expected.name);
        }
        let user = |id: &str| records::user_of_uri(&by_id[id].uri);
        assert_eq!((user(DYNAMODB_KEY).as_deref(), user(DYNAMODB_TEMPORARY).as_deref(), user(DYNAMODB_PROFILE)), (Some("AKIDEXAMPLE"), Some("ASIAEXAMPLE"), None), "{version}");
        // The server is the service of the region, or the endpoint.
        let servers = |id: &str| new_connection::servers_of(&by_id[id].uri);
        assert_eq!(servers(DYNAMODB_KEY), [("dynamodb.eu-west-1.amazonaws.com".to_owned(), 443)], "{version}");
        assert_eq!(servers(DYNAMODB_ENDPOINT), [("dynamodb.example.com".to_owned(), 8000)], "{version}");
    }
    // A connection of an earlier release states neither a level nor a production database: Default, and none.
    for older in loaded.iter().filter(|record| record.id != GUARDED) {
        let overrides = engine_connect::profile::Overrides::from_json(&older.overrides_json);
        assert_eq!((overrides.agent_changes(), overrides.production_databases().is_empty()), (None, true), "{version}: {}", older.name);
    }

    let loaded_projects = connection::list_projects().unwrap();
    for expected in projects() {
        assert_eq!(loaded_projects.iter().find(|project| project.id == expected.id), Some(&expected), "{version}: project {}", expected.id);
    }
    let members = connection::list_project_connection_ids("reports").unwrap();
    for id in [SHOP, ANALYTICS] {
        assert!(members.iter().any(|member| member == id), "{version}: project membership of {id}");
    }
}

fn assert_other_stores(version: &str, db: &Path) {
    for expected in aggregates() {
        let found = aggregate::get_aggregate(&expected.id).unwrap();
        // `SavedAggregate` has no `PartialEq`: its `Debug` shows every field.
        assert_eq!(format!("{found:?}"), format!("Some({expected:?})"), "{version}: aggregate {}", expected.id);
    }
    assert!(aggregate::list_aggregates(ORDERS, "orders").unwrap().len() >= 2);

    let carts = history::fetch_entries(ORDERS, "orders", "carts", 100).unwrap();
    assert!(carts.len() >= 2, "{version}: history");
    for (conn, database, collection, filter, project, sort, skip, limit, max_time, count) in HISTORY {
        let found = history::fetch_entries(conn, database, collection, 100)
            .unwrap()
            .into_iter()
            .find(|entry| entry.filter == *filter)
            .unwrap_or_else(|| panic!("{version}: history entry {filter}"));
        assert_eq!(
            (found.project.as_str(), found.sort.as_str(), found.skip, found.limit, found.max_time_ms, found.result_count),
            (*project, *sort, *skip, *limit, *max_time, *count)
        );
        assert!(found.timestamp > 0.0);
    }

    if since(version, "v0.1.12") {
        let conn = app_db::open(db).unwrap();
        let all = history::search_in(&conn, &history::HistoryFilter::default(), None, 1000).unwrap();
        let runs = RUNS_V0_1_12.iter().chain(if since(version, "v0.1.13") { RUNS_V0_1_13 } else { &[] });
        for (conn_uuid, database, _, filter, error, duration, kind, rows, at) in runs {
            let found = all
                .iter()
                .find(|entry| entry.conn_uuid == *conn_uuid && entry.database == *database && entry.filter == *filter)
                .unwrap_or_else(|| panic!("{version}: history run {filter}"));
            assert_eq!(
                (found.status.as_deref(), found.error.as_deref(), found.duration_ms, found.kind.as_deref(), found.result_count, found.timestamp),
                (Some(if error.is_some() { "failed" } else { "ok" }), *error, Some(*duration), Some(*kind), *rows, *at),
                "{version}: history run {filter}"
            );
        }
        // The rows the earlier releases' code writes (no duration, no error) are runs that worked.
        let carts = all.iter().find(|entry| entry.filter == r#"{"open":true}"#).unwrap();
        assert_eq!((carts.status.as_deref(), carts.error.as_deref(), carts.duration_ms), (Some("ok"), None, None), "{version}");
        // The name of the connection is kept with a run from v0.1.15 on; no run before has one made up. The
        // run of a connection that is not saved any more still says which one it was.
        let named = all.iter().filter(|entry| entry.conn_name.is_some()).count();
        if since(version, "v0.1.15") {
            for (conn_uuid, name, database, filter, rows, at) in RUNS_V0_1_15 {
                let found = all
                    .iter()
                    .find(|entry| entry.conn_uuid == *conn_uuid && entry.database == *database && entry.filter == *filter)
                    .unwrap_or_else(|| panic!("{version}: named run {filter}"));
                assert_eq!(
                    (found.conn_name.as_deref(), found.status.as_deref(), found.kind.as_deref(), found.result_count, found.timestamp),
                    (Some(*name), Some("ok"), Some("query"), *rows, *at),
                    "{version}: named run {filter}"
                );
            }
            assert_eq!(named, RUNS_V0_1_15.len(), "{version}");
            assert_eq!(history::stored_connection_name_in(&conn, RETIRED).unwrap().as_deref(), Some("Retired staging"), "{version}");
            assert!(connection::get_connection(RETIRED).unwrap().is_none(), "{version}: the connection of that run is gone");
        } else {
            assert_eq!(named, 0, "{version}");
        }
    }
    for (conn, state) in VIEW_STATE {
        assert_eq!(view_state::load_state(conn).unwrap().as_deref(), Some(*state), "{version}: view state");
    }
    let pins = pinned_nodes::list_all(db).unwrap();
    let expected_pins: Vec<_> = PINS.iter().map(|(c, n)| ((*c).to_owned(), (*n).to_owned())).collect();
    assert_eq!(&pins[..expected_pins.len()], &expected_pins[..], "{version}: pins in the order they were made");
    if since(version, "v0.1.18") {
        let scoped: Vec<_> = PINS_V0_1_18.iter().map(|(c, n)| ((*c).to_owned(), (*n).to_owned())).collect();
        assert_eq!(&pins[expected_pins.len()..expected_pins.len() + scoped.len()], &scoped[..], "{version}: pins of rows with a scoped provider id");
    }

    // The session, the update check, the diagram layouts and the conversations are documents of
    // the app: its own tests (`upgrade_compat` of tablex-gpui) read them with its own code.
}

fn assert_secrets(version: &str, db: &Path) {
    let store = secret_store(db);
    for (kind, account, value) in secrets_of(version) {
        assert_eq!(store.load(kind, &account).unwrap().as_deref(), Some(value), "{version}: secret {kind:?} {account}");
    }
    assert_eq!(store.load(SecretKind::Database, LOCAL).unwrap(), None, "no password was saved for the file connection");
}

/// A set that chose the key file (v0.1.11 on): the choice still reads as the file, and the key in it
/// opens the sealed secrets with no OS store at all.
fn assert_key_home(version: &str, db: &Path) {
    let data_dir = db.parent().unwrap();
    if data_dir.join(key_home::VAULT_FILE).exists() {
        return assert_vault(version, db);
    }
    assert!(!since(version, "v0.1.16"), "{version}: the set has the master password on");
    if !data_dir.join(key_home::CHOICE_FILE).exists() {
        return;
    }
    let homes = || KeyHomeStore::new(Os::default(), Some(data_dir.to_path_buf()), true);
    assert_eq!(homes().home().unwrap(), Home::File, "{version}: the key home");
    let store = EncryptedStore::new(Box::new(homes()), Some(db.to_path_buf()));
    for (kind, account, value) in secrets_of(version) {
        assert_eq!(store.load(kind, &account).unwrap().as_deref(), Some(value), "{version}: secret {kind:?} {account} through the key file");
    }
}

/// The set of a release that has the master password on (v0.1.16): `master.vault` is the 130 bytes of the format
/// (`TXVAULT`, version 1, Argon2id 64 MiB / 3 passes / 1 lane), it opens with the made-up password and holds `FIXTURE_KEY`,
/// a wrong password is told from damage, the key file it replaced is gone and the choice file stays. Through the key home
/// the secrets are locked until the password is typed, and then read as in every other set.
fn assert_vault(version: &str, db: &Path) {
    use engine_connect::vault::{self, KdfParams, VaultError};
    let data_dir = db.parent().unwrap();
    assert!(since(version, "v0.1.16"), "{version}: only a release from 0.1.16 on has a vault");
    assert!(!data_dir.join(key_home::KEY_FILE).exists(), "{version}: the key is in the vault, not in a file");
    assert_eq!(std::fs::read_to_string(data_dir.join(key_home::CHOICE_FILE)).unwrap(), "file", "{version}");
    let bytes = std::fs::read(data_dir.join(key_home::VAULT_FILE)).unwrap();
    assert_eq!((bytes.len(), &bytes[..8], bytes[8]), (130, b"TXVAULT\0".as_slice(), 1), "{version}: magic and format version");
    assert_eq!(vault::params_of(&bytes).unwrap(), KdfParams { memory_kib: 64 * 1024, iterations: 3, lanes: 1 }, "{version}");
    let key = vault::open(&bytes, FIXTURE_PASSWORD).unwrap();
    assert_eq!(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &key[..]), FIXTURE_KEY, "{version}: the vault holds the key of the secrets");
    assert_eq!(vault::open(&bytes, "not the password").unwrap_err(), VaultError::WrongPassword, "{version}");

    let homes = std::sync::Arc::new(KeyHomeStore::new(Os::default(), Some(data_dir.to_path_buf()), true));
    let store = EncryptedStore::new(Box::new(std::sync::Arc::clone(&homes)), Some(db.to_path_buf()));
    assert_eq!(homes.vault_status(), engine_connect::credentials::VaultStatus::Locked, "{version}: a new process starts locked");
    let (kind, account, _) = secrets_of(version).remove(0);
    assert!(matches!(store.load(kind, &account), Err(CredentialError::Locked)), "{version}");
    assert_eq!(homes.vault_unlock("not the password").unwrap_err(), CredentialError::WrongPassword, "{version}");
    homes.vault_unlock(FIXTURE_PASSWORD).unwrap();
    for (kind, account, value) in secrets_of(version) {
        assert_eq!(store.load(kind, &account).unwrap().as_deref(), Some(value), "{version}: secret {kind:?} {account} through the vault");
    }
}

/// Each release's data dir, checked in a process of its own (the stores keep one database per
/// process): this test starts itself once per version with `TABLEX_COMPAT_VERSION` set.
#[test]
fn every_released_version_loads_and_survives_a_round_trip() {
    const SELF: &str = "every_released_version_loads_and_survives_a_round_trip";
    if let Ok(version) = std::env::var("TABLEX_COMPAT_VERSION") {
        return check_version(&version);
    }
    for version in VERSIONS {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([SELF, "--exact", "--test-threads=1"])
            .env("TABLEX_COMPAT_VERSION", version)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{version}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"), "{version} did not run");
    }
}

/// 0.1.16 (SSH profiles, migration 9): a connection of an earlier release has its tunnel inline and
/// links to no profile. It reads, resolves, finds its saved secrets and connects exactly as before;
/// only a user who makes a profile from it changes anything, and deleting that profile gives the
/// connection back the route it had.
fn assert_inline_ssh_is_what_it_was(version: &str, db: &Path) {
    use engine_connect::tunnel::profile::{self, SshProfile};
    use engine_connect::tunnel::ssh::{SecretHop, SecretNeed, SshAuthMethod, SshSecrets, SshSettings};

    // The sets before 0.1.16 have no profile; the v0.1.16 set has one, and only `LINKED` links to it (its snapshot is the
    // profile's route, so it resolves to itself too).
    let has_profile = since(version, "v0.1.16");
    for record in connection::list_connections().unwrap() {
        if let Ok(settings) = SshSettings::parse(&record.network_settings_json) {
            let linked = has_profile && record.id == LINKED;
            assert_eq!(settings.profile_id.as_deref(), linked.then_some(PROFILE), "{version}: {}", record.name);
            assert_eq!(profile::resolve_at(db, &settings).unwrap(), settings, "{version}: {} resolves to itself", record.name);
        }
    }
    assert_eq!(profile::list(db).unwrap().len(), usize::from(has_profile), "{version}: no profile is made up");
    assert_eq!(profile::link_counts(db).unwrap().len(), usize::from(has_profile), "{version}");

    let shop = connection::get_connection(SHOP).unwrap().unwrap();
    let before = SshSettings::parse(&shop.network_settings_json).unwrap();
    assert!(before.enabled && before.host == "bastion.example.com" && before.auth == SshAuthMethod::KeyFile, "{version}");
    // The saved secrets are found under the connection's own account.
    let found = SshSecrets::load(&secret_store(db), &engine_connect::connect::accounts_of(SHOP), &before);
    assert_eq!(
        found.get(SecretHop::Bastion, SecretNeed::Passphrase).map(|secret| secret.expose().to_owned()).as_deref(),
        Some("example-ssh-passphrase"),
        "{version}"
    );

    // Save as profile: the connection links and keeps a snapshot an older build connects with.
    let made = SshProfile::new("compat-profile".into(), "Shared bastion".into(), &before, 5.0);
    profile::save(db, &made).unwrap();
    let mut linked = shop.clone();
    linked.network_settings_json = before.linked_to(&made).write_into(&shop.network_settings_json);
    connection::upsert_connection(&linked).unwrap();
    let stored = connection::get_connection(SHOP).unwrap().unwrap();
    let snapshot = SshSettings::parse(&stored.network_settings_json).unwrap();
    assert_eq!(snapshot.profile_id.as_deref(), Some("compat-profile"), "{version}");
    assert_eq!((snapshot.host.as_str(), snapshot.port.as_str(), snapshot.user.as_str()), (before.host.as_str(), before.port.as_str(), before.user.as_str()), "{version}");
    assert_eq!(profile::resolve_at(db, &snapshot).unwrap(), snapshot, "{version}: the profile has the connection's route");
    assert_eq!(profile::link_counts(db).unwrap().get("compat-profile"), Some(&1), "{version}");
    assert_eq!(
        SshSecrets::load(&secret_store(db), &engine_connect::connect::accounts_of(SHOP), &profile::resolve_at(db, &snapshot).unwrap())
            .get(SecretHop::Bastion, SecretNeed::Passphrase)
            .map(|secret| secret.expose().to_owned()),
        None,
        "{version}: a linked route looks under the profile's account, not the connection's"
    );

    // Deleting the profile copies the route back: the connection is what it was.
    assert_eq!(profile::delete(db, "compat-profile").unwrap(), [SHOP]);
    let back = SshSettings::parse(&connection::get_connection(SHOP).unwrap().unwrap().network_settings_json).unwrap();
    assert_eq!(back, before, "{version}: Save as profile, then delete, gives the inline route back");
    // The others were never touched.
    for record in connection::list_connections().unwrap().iter().filter(|record| record.id != SHOP && record.id != LINKED) {
        assert!(!record.network_settings_json.contains("profileId"), "{version}: {}", record.name);
    }
}

/// 0.1.16 (connection presets): a connection of an earlier release names no preset and reads as a
/// plain connection of its kind. A preset is one key of `network_settings_json`; saving it keeps the
/// kind in `db_type`, the tunnel settings and every other key, and a build that does not know the key
/// (an older tablex, or a newer one's id this build lacks) still reads the connection as a plain one:
/// the route parses, the key survives that build's own saves, and the kind is unchanged.
fn assert_presets_change_nothing_for_old_connections(version: &str) {
    use engine_connect::preset;
    use engine_connect::tunnel::ssh::SshSettings;

    // The sets before 0.1.16 name no preset; the v0.1.16 one has two connections that do, the v0.1.17 one five more, the v0.1.21 one three, the v0.1.23 one ScyllaDB, the v0.1.24 one OpenSearch.
    let mut named: Vec<(&str, &str)> = Vec::new();
    if since(version, "v0.1.16") {
        named.extend([(TIDB, "tidb"), (COCKROACH, "cockroachdb")]);
    }
    if since(version, "v0.1.17") {
        named.extend(PRESETS_V0_1_17.iter().map(|(id, preset, _)| (*id, *preset)));
    }
    if since(version, "v0.1.21") {
        named.extend(PRESETS_V0_1_21.iter().map(|(id, preset, _)| (*id, *preset)));
    }
    if since(version, "v0.1.23") {
        named.push((SCYLLADB, "scylladb"));
    }
    if since(version, "v0.1.24") {
        named.push((OPENSEARCH, "opensearch"));
    }
    let before = connection::list_connections().unwrap();
    for record in &before {
        let expected = named.iter().find(|(id, _)| *id == record.id).map(|(_, preset)| *preset);
        assert_eq!(preset::of_network_json(&record.network_settings_json).map(|found| found.id), expected, "{version}: {}", record.name);
        assert_eq!(SavedConnection::from_record(record).preset.map(|found| found.id), expected, "{version}: {}", record.name);
    }

    let shop = connection::get_connection(SHOP).unwrap().unwrap();
    // Every preset this build knows, not one of them: each is the same one key beside the tunnel settings.
    for chosen in preset::PRESETS {
        let mut marked = shop.clone();
        marked.network_settings_json = preset::write_into(&shop.network_settings_json, Some(chosen));
        connection::upsert_connection(&marked).unwrap();
        let stored = connection::get_connection(SHOP).unwrap().unwrap();
        assert_eq!(SavedConnection::from_record(&stored).preset, Some(chosen), "{version}");
        assert_eq!(stored.db_type, shop.db_type, "{version}: the driver kind is what an older build reads");
        // The tunnel is what it was, with or without the key; a build that does not know the key keeps it.
        assert_eq!(SshSettings::parse(&stored.network_settings_json).unwrap(), SshSettings::parse(&shop.network_settings_json).unwrap(), "{version}");
        let resaved = SshSettings::parse(&stored.network_settings_json).unwrap().write_into(&stored.network_settings_json);
        assert_eq!(preset::of_network_json(&resaved), Some(chosen), "{version}: another build's save keeps the key");

        // Removing the preset gives the record back.
        let cleared = preset::write_into(&stored.network_settings_json, None);
        assert_eq!(SavedConnection::from_record(&SavedConnectionRecord { network_settings_json: cleared, ..stored }).preset, None, "{version}");
    }
    connection::upsert_connection(&shop).unwrap();
}

/// 0.1.16 (SSH profiles, virtual keys): in the v0.1.16 set `LINKED` links to the profile with its route as a snapshot, the
/// profile (a bastion with a key file and a jump host) reads, its secrets are under its own account and a connect finds them,
/// and deleting the profile copies the route into the connection. The virtual keys of the set read back as they were
/// declared. The earlier sets hold neither.
fn assert_ssh_profile_and_virtual_keys_of_0_1_16(version: &str, db: &Path) {
    use engine_connect::tunnel::profile;
    use engine_connect::tunnel::ssh::{SecretHop, SecretNeed, SshAuthMethod, SshSecrets, SshSettings};
    use engine_storage::virtual_keys;

    let keys = virtual_keys::list_all(db).unwrap();
    if !since(version, "v0.1.16") {
        assert!(keys.is_empty(), "{version}: no virtual key is made up");
        return;
    }
    // The keys, in the order they were declared, each as it was written.
    let strings = |list: &[&str]| list.iter().map(|text| (*text).to_owned()).collect::<Vec<_>>();
    let expected: Vec<_> = virtual_keys_v0_1_16()
        .into_iter()
        .enumerate()
        .map(|(index, (conn, kind, database, schema, table, name, columns, ref_database, ref_schema, ref_table, ref_columns, _))| {
            let key = virtual_keys::VirtualKey {
                id: index as i64 + 1,
                database: database.into(),
                schema: schema.into(),
                table: table.into(),
                kind,
                name: name.into(),
                columns: strings(columns),
                ref_database: ref_database.into(),
                ref_schema: ref_schema.into(),
                ref_table: ref_table.into(),
                ref_columns: strings(ref_columns),
            };
            (conn.to_owned(), key)
        })
        .collect();
    assert_eq!(keys, expected, "{version}: virtual keys");
    assert_eq!(virtual_keys::list(db, SHOP).unwrap().len(), 2, "{version}");
    assert_eq!(virtual_keys::list(db, ANALYTICS).unwrap().len(), 1, "{version}");

    // The profile and the link.
    let found = profile::get(db, PROFILE).unwrap().expect("the profile");
    assert_eq!((found.name.as_str(), found.created_at, found.updated_at), (PROFILE_NAME, 1_700_000_000.0, 1_700_000_000.0), "{version}");
    let route = &found.settings;
    assert_eq!((route.host.as_str(), route.port.as_str(), route.user.as_str(), route.auth, route.key_path.as_str()), ("bastion.example.com", "2200", "deploy", SshAuthMethod::KeyFile, "/keys/id_shared"), "{version}");
    assert_eq!(route.jumps.len(), 1, "{version}");
    assert_eq!((route.jumps[0].host.as_str(), route.jumps[0].port.as_str(), route.jumps[0].user.as_str()), ("gate.example.com", "22", "hop"), "{version}");
    assert!(route.remote_host.is_empty() && route.profile_id.is_none(), "{version}: a profile holds the route only");
    assert_eq!(profile::link_counts(db).unwrap().get(PROFILE), Some(&1), "{version}");
    assert_eq!(profile::linked_to(db, PROFILE).unwrap().iter().map(|linked| linked.id.as_str()).collect::<Vec<_>>(), [LINKED], "{version}");

    let record = connection::get_connection(LINKED).unwrap().unwrap();
    assert_eq!(record.network_settings_json, linked_network(), "{version}: as the app writes it");
    let linked = SshSettings::parse(&record.network_settings_json).unwrap();
    assert_eq!((linked.profile_id.as_deref(), linked.profile_name.as_str()), (Some(PROFILE), PROFILE_NAME), "{version}");
    assert_eq!((linked.remote_host.as_str(), linked.remote_port.as_str(), linked.enabled), ("billing-db.internal.example.com", "5432", true), "{version}");
    // The snapshot is the profile's route: an older build, which knows no profile, connects with it.
    assert_eq!((linked.host.as_str(), linked.user.as_str(), linked.jumps.len()), ("bastion.example.com", "deploy", 1), "{version}");
    let resolved = profile::resolve_at(db, &linked).unwrap();
    assert_eq!(resolved, linked, "{version}");
    // The secrets are under the profile's account, not the connection's.
    let secrets = SshSecrets::load(&secret_store(db), &engine_connect::connect::accounts_of(LINKED), &resolved);
    assert_eq!(secrets.get(SecretHop::Bastion, SecretNeed::Passphrase).map(|secret| secret.expose().to_owned()).as_deref(), Some("example-profile-passphrase"), "{version}");
    assert_eq!(secrets.get(SecretHop::Jump(0), SecretNeed::Password).map(|secret| secret.expose().to_owned()).as_deref(), Some("example-profile-jump-password"), "{version}");
    assert!(secret_store(db).load(SecretKind::SshPassphrase, LINKED).unwrap().is_none(), "{version}: nothing under the connection's own account");

    // Deleting the profile copies its route into the connection and unlinks it.
    assert_eq!(profile::delete(db, PROFILE).unwrap(), [LINKED], "{version}");
    let detached = SshSettings::parse(&connection::get_connection(LINKED).unwrap().unwrap().network_settings_json).unwrap();
    assert_eq!((detached.profile_id, detached.host.as_str(), detached.jumps.len(), detached.remote_host.as_str()), (None, "bastion.example.com", 1, "billing-db.internal.example.com"), "{version}");
    assert!(profile::list(db).unwrap().is_empty(), "{version}");
}

/// 0.1.17 (the wallet password of an Oracle connection, `SecretKind::WalletPassword`): a connection of an earlier release has
/// none, and one without a wallet never asks the store for one. The v0.1.17 set holds one under the id of `WALLET`: the saved
/// URI names the wallet but holds no password, the secret reads back, it goes into the connect URI once, and deleting the
/// connection's secrets takes it along. No table changes: it is one more row of `secrets`, which an older build never reads.
fn assert_wallet_password_of_0_1_17(version: &str, db: &Path) {
    let store = secret_store(db);
    let saved = |id: &str| SavedConnection::from_record(&connection::get_connection(id).unwrap().unwrap());
    // The Oracle connection every set holds names no wallet: nothing is read for it.
    assert_eq!(records::saved_wallet_password(&saved(UNKNOWN_TYPE), &store).unwrap(), None, "{version}");
    assert_eq!(store.load(SecretKind::WalletPassword, UNKNOWN_TYPE).unwrap(), None, "{version}");
    if !since(version, "v0.1.17") {
        assert!(connection::get_connection(WALLET).unwrap().is_none(), "{version}: no wallet connection");
        return;
    }
    let wallet = saved(WALLET);
    assert!(records::uri_has_wallet(&wallet.uri) && records::wallet_password_option_of_uri(&wallet.uri).is_none(), "{version}: {}", wallet.uri);
    assert_eq!(records::saved_wallet_password(&wallet, &store).unwrap().as_deref(), Some("example-wallet-password"), "{version}");
    let uri = records::with_wallet_password(&wallet.uri, "example-wallet-password");
    assert_eq!(records::wallet_password_option_of_uri(&uri).as_deref(), Some("example-wallet-password"), "{version}");
    assert_eq!(records::sanitized_uri(&uri).unwrap(), wallet.uri, "{version}: a save puts the password back into the store, not the URI");
    // The connection's own password and the wallet's are two secrets.
    assert_eq!(store.load(SecretKind::Database, WALLET).unwrap(), None, "{version}");
    store.delete_all(WALLET).unwrap();
    assert_eq!(store.load(SecretKind::WalletPassword, WALLET).unwrap(), None, "{version}: deleting the connection's secrets takes it");
    assert_eq!(records::saved_wallet_password(&wallet, &store).unwrap(), None, "{version}");
}

/// 0.1.19 (Redis Sentinels and clusters): the deployment is options of the connection's own URI (`mode`, `master`, `nodes`,
/// `sentinel_user`) and the Sentinels' password a row of `secrets` (`SecretKind::SentinelPassword`) that goes into the connect URI
/// as `sentinel_password` and never into the saved one. A connection of an earlier release names none of it: it is a single
/// server, nothing is read from the store for it, and an option this build does not know stays in the URI as it was written
/// (a save never drops what it could not read). No table or column changes; an older build opens a Sentinel or cluster
/// connection as a single server at its first node, and never reads the new row.
fn assert_redis_deployments_of_0_1_19(version: &str, db: &Path) {
    let store = secret_store(db);
    let cache = connection::get_connection(CACHE).unwrap().unwrap();
    let saved = SavedConnection::from_record(&cache);
    assert_eq!((records::redis_mode_of_uri(&saved.uri), records::uri_has_sentinels(&saved.uri)), (None, false), "{version}: {}", saved.uri);
    assert_eq!(records::saved_sentinel_password(&saved, &store).unwrap(), None, "{version}: a single server asks the store for nothing");

    // A Sentinel connection beside the old ones: saved, read back as it was, its password in the store only.
    let uri = "redis://app@sentinel-1.example.com:26379?mode=sentinel&master=main&nodes=sentinel-2.example.com:26379&sentinel_user=watch";
    connection::upsert_connection(&SavedConnectionRecord { uri: uri.into(), ..cache.clone() }).unwrap();
    let stored = connection::get_connection(CACHE).unwrap().unwrap();
    assert_eq!(stored.uri, uri, "{version}");
    let sentinel = SavedConnection::from_record(&stored);
    assert_eq!(records::redis_mode_of_uri(&sentinel.uri), Some("sentinel"), "{version}");
    store.write(SecretKind::SentinelPassword, CACHE, "example-sentinel-password").unwrap();
    assert_eq!(records::saved_sentinel_password(&sentinel, &store).unwrap().as_deref(), Some("example-sentinel-password"), "{version}");
    let runtime = records::with_sentinel_password(&sentinel.uri, "example-sentinel-password");
    assert_eq!(records::sentinel_password_option_of_uri(&runtime).as_deref(), Some("example-sentinel-password"), "{version}");
    assert_eq!(records::sanitized_uri(&runtime).unwrap(), sentinel.uri, "{version}: a save puts the password into the store, not the URI");
    assert_eq!(store.load(SecretKind::Database, CACHE).unwrap(), None, "{version}: the data nodes' password is another secret");
    store.delete_all(CACHE).unwrap();
    assert_eq!(store.load(SecretKind::SentinelPassword, CACHE).unwrap(), None, "{version}: deleting the connection's secrets takes it");

    // An option of a later build stays where it was, and a mode this build does not know is a single server.
    let later = "redis://cache.example.com:6379?mode=replica&shard=2&protocol=resp3";
    connection::upsert_connection(&SavedConnectionRecord { uri: later.into(), ..cache.clone() }).unwrap();
    let stored = connection::get_connection(CACHE).unwrap().unwrap();
    assert_eq!((records::redis_mode_of_uri(&stored.uri), records::sanitized_uri(&stored.uri).unwrap().as_str()), (None, later), "{version}");
    connection::upsert_connection(&cache).unwrap();
}

/// The Sentinel password of the v0.1.19 set is a row of its own, found under the connection's account, put into the connect URI
/// as `sentinel_password` and kept out of the saved URI; the cluster asks the store for nothing. Every set before holds none.
fn assert_sentinel_password_of_0_1_19(version: &str, db: &Path) {
    let store = secret_store(db);
    if !since(version, "v0.1.19") {
        assert_eq!(store.load(SecretKind::SentinelPassword, SENTINEL).unwrap(), None, "{version}");
        return;
    }
    let by_id = |id: &str| SavedConnection::from_record(&connection::get_connection(id).unwrap().unwrap());
    let (sentinel, cluster) = (by_id(SENTINEL), by_id(CLUSTER));
    assert_eq!(records::saved_sentinel_password(&sentinel, &store).unwrap().as_deref(), Some("example-sentinel-password"), "{version}");
    assert_eq!(records::saved_sentinel_password(&cluster, &store).unwrap(), None, "{version}");
    assert_eq!(store.load(SecretKind::Database, SENTINEL).unwrap().as_deref(), Some("example-redis-password"), "{version}: the data nodes' password is another row");
    let runtime = records::with_sentinel_password(&sentinel.uri, "example-sentinel-password");
    assert_eq!(records::sanitized_uri(&runtime).unwrap(), sentinel.uri, "{version}");
    // Deleting the connection's secrets takes the Sentinel password with the others.
    store.delete_all(SENTINEL).unwrap();
    assert_eq!((store.load(SecretKind::SentinelPassword, SENTINEL).unwrap(), store.load(SecretKind::Database, SENTINEL).unwrap()), (None, None), "{version}");
}

/// 0.1.21 (Firebird): a connection of an earlier release is none; the v0.1.21 set holds one under the id of `FIREBIRD`, whose password
/// is a row of `secrets` of the usual kind, never in the URI, and goes with the connection's other secrets when they are deleted.
fn assert_firebird_password_of_0_1_21(version: &str, db: &Path) {
    let store = secret_store(db);
    if !since(version, "v0.1.21") {
        assert!(connection::get_connection(FIREBIRD).unwrap().is_none(), "{version}: no Firebird connection");
        assert_eq!(store.load(SecretKind::Database, FIREBIRD).unwrap(), None, "{version}");
        return;
    }
    let firebird = SavedConnection::from_record(&connection::get_connection(FIREBIRD).unwrap().unwrap());
    assert!(records::password_option_of_uri(&firebird.uri).is_none(), "{version}: {}", firebird.uri);
    assert_eq!(store.load(SecretKind::Database, FIREBIRD).unwrap().as_deref(), Some("example-firebird-password"), "{version}");
    store.delete_all(FIREBIRD).unwrap();
    assert_eq!(store.load(SecretKind::Database, FIREBIRD).unwrap(), None, "{version}");
}

/// 0.1.23 (Trino, Cassandra): a connection of an earlier release is none; the v0.1.23 set holds two under the ids of `TRINO` and `CASSANDRA`,
/// whose passwords are rows of `secrets` of the usual kind, never in the URI, and go with the connection's other secrets when they are deleted.
fn assert_passwords_of_0_1_23(version: &str, db: &Path) {
    let store = secret_store(db);
    if !since(version, "v0.1.23") {
        for id in [TRINO, CASSANDRA, SCYLLADB] {
            assert!(connection::get_connection(id).unwrap().is_none(), "{version}: no connection {id}");
            assert_eq!(store.load(SecretKind::Database, id).unwrap(), None, "{version}");
        }
        return;
    }
    for (id, password) in [(TRINO, "example-trino-password"), (CASSANDRA, "example-cassandra-password")] {
        let saved = SavedConnection::from_record(&connection::get_connection(id).unwrap().unwrap());
        assert!(records::password_option_of_uri(&saved.uri).is_none(), "{version}: {}", saved.uri);
        assert_eq!(store.load(SecretKind::Database, id).unwrap().as_deref(), Some(password), "{version}");
        store.delete_all(id).unwrap();
        assert_eq!(store.load(SecretKind::Database, id).unwrap(), None, "{version}");
    }
}

/// 0.1.24 (Elasticsearch, OpenSearch): a connection of an earlier release is none; the v0.1.24 set holds two passwords and one API key,
/// rows of `secrets` of the usual kind. What the driver is given is built from the saved URI and the stored secret: a password goes into
/// the userinfo, an API key into its `api_key` option, and saving that URI again gives the saved one back. Deleting the connection's
/// secrets takes them.
fn assert_search_secrets_of_0_1_24(version: &str, db: &Path) {
    let store = secret_store(db);
    if !since(version, "v0.1.24") {
        for id in [ELASTICSEARCH, ELASTICSEARCH_KEYED, OPENSEARCH, OPENSEARCH_URL] {
            assert!(connection::get_connection(id).unwrap().is_none(), "{version}: no connection {id}");
            assert_eq!(store.load(SecretKind::Database, id).unwrap(), None, "{version}");
        }
        return;
    }
    for (id, secret, expected) in [
        (ELASTICSEARCH, "example-elasticsearch-password", "elasticsearch://elastic:example-elasticsearch-password@es.example.com:9200/search?system_indices=true&secure=true&ca_cert=%2Fetc%2Fssl%2Fexample-ca.pem"),
        (ELASTICSEARCH_KEYED, "example+api/key==", "elasticsearch://es-logs.example.com:9243?tls_verify=false&secure=true&api_key=example%2Bapi%2Fkey%3D%3D"),
        (OPENSEARCH, "example-opensearch-password", "opensearch://admin:example-opensearch-password@opensearch.example.com:9200?secure=true"),
    ] {
        let saved = SavedConnection::from_record(&connection::get_connection(id).unwrap().unwrap());
        assert_eq!(store.load(SecretKind::Database, id).unwrap().as_deref(), Some(secret), "{version}");
        let runtime = records::runtime_uri(&saved.uri, secret).unwrap();
        assert_eq!(runtime, expected, "{version}: what the driver connects with");
        assert_eq!(records::sanitized_uri(&runtime).unwrap(), saved.uri, "{version}: a save puts the secret into the store, not the URI");
        store.delete_all(id).unwrap();
        assert_eq!(store.load(SecretKind::Database, id).unwrap(), None, "{version}");
    }
    assert_eq!(store.load(SecretKind::Database, OPENSEARCH_URL).unwrap(), None, "{version}: no password was saved for the plain URL");
}

/// 0.1.25 (Kafka, NATS): a connection of an earlier release is neither; the v0.1.25 set holds four passwords, one token and one seed,
/// rows of `secrets` of the usual kind. What the driver is given is built from the saved URI and the stored secret, and saving that
/// URI again gives the saved one back. Deleting the connection's secrets takes them.
fn assert_stream_secrets_of_0_1_25(version: &str, db: &Path) {
    let store = secret_store(db);
    if !since(version, "v0.1.25") {
        for expected in connections_v0_1_25() {
            assert!(connection::get_connection(&expected.id).unwrap().is_none(), "{version}: no connection {}", expected.name);
            assert_eq!(store.load(SecretKind::Database, &expected.id).unwrap(), None, "{version}");
        }
        return;
    }
    let secrets = secrets_v0_1_25();
    for (id, runtime_expected) in [
        (KAFKA_PLAIN, "kafka://app:example-kafka-password@kafka-1.example.com:9092,kafka-2.example.com:9092/?sasl=plain"),
        (KAFKA_SCRAM256, "kafka://billing:example%2Fscram%40pass%3Fword%23@kafka-scram.example.com:9093/?sasl=scram-sha-256&tls=true&ca_cert=%2Fetc%2Fssl%2Fexample-ca.pem"),
        (KAFKA_SCRAM512, "kafka://audit:example-scram512-password@kafka-a.example.com:9094,kafka-b.example.com:9095/?sasl=scram-sha-512&tls=true&tls_verify=ca&show_internal=true"),
        (NATS_PASSWORD, "nats://app:example-nats-password@nats.example.com:4222?auth=password&servers=nats-2.example.com%3A4222%2Cnats-3.example.com%3A4222&secure=true"),
        (NATS_TOKEN, "nats://:example+nats%2Ftoken%3D@nats-token.example.com:4222?auth=token"),
        (NATS_NKEY, "nats://:SUEXAMPLENOTAREALSEED@nats-nkey.example.com:4222?auth=nkey"),
    ] {
        let secret = secrets.iter().find(|(_, account, _)| account == id).unwrap().2;
        let saved = SavedConnection::from_record(&connection::get_connection(id).unwrap().unwrap());
        assert_eq!(store.load(SecretKind::Database, id).unwrap().as_deref(), Some(secret), "{version}: {id}");
        let runtime = records::runtime_uri(&saved.uri, secret).unwrap();
        assert_eq!(runtime, runtime_expected, "{version}: what the driver connects with");
        assert_eq!(records::sanitized_uri(&runtime).unwrap(), saved.uri, "{version}: a save puts the secret into the store, not the URI");
        store.delete_all(id).unwrap();
        assert_eq!(store.load(SecretKind::Database, id).unwrap(), None, "{version}");
    }
    for id in [KAFKA_OPEN, KAFKA_MTLS, NATS_OPEN, NATS_CREDS, NATS_ASKS] {
        assert_eq!(store.load(SecretKind::Database, id).unwrap(), None, "{version}: no secret was saved for {id}");
    }
}

/// 0.1.26 (DynamoDB): a connection of an earlier release is none; the v0.1.26 set holds three secret access keys and one session
/// token, the token a secret of its own kind under the connection's account. The driver is given both in the URI it builds from the
/// saved one, and saving that URI again gives the saved one back. Only the connection with temporary keys reads a token.
fn assert_dynamodb_secrets_of_0_1_26(version: &str, db: &Path) {
    let store = secret_store(db);
    if !since(version, "v0.1.26") {
        for expected in connections_v0_1_26() {
            assert!(connection::get_connection(&expected.id).unwrap().is_none(), "{version}: no connection {}", expected.name);
            assert_eq!(store.load(SecretKind::Database, &expected.id).unwrap(), None, "{version}");
            assert_eq!(store.load(SecretKind::SessionToken, &expected.id).unwrap(), None, "{version}");
        }
        return;
    }
    for (id, secret, token, runtime_expected) in [
        (DYNAMODB_KEY, "example/aws+secret=key", None, "dynamodb://AKIDEXAMPLE:example%2Faws+secret%3Dkey@eu-west-1"),
        (DYNAMODB_TEMPORARY, "example/temporary+secret", Some("example+session/token=="), "dynamodb://ASIAEXAMPLE:example%2Ftemporary+secret@us-east-1?session_token=example%2Bsession%2Ftoken%3D%3D"),
        (DYNAMODB_ENDPOINT, "example-endpoint-secret", None, "dynamodb://AKIDEXAMPLE:example-endpoint-secret@us-east-1?endpoint=http%3A%2F%2Fdynamodb.example.com%3A8000"),
    ] {
        let saved = SavedConnection::from_record(&connection::get_connection(id).unwrap().unwrap());
        assert_eq!(store.load(SecretKind::Database, id).unwrap().as_deref(), Some(secret), "{version}: {id}");
        assert_eq!(records::saved_session_token(&saved, &store).unwrap().as_deref(), token, "{version}: {id}");
        let mut runtime = records::runtime_uri(&saved.uri, secret).unwrap();
        if let Some(token) = token {
            runtime = records::with_session_token(&runtime, token);
        }
        assert_eq!(runtime, runtime_expected, "{version}: what the driver connects with");
        assert_eq!(records::sanitized_uri(&runtime).unwrap(), saved.uri, "{version}: a save puts both secrets into the store, not the URI");
        store.delete_all(id).unwrap();
        assert_eq!(store.load(SecretKind::Database, id).unwrap(), None, "{version}");
        assert_eq!(store.load(SecretKind::SessionToken, id).unwrap(), None, "{version}: the token goes with the connection");
    }
    assert_eq!(store.load(SecretKind::Database, DYNAMODB_PROFILE).unwrap(), None, "{version}: a profile has no secret of its own");
}

fn check_version(version: &str) {
    let _turn = serial();
    let (_dir, db) = use_fixture(version);

    // Loading.
    assert_connections(version);
    assert_other_stores(version, &db);
    assert_secrets(version, &db);
    assert_key_home(version, &db);

    // The round trip: write through the stores (as the app does on any change), read again.
    let all = connection::list_connections().unwrap();
    connection::upsert_connections_batch(&all).unwrap();
    let mut renamed = all.iter().find(|record| record.id == SHOP).unwrap().clone();
    renamed.name.push_str(" (renamed)");
    connection::upsert_connection(&renamed).unwrap();
    connection::set_connection_pinned(UNKNOWN_TYPE, true).unwrap();
    history::save_entry(ORDERS, "orders", "carts", r#"{"new":1}"#, "", "", 0, 0, 0, 0).unwrap();
    pinned_nodes::pin(&db, ORDERS, r#"["database","orders"]"#).unwrap();
    secret_store(&db).write(SecretKind::Database, LOCAL, "example-new-password").unwrap();

    // Everything that was there is still there, unchanged, next to the new rows.
    let after = connection::list_connections().unwrap();
    assert_eq!(after.len(), all.len());
    assert_eq!(after.iter().find(|r| r.id == SHOP).unwrap().name, renamed.name);
    for before in all.iter().filter(|r| r.id != SHOP && r.id != UNKNOWN_TYPE) {
        assert_eq!(after.iter().find(|r| r.id == before.id), Some(before), "{version}: {} unchanged", before.name);
    }
    assert!(after.iter().find(|r| r.id == UNKNOWN_TYPE).unwrap().is_pinned);
    let pinned_before = pinned_nodes::list_all(&db).unwrap();
    assert!(pinned_before.iter().any(|(c, n)| c == ORDERS && n == r#"["database","orders"]"#));
    assert_eq!(pinned_nodes::list(&db, SHOP).unwrap(), [PINS[0].1.to_owned(), PINS[1].1.to_owned()]);
    for (kind, account, value) in secrets_of(version) {
        assert_eq!(secret_store(&db).load(kind, &account).unwrap().as_deref(), Some(value));
    }
    assert_eq!(secret_store(&db).load(SecretKind::Database, LOCAL).unwrap().as_deref(), Some("example-new-password"));
    // Nothing needs the generator's constants any more: the old entries are still found.
    assert!(history::fetch_entries(ORDERS, "orders", "carts", 100).unwrap().len() >= 3);
    assert!(aggregate::list_aggregates(ORDERS, "orders").unwrap().len() >= 2);
    assert_inline_ssh_is_what_it_was(version, &db);
    assert_presets_change_nothing_for_old_connections(version);
    assert_ssh_profile_and_virtual_keys_of_0_1_16(version, &db);
    assert_wallet_password_of_0_1_17(version, &db);
    assert_redis_deployments_of_0_1_19(version, &db);
    assert_sentinel_password_of_0_1_19(version, &db);
    assert_firebird_password_of_0_1_21(version, &db);
    assert_passwords_of_0_1_23(version, &db);
    assert_search_secrets_of_0_1_24(version, &db);
    assert_stream_secrets_of_0_1_25(version, &db);
    assert_dynamodb_secrets_of_0_1_26(version, &db);
}
