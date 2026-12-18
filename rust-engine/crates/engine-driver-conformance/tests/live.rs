//! Runs the suite against the real drivers and dedicated test servers.
//!
//! ```text
//! TABLEX_TEST_PG_URI=postgres://tablex:tablex@127.0.0.1:55432/tablex \
//! TABLEX_TEST_MYSQL_URI=mysql://tablex:tablex@127.0.0.1:53306/tablex \
//! TABLEX_TEST_MARIADB_URI=mariadb://tablex:tablex@127.0.0.1:53307/tablex \
//! TABLEX_TEST_CLICKHOUSE_URI=clickhouse://tablex:tablex@127.0.0.1:58123/tablex \
//! TABLEX_TEST_MSSQL_URI='sqlserver://sa:<password>@127.0.0.1:1433/master?trustServerCertificate=true' \
//! TABLEX_TEST_ORACLE_URI='oracle://system:<password>@127.0.0.1:1521/FREEPDB1' \
//! TABLEX_TEST_DB2_URI='db2://db2inst1:<password>@127.0.0.1:50000/TESTDB' \
//! TABLEX_TEST_FIREBIRD_URI='firebird://SYSDBA:<password>@127.0.0.1:3050//var/lib/firebird/data/test.fdb' \
//! TABLEX_TEST_TRINO_URI='trino://tablex@127.0.0.1:8080/iceberg?query_max_run_time=120s' \
//! TABLEX_TEST_CASSANDRA_URI='cassandra://127.0.0.1:19042' \
//! TABLEX_TEST_ELASTICSEARCH_URI='elasticsearch://elastic:<password>@127.0.0.1:9200?secure=true&ca_cert=/path/http_ca.crt' \
//! TABLEX_TEST_OPENSEARCH_URI='opensearch://admin:<password>@127.0.0.1:9200?secure=true&ca_cert=/path/root-ca.pem' \
//!   cargo test -p engine-driver-conformance --test live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! By default these tests only *print* the report (the failures are the driver
//! workers' worklist); set `TABLEX_CONFORMANCE_STRICT=1` to make a violation
//! fail the test. `TABLEX_CONFORMANCE_ONLY=a,b` limits the scenarios.

use engine_driver_conformance::fixtures::{
    CassandraFixture, ClickHouseFixture, Db2Fixture, ElasticsearchFixture, FirebirdFixture, MssqlFixture, MysqlFixture,
    OpenSearchFixture, OracleFixture, PostgresFixture, SqliteFixture, TrinoFixture,
};
use engine_driver_conformance::{build_release_dylib, run_sql_conformance_report, SqlFixture};
use std::path::Path;

fn run(env_name: &str, crate_dir: &str, lib: &str, features: &[&str], fixture: &dyn SqlFixture) {
    let Ok(uri) = std::env::var(env_name) else {
        eprintln!("skipped: {env_name} is not set");
        return;
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(crate_dir)
        .join("Cargo.toml");
    let dylib = build_release_dylib(&manifest, lib, features).expect("build the driver");
    let report = run_sql_conformance_report(&dylib, &uri, fixture);
    eprintln!("{}", report.summary());
    if std::env::var("TABLEX_CONFORMANCE_STRICT").is_ok() {
        assert!(report.is_ok(), "{}", report.summary());
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_PG_URI (dedicated PostgreSQL server)"]
fn postgresql() {
    run(
        "TABLEX_TEST_PG_URI",
        "dbengine-postgres",
        "dbengine_postgres",
        &["abi-v2"],
        &PostgresFixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (dedicated MySQL server)"]
fn mysql() {
    run(
        "TABLEX_TEST_MYSQL_URI",
        "dbengine-mysql",
        "dbengine_mysql",
        &["abi-v2"],
        &MysqlFixture::MYSQL,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (dedicated MariaDB server)"]
fn mariadb() {
    run(
        "TABLEX_TEST_MARIADB_URI",
        "dbengine-mariadb",
        "dbengine_mariadb",
        &["abi-v2"],
        &MysqlFixture::MARIADB,
    );
}

#[test]
#[ignore = "builds the SQLite driver; needs no server"]
fn sqlite() {
    let dir = tempfile::TempDir::new().unwrap();
    let uri = format!("sqlite://{}", dir.path().join("conformance.db").display());
    std::env::set_var("TABLEX_TEST_SQLITE_URI", uri);
    run(
        "TABLEX_TEST_SQLITE_URI",
        "dbengine-sqlite",
        "dbengine_sqlite",
        &[],
        &SqliteFixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_CLICKHOUSE_URI (dedicated ClickHouse server)"]
fn clickhouse() {
    run(
        "TABLEX_TEST_CLICKHOUSE_URI",
        "dbengine-clickhouse",
        "dbengine_clickhouse",
        &[],
        &ClickHouseFixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (dedicated SQL Server)"]
fn mssql() {
    run(
        "TABLEX_TEST_MSSQL_URI",
        "dbengine-mssql",
        "dbengine_mssql",
        &[],
        &MssqlFixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI (dedicated Oracle server, a user that may create users)"]
fn oracle() {
    run(
        "TABLEX_TEST_ORACLE_URI",
        "dbengine-oracle",
        "dbengine_oracle",
        &[],
        &OracleFixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI (dedicated Db2 server, a user with DBADM)"]
fn db2() {
    run(
        "TABLEX_TEST_DB2_URI",
        "dbengine-db2",
        "dbengine_db2",
        &[],
        &Db2Fixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (dedicated Firebird database: every user object in it is dropped)"]
fn firebird() {
    run(
        "TABLEX_TEST_FIREBIRD_URI",
        "dbengine-firebird",
        "dbengine_firebird",
        &[],
        &FirebirdFixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_TRINO_URI (a dedicated Trino server with a catalog whose connector changes rows, e.g. Iceberg)"]
fn trino() {
    run(
        "TABLEX_TEST_TRINO_URI",
        "dbengine-trino",
        "dbengine_trino",
        &[],
        &TrinoFixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_CASSANDRA_URI (a dedicated Cassandra or ScyllaDB node, no authentication needed: the suite creates and drops keyspaces)"]
fn cassandra() {
    run(
        "TABLEX_TEST_CASSANDRA_URI",
        "dbengine-cassandra",
        "dbengine_cassandra",
        &[],
        &CassandraFixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_ELASTICSEARCH_URI (a dedicated Elasticsearch cluster)"]
fn elasticsearch() {
    run(
        "TABLEX_TEST_ELASTICSEARCH_URI",
        "dbengine-elasticsearch",
        "dbengine_elasticsearch",
        &[],
        &ElasticsearchFixture,
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_OPENSEARCH_URI (a dedicated OpenSearch cluster)"]
fn opensearch() {
    run(
        "TABLEX_TEST_OPENSEARCH_URI",
        "dbengine-elasticsearch",
        "dbengine_elasticsearch",
        &[],
        &OpenSearchFixture,
    );
}
