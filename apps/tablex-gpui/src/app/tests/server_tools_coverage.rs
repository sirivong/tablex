// Every kind of connection either has each server tool (Server Dashboard, Process List) or is named here with the reason it does not:
// a kind added later does not compile until it is placed, and a kind that gets a tool fails until its entry is taken out.

use crate::app::dashboard::Family;
use crate::app::process_list::ProcessEngine;

#[derive(Debug, Clone, Copy)]
enum Cover {
    Has,
    /// Not yet: somebody is on it. The test fails when the tool arrives, so the entry goes.
    #[allow(dead_code)]
    Pending(&'static str),
    NotApplicable(&'static str),
}

const EVERY_KIND: [ConnectionKind; 18] = [
    ConnectionKind::Postgres,
    ConnectionKind::Mysql,
    ConnectionKind::Mariadb,
    ConnectionKind::Sqlite,
    ConnectionKind::Duckdb,
    ConnectionKind::Mssql,
    ConnectionKind::Oracle,
    ConnectionKind::Db2,
    ConnectionKind::Firebird,
    ConnectionKind::Trino,
    ConnectionKind::Cassandra,
    ConnectionKind::Elasticsearch,
    ConnectionKind::Kafka,
    ConnectionKind::Nats,
    ConnectionKind::Clickhouse,
    ConnectionKind::Mongodb,
    ConnectionKind::Redis,
    ConnectionKind::Dynamodb,
];

fn dashboard_cover(kind: ConnectionKind) -> Cover {
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Clickhouse
        | ConnectionKind::Redis
        | ConnectionKind::Mongodb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird => Cover::Has,
        ConnectionKind::Sqlite | ConnectionKind::Duckdb => Cover::NotApplicable("an embedded file: nothing it could chart moves unless this app writes"),
        ConnectionKind::Trino => Cover::NotApplicable("a coordinator keeps a bounded history of queries and no counter that grows: no rate to chart (the Process List has the queries)"),
        ConnectionKind::Cassandra => Cover::NotApplicable("the counters are JMX and metrics-endpoint values of each node, not a CQL statement a connection can read"),
        ConnectionKind::Nats => Cover::NotApplicable("the counters of a server are on its monitoring endpoint (`/varz`, HTTP), not in a request the protocol makes"),
        ConnectionKind::Elasticsearch => Cover::NotApplicable("the counters of a cluster are nested JSON (`_cluster/stats`, `_nodes/stats`), not rows a chart reads"),
        ConnectionKind::Kafka => Cover::NotApplicable("a broker's counters are JMX metrics, which no request of the protocol reads"),
        ConnectionKind::Dynamodb => Cover::NotApplicable("a table's load is in CloudWatch, another service, not in DynamoDB's API"),
    }
}

fn process_list_cover(kind: ConnectionKind) -> Cover {
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Clickhouse
        | ConnectionKind::Redis
        | ConnectionKind::Mongodb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird
        | ConnectionKind::Trino => Cover::Has,
        ConnectionKind::Sqlite | ConnectionKind::Duckdb => Cover::NotApplicable("runs inside this app: no other session to list or end"),
        ConnectionKind::Cassandra => Cover::NotApplicable("no list of running statements that CQL reads on every version, and no statement that stops one"),
        ConnectionKind::Nats => Cover::NotApplicable("the connections of a server are on its monitoring endpoint (`/connz`, HTTP), not in a request the protocol makes, and a client cannot end another one"),
        ConnectionKind::Elasticsearch => Cover::NotApplicable("the running tasks are nested JSON (`GET _tasks`), not rows of sessions, and a task is stopped by a request of its own"),
        ConnectionKind::Kafka => Cover::NotApplicable("a cluster has no sessions of clients to list or end: the consumer groups are `SHOW GROUPS`"),
        ConnectionKind::Dynamodb => Cover::NotApplicable("a service with no sessions of clients to list or end"),
    }
}

#[test]
fn every_kind_has_a_dashboard_and_a_process_list_or_says_why_not() {
    for kind in EVERY_KIND {
        for (tool, cover, present) in [("Server Dashboard", dashboard_cover(kind), Family::of_kind(kind).is_some()), ("Process List", process_list_cover(kind), ProcessEngine::of(kind).is_some())] {
            match cover {
                Cover::Has => assert!(present, "{kind:?} has no {tool}"),
                Cover::Pending(reason) | Cover::NotApplicable(reason) => {
                    assert!(!reason.is_empty());
                    assert!(!present, "{kind:?} has a {tool} now: take its entry out ({reason})");
                }
            }
        }
    }
    // Each kind is listed once.
    for (at, kind) in EVERY_KIND.iter().enumerate() {
        assert!(!EVERY_KIND[..at].contains(kind), "{kind:?} twice");
    }
}
