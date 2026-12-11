//! `list_processes`, `kill_process` and `server_stats` against real servers, through the real
//! drivers. Ignored by default and gated on the environment (a server of your own, never a shared
//! one: each test starts a statement that sleeps for a minute, and kills it):
//!
//! ```text
//! TABLEX_TEST_PG_URI=postgres://user:password@127.0.0.1:5432/db
//! TABLEX_TEST_MYSQL_URI=mysql://root:password@127.0.0.1:3306/db     (MARIADB: mariadb://)
//! TABLEX_TEST_CLICKHOUSE_URI=clickhouse://user:password@127.0.0.1:8123/db
//! TABLEX_TEST_MSSQL_URI='sqlserver://sa:password@127.0.0.1:1433/master?trustServerCertificate=true'
//! TABLEX_TEST_ORACLE_URI=oracle://system:password@127.0.0.1:1521/FREEPDB1
//! TABLEX_TEST_MONGO_URI=mongodb://127.0.0.1:27017
//! TABLEX_TEST_REDIS_URI=redis://127.0.0.1:6379      TABLEX_TEST_VALKEY_URI=redis://127.0.0.1:6380
//! TABLEX_TEST_REDIS_CLUSTER_URI='redis://127.0.0.1:7000?mode=cluster&nodes=127.0.0.1:7001,127.0.0.1:7002'
//! TABLEX_TEST_REDIS_SENTINEL_URI='redis://127.0.0.1:27000?mode=sentinel&master=mymaster&nodes=127.0.0.1:27001,127.0.0.1:27002'
//! TABLEX_TEST_DB2_URI=db2://user:password@127.0.0.1:50000/DB   (read-only: nothing is killed)
//! TABLEX_TEST_FIREBIRD_URI=firebird://SYSDBA:password@127.0.0.1:3050//var/lib/firebird/data/test.fdb
//! cargo nextest run -p engine-agent --test live_server --run-ignored all --test-threads 1
//! ```
//!
//! For each server: a second session runs a statement that carries a marker and sleeps; the list
//! must show it (and the session the tools run on, marked `own`), a cancel or a terminate through
//! `kill_process` must end it, the tools' own session must never be killable, and `server_stats`
//! must answer the numbers of the engine.

mod common;

use common::{load_driver, DriverProvider};
use engine_agent::ports::RunRequest;
use engine_agent::schema::{spec, validate};
use engine_agent::testing::{connection, FakeCatalog, ScriptedApprover};
use engine_agent::{
    AgentAccess, ApprovalDecision, CancelToken, ConnectionKind, Language, Limits, Session, SessionProvider,
    ToolLayer, ToolName, ToolOutcome,
};
use serde_json::{json, Value};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ID: &str = "live";
/// Written in the statement the second session runs, so that the list can be searched for it.
const MARKER: &str = "tx_live_marker_7f3a";

/// What the second session runs.
enum Victim {
    Sql(String),
    /// A `find` with a `$where` that sleeps, in the database `tx_live_mcp` (dropped afterwards).
    Mongo,
    /// An idle client: it pings until the server closes its connection.
    Redis,
}

struct Live {
    layer: ToolLayer,
    provider: Arc<DriverProvider>,
    kind: ConnectionKind,
}

fn code(outcome: &ToolOutcome) -> &str {
    outcome.code().unwrap_or("ok")
}

impl Live {
    fn new(kind: ConnectionKind, package: &'static str, features: &'static str, uri: &str, decision: ApprovalDecision) -> Self {
        let provider = DriverProvider::new(load_driver(package, features), &[(ID, uri)]);
        let catalog = FakeCatalog::new(vec![connection(ID, kind, Some(AgentAccess::ReadWrite))]);
        let approver = ScriptedApprover::new(decision, true);
        let layer = ToolLayer::new(catalog, provider.clone(), "live-test")
            .with_server_tools()
            .with_approver(approver);
        let opened = layer.call("open_session", json!({"connection_id": ID}));
        assert_eq!(code(&opened), "ok", "{opened:?}");
        Self { layer, provider, kind }
    }

    fn call(&self, tool: &str, args: Value) -> ToolOutcome {
        let outcome = self.layer.call(tool, args);
        if let (ToolOutcome::Success(value), Some(tool)) = (&outcome, ToolName::parse(tool)) {
            validate(&spec(tool).output_schema, value)
                .unwrap_or_else(|error| panic!("{tool:?} output breaks its schema: {error}\n{value}"));
        }
        outcome
    }

    fn ok(&self, tool: &str, args: Value) -> Value {
        match self.call(tool, args) {
            ToolOutcome::Success(value) => value,
            ToolOutcome::Failure(error) => panic!("{tool} failed: {error:?}"),
        }
    }

    fn processes(&self) -> Vec<Value> {
        let listed = self.ok("list_processes", json!({"connection_id": ID, "limit": 500}));
        listed["processes"].as_array().expect("processes").clone()
    }

    /// Starts `victim` on a session of its own; the result of its statement arrives on the channel.
    fn start(&self, victim: &Victim) -> mpsc::Receiver<Result<String, String>> {
        let session: Arc<dyn Session> = self.provider.open(&connection(ID, self.kind, None)).expect("second session");
        let (sender, receiver) = mpsc::channel();
        let (language, text) = match victim {
            Victim::Sql(text) => (Language::Sql, text.clone()),
            Victim::Mongo => (Language::Mongo, String::new()),
            Victim::Redis => (Language::Redis, "PING".to_owned()),
        };
        let is_mongo = matches!(victim, Victim::Mongo);
        let is_redis = matches!(victim, Victim::Redis);
        std::thread::spawn(move || {
            let limits = Limits::default();
            let cancel = CancelToken::new();
            let ping = || {
                session.run(
                    &RunRequest { language, text: "PING", database: None, limits: &limits, row_limit: 10, confirmed: true, read_only: false },
                    &cancel,
                )
            };
            let outcome = if is_redis {
                // Idle but alive until the server ends it.
                let mut ended = ping().map(|_| String::new());
                let started = Instant::now();
                while ended.is_ok() && started.elapsed() < Duration::from_secs(60) {
                    std::thread::sleep(Duration::from_millis(200));
                    ended = ping().map(|_| String::new());
                }
                ended.map(|_| "still alive after 60 s".to_owned())
            } else if is_mongo {
                let _ = session.mongo_write(
                    "tx_live_mcp",
                    &json!({"insert": "c", "documents": [{"a": 1}]}),
                    Duration::from_secs(30),
                    &cancel,
                );
                let command = json!({
                    "find": "c",
                    "filter": {"$where": format!("sleep(60000) /* {MARKER} */ || true")},
                });
                session
                    .mongo_command("tx_live_mcp", &command, Duration::from_secs(120), &cancel)
                    .map(|reply| reply.to_string())
            } else {
                session
                    .run(
                        &RunRequest {
                            language,
                            text: &text,
                            database: None,
                            limits: &limits,
                            row_limit: 10,
                            confirmed: true,
                            read_only: false,
                        },
                        &cancel,
                    )
                    .map(|result| format!("{:?}", result.rows))
            };
            let _ = sender.send(outcome.map_err(|error| error.to_string()));
            session.disconnect();
        });
        receiver
    }

    /// The listed session that runs the victim (not the tools' own), waiting for it to start.
    fn find_victim(&self, victim: &Victim) -> Value {
        let started = Instant::now();
        loop {
            let found = self.processes().into_iter().find(|process| {
                process["own"] != json!(true)
                    && match victim {
                        // An idle client has no statement: it is the one that pings (clients that other runs left on the
                        // server, a subscription for one, are not it).
                        Victim::Redis => process["query"] == json!("ping"),
                        _ => process["query"].as_str().is_some_and(|text| text.contains(MARKER)),
                    }
            });
            if let Some(found) = found {
                return found;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "the second session never showed in the list: {:#?}", self.processes());
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

/// The victim's statement ended within `secs`.
fn ends(receiver: &mpsc::Receiver<Result<String, String>>, secs: u64, what: &str) -> Result<String, String> {
    receiver.recv_timeout(Duration::from_secs(secs)).unwrap_or_else(|_| panic!("{what}: the statement is still running"))
}

/// The whole story of one server: list, own session, kill by each mode the engine has, stats.
fn exercise(live: &Live, victim: &Victim, modes: &[&str], stat: &str) {
    // The list shows the tools' own session, marked.
    let all = live.processes();
    let own: Vec<&Value> = all.iter().filter(|process| process["own"] == json!(true)).collect();
    assert_eq!(own.len(), 1, "exactly one own session: {all:#?}");
    let own_id = own[0]["id"].as_str().unwrap().to_owned();

    for mode in modes {
        let receiver = live.start(victim);
        let found = live.find_victim(victim);
        let id = found["id"].as_str().unwrap().to_owned();
        assert_ne!(id, own_id);
        eprintln!("{:?} {mode}: victim {id} state={} seconds={} wait={}", live.kind, found["state"], found["seconds"], found["wait"]);

        // Never the tools' own session, whatever the mode. (The own entry of MongoDB and ClickHouse
        // is the listing statement itself: it is over when the list returns, and every statement has
        // an id of its own, so there is no session whose id could be taken.)
        if !matches!(live.kind, ConnectionKind::MongoDb | ConnectionKind::ClickHouse) {
            let refused = live.call("kill_process", json!({"connection_id": ID, "id": own_id, "mode": mode}));
            assert_eq!(code(&refused), "agent.invalid_arguments", "{refused:?}");
        }

        let killed = live.ok("kill_process", json!({"connection_id": ID, "id": id, "mode": mode}));
        assert_eq!(killed["done"], json!(true), "{killed}");
        let outcome = ends(&receiver, 30, &format!("{:?} {mode}", live.kind));
        eprintln!("{:?} {mode}: the statement ended: {}", live.kind, outcome.as_ref().map_or_else(|error| error.chars().take(120).collect::<String>(), |_| "Ok".to_owned()));
        if *mode == "terminate" {
            // The session is gone from the list (Oracle keeps a KILLED one for a while).
            if live.kind != ConnectionKind::Oracle {
                let started = Instant::now();
                loop {
                    if !live.processes().iter().any(|process| process["id"] == json!(id)) {
                        break;
                    }
                    assert!(started.elapsed() < Duration::from_secs(20), "{id} is still listed after terminate");
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        } else {
            // A cancel leaves the session, and not running that statement.
            assert!(
                !live.processes().iter().any(|process| process["id"] == json!(id) && process["state"] == json!("active") && process["query"].as_str().is_some_and(|text| text.contains(MARKER))),
                "{id} still runs the statement after cancel"
            );
        }
    }

    let stats = live.ok("server_stats", json!({"connection_id": ID}));
    let names: Vec<&str> = stats["stats"].as_array().unwrap().iter().map(|item| item["name"].as_str().unwrap()).collect();
    eprintln!("{:?} stats: {names:?}", live.kind);
    assert!(names.contains(&stat), "{stat} not in {names:?}");
    assert!(stats["sampled_at"].as_u64().unwrap() > 1_700_000_000);
}

fn uri(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn sql_case(kind: ConnectionKind, package: &'static str, features: &'static str, env: &str, sleep: String, modes: &[&str], stat: &str) {
    let Some(uri) = uri(env) else { return };
    let live = Live::new(kind, package, features, &uri, ApprovalDecision::Approve);
    exercise(&live, &Victim::Sql(sleep), modes, stat);
}

#[test]
#[ignore = "needs TABLEX_TEST_PG_URI"]
fn postgresql_processes_and_stats() {
    sql_case(
        ConnectionKind::PostgreSql,
        "dbengine-postgres",
        "abi-v2",
        "TABLEX_TEST_PG_URI",
        format!("SELECT pg_sleep(60), '{MARKER}'"),
        &["cancel", "terminate"],
        "sessions_active",
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI"]
fn mysql_processes_and_stats() {
    sql_case(
        ConnectionKind::MySql,
        "dbengine-mysql",
        "abi-v2",
        "TABLEX_TEST_MYSQL_URI",
        format!("SELECT SLEEP(60), '{MARKER}'"),
        &["cancel", "terminate"],
        "queries_total",
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI"]
fn mariadb_processes_and_stats() {
    sql_case(
        ConnectionKind::MariaDb,
        "dbengine-mariadb",
        "abi-v2",
        "TABLEX_TEST_MARIADB_URI",
        format!("SELECT SLEEP(60), '{MARKER}'"),
        &["cancel", "terminate"],
        "queries_total",
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_CLICKHOUSE_URI"]
fn clickhouse_processes_and_stats() {
    sql_case(
        ConnectionKind::ClickHouse,
        "dbengine-clickhouse",
        "",
        "TABLEX_TEST_CLICKHOUSE_URI",
        format!("SELECT sleepEachRow(1), '{MARKER}' FROM numbers(60) SETTINGS max_block_size = 1"),
        &["cancel"],
        "queries_running",
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI"]
fn sql_server_processes_and_stats() {
    sql_case(
        ConnectionKind::Mssql,
        "dbengine-mssql",
        "",
        "TABLEX_TEST_MSSQL_URI",
        format!("WAITFOR DELAY '00:01:00'; SELECT '{MARKER}'"),
        &["terminate"],
        "user_connections",
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn oracle_processes_and_stats() {
    sql_case(
        ConnectionKind::Oracle,
        "dbengine-oracle",
        "",
        "TABLEX_TEST_ORACLE_URI",
        format!("BEGIN /* {MARKER} */ DBMS_SESSION.SLEEP(60); END;"),
        &["cancel", "terminate"],
        "commits_total",
    );
}

fn mongo_or_redis(kind: ConnectionKind, package: &'static str, env: &str, victim: Victim, modes: &[&str], stat: &str) {
    let Some(uri) = uri(env) else { return };
    let live = Live::new(kind, package, "abi-v2", &uri, ApprovalDecision::Approve);
    exercise(&live, &victim, modes, stat);
}

#[test]
#[ignore = "needs TABLEX_TEST_MONGO_URI"]
fn mongodb_operations_and_stats() {
    let Some(uri) = uri("TABLEX_TEST_MONGO_URI") else { return };
    let live = Live::new(ConnectionKind::MongoDb, "dbengine-mongo", "abi-v2", &uri, ApprovalDecision::Approve);
    exercise(&live, &Victim::Mongo, &["cancel"], "connections_current");
    let session = live.provider.open(&connection(ID, ConnectionKind::MongoDb, None)).unwrap();
    let _ = session.mongo_write("tx_live_mcp", &json!({"dropDatabase": 1}), Duration::from_secs(30), &CancelToken::new());
}

#[test]
#[ignore = "needs TABLEX_TEST_REDIS_URI"]
fn redis_clients_and_stats() {
    mongo_or_redis(ConnectionKind::Redis, "dbengine-redis", "TABLEX_TEST_REDIS_URI", Victim::Redis, &["terminate"], "commands_total");
}

/// A Redis Sentinel connection is the master: its clients are listed, one is ended by id, and the numbers are the master's. (The
/// victim's own session is not asked to end: a Sentinel connection whose connection was closed reconnects for a read, so its
/// `PING` loop goes on, on a new client.)
#[test]
#[ignore = "needs TABLEX_TEST_REDIS_SENTINEL_URI"]
fn redis_sentinel_clients_and_stats() {
    let Some(uri) = uri("TABLEX_TEST_REDIS_SENTINEL_URI") else { return };
    let live = Live::new(ConnectionKind::Redis, "dbengine-redis", "abi-v2", &uri, ApprovalDecision::Approve);
    let all = live.processes();
    let own: Vec<&Value> = all.iter().filter(|process| process["own"] == json!(true)).collect();
    assert_eq!(own.len(), 1, "exactly one own session: {all:#?}");
    assert!(all.iter().all(|process| !process["id"].as_str().unwrap().contains('@')), "a master's ids carry no node: {all:#?}");
    let own_id = own[0]["id"].as_str().unwrap().to_owned();
    let refused = live.call("kill_process", json!({"connection_id": ID, "id": own_id, "mode": "terminate"}));
    assert_eq!(code(&refused), "agent.invalid_arguments", "{refused:?}");

    let session: Arc<dyn Session> = live.provider.open(&connection(ID, ConnectionKind::Redis, None)).expect("second session");
    let limits = Limits::default();
    let ping = RunRequest { language: Language::Redis, text: "PING", database: None, limits: &limits, row_limit: 10, confirmed: true, read_only: false };
    session.run(&ping, &CancelToken::new()).expect("PING");
    let victim = live.find_victim(&Victim::Redis);
    let id = victim["id"].as_str().unwrap().to_owned();
    let killed = live.ok("kill_process", json!({"connection_id": ID, "id": id, "mode": "terminate"}));
    assert_eq!(killed["done"], json!(true), "{killed}");
    let started = Instant::now();
    while live.processes().iter().any(|process| process["id"] == json!(id)) {
        assert!(started.elapsed() < Duration::from_secs(20), "{id} is still listed after terminate");
        std::thread::sleep(Duration::from_millis(300));
    }
    // The ended session reaches the master again by itself.
    session.run(&ping, &CancelToken::new()).expect("PING after the connection was ended");
    session.disconnect();

    let stats = live.ok("server_stats", json!({"connection_id": ID}));
    let names: Vec<&str> = stats["stats"].as_array().unwrap().iter().map(|item| item["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"commands_total"), "{names:?}");
}

/// A cluster: every node lists its own clients (an id is `number@host:port`), a client is ended on its node, the numbers are the
/// masters' added up, and a key's command is routed by the key.
#[test]
#[ignore = "needs TABLEX_TEST_REDIS_CLUSTER_URI"]
fn redis_cluster_clients_stats_and_commands() {
    let Some(uri) = uri("TABLEX_TEST_REDIS_CLUSTER_URI") else { return };
    let live = Live::new(ConnectionKind::Redis, "dbengine-redis", "abi-v2", &uri, ApprovalDecision::Approve);
    let redis = |command: &str| json!({"connection_id": ID, "command": command});

    // Commands go to the node of the key; keys of several slots are the server's CROSSSLOT.
    let set = live.ok("execute_redis_command", redis("SET tablexagent:cluster:a 1"));
    assert!(set.to_string().contains("OK") || set["affected_rows"].is_number() || set["rows"].is_array(), "{set}");
    let get = live.ok("execute_redis_command", redis("GET tablexagent:cluster:a"));
    assert!(get["rows"].to_string().contains('1'), "{get}");
    let crossed = live.call("execute_redis_command", redis("MGET tablexagent:cluster:a tablexagent:cluster:b tablexagent:cluster:c tablexagent:cluster:d"));
    assert!(format!("{crossed:?}").to_ascii_uppercase().contains("CROSSSLOT"), "{crossed:?}");
    let _ = live.call("execute_redis_command", redis("DEL tablexagent:cluster:a"));

    // The list: clients of every node, each id naming its node, this call's own connections marked.
    let all = live.processes();
    let node_of = |process: &Value| process["id"].as_str().unwrap().split_once('@').map(|(_, node)| node.to_owned());
    let nodes: std::collections::HashSet<String> = all.iter().filter_map(node_of).collect();
    assert!(all.iter().all(|process| node_of(process).is_some()), "{all:#?}");
    assert!(nodes.len() >= 3, "a client of each master: {nodes:?}");
    assert!(all.iter().any(|process| process["own"] == json!(true)), "{all:#?}");

    // Ending a client: on its node, by `number@host:port`; never one of this call's own connections.
    let own = all.iter().find(|process| process["own"] == json!(true)).unwrap()["id"].as_str().unwrap().to_owned();
    let refused = live.call("kill_process", json!({"connection_id": ID, "id": own, "mode": "terminate"}));
    assert_eq!(code(&refused), "agent.invalid_arguments", "{refused:?}");
    let session: Arc<dyn Session> = live.provider.open(&connection(ID, ConnectionKind::Redis, None)).expect("second session");
    let limits = Limits::default();
    let ping = RunRequest { language: Language::Redis, text: "PING", database: None, limits: &limits, row_limit: 10, confirmed: true, read_only: false };
    session.run(&ping, &CancelToken::new()).expect("PING");
    let victim = live
        .processes()
        .into_iter()
        .find(|process| process["own"] != json!(true) && process["query"] == json!("ping"))
        .expect("the second session is listed");
    let id = victim["id"].as_str().unwrap().to_owned();
    let killed = live.ok("kill_process", json!({"connection_id": ID, "id": id, "mode": "terminate"}));
    assert_eq!(killed["done"], json!(true), "{killed}");
    let started = Instant::now();
    while live.processes().iter().any(|process| process["id"] == json!(id)) {
        assert!(started.elapsed() < Duration::from_secs(20), "{id} is still listed after terminate");
        std::thread::sleep(Duration::from_millis(300));
    }
    session.disconnect();

    // The numbers of the masters, added up.
    let stats = live.ok("server_stats", json!({"connection_id": ID}));
    let names: Vec<&str> = stats["stats"].as_array().unwrap().iter().map(|item| item["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"commands_total") && names.contains(&"keys"), "{names:?}");
    assert!(stats["note"].as_str().is_some_and(|note| note.contains("cluster")), "{stats}");
}

#[test]
#[ignore = "needs TABLEX_TEST_VALKEY_URI"]
fn valkey_clients_and_stats() {
    mongo_or_redis(ConnectionKind::Redis, "dbengine-redis", "TABLEX_TEST_VALKEY_URI", Victim::Redis, &["terminate"], "commands_total");
}

/// Firebird 3, 4 and 5: the list reads `MON$ATTACHMENTS` and `MON$STATEMENTS`. The victim is a block that counts to four billion; a
/// cancel is a `DELETE` from `MON$STATEMENTS` (the attachment stays), a terminate one from `MON$ATTACHMENTS`.
#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn firebird_processes_and_stats() {
    sql_case(
        ConnectionKind::Firebird,
        "dbengine-firebird",
        "",
        "TABLEX_TEST_FIREBIRD_URI",
        format!("EXECUTE BLOCK AS DECLARE I BIGINT = 0; BEGIN /* {MARKER} */ WHILE (I < 4000000000) DO I = I + 1; END"),
        &["cancel", "terminate"],
        "sessions_active",
    );
}

/// Db2: reads only. The list must show the tools' own session; `server_stats` says why not; a
/// kill of the own session is refused before anything is sent. Nothing is killed on the server.
#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn db2_processes_read_only() {
    let Some(uri) = uri("TABLEX_TEST_DB2_URI") else { return };
    // A "no" to every question: nothing could be killed even by a mistake.
    let live = Live::new(ConnectionKind::Db2, "dbengine-db2", "", &uri, ApprovalDecision::Deny { reason: None });
    let all = live.processes();
    let own: Vec<&Value> = all.iter().filter(|process| process["own"] == json!(true)).collect();
    eprintln!("Db2: {} sessions listed, {} own", all.len(), own.len());
    assert_eq!(own.len(), 1, "{all:#?}");
    let own_id = own[0]["id"].as_str().unwrap().to_owned();
    let refused = live.call("kill_process", json!({"connection_id": ID, "id": own_id}));
    assert_eq!(code(&refused), "agent.invalid_arguments", "{refused:?}");
    let stats = live.ok("server_stats", json!({"connection_id": ID}));
    let names: Vec<&str> = stats["stats"].as_array().unwrap().iter().map(|item| item["name"].as_str().unwrap()).collect();
    eprintln!("Db2 stats: {names:?}");
    for wanted in ["sessions_connected", "commits_total", "rows_read_total", "buffer_pool_hit_percent", "log_used_bytes"] {
        assert!(names.contains(&wanted), "{wanted} in {names:?}");
    }
    // What `db2_ends_sessions_we_opened_ourselves` created is gone.
    let left = live.call("get_ddl", json!({"connection_id": ID, "name": "TX_LIVE_MCP_LOCK", "schema": "DB2INST1"}));
    assert_eq!(code(&left), "describe.not_found", "{left:?}");
}

/// Db2 sessions of our own: one is idle (listed, resting), one runs a statement (listed with its text and
/// seconds), one waits for a lock another holds (listed with who holds it); `kill_process` ends the one
/// that runs and the one that holds the lock, by the handle each told us itself. Nothing else on the server
/// is touched, and the table the lock is on is dropped afterwards.
#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn db2_ends_sessions_we_opened_ourselves() {
    let Some(uri) = uri("TABLEX_TEST_DB2_URI") else { return };
    let live = Live::new(ConnectionKind::Db2, "dbengine-db2", "", &uri, ApprovalDecision::Approve);
    let run = |session: &Arc<dyn Session>, text: &str| {
        let limits = Limits::default();
        session.run(
            &RunRequest { language: Language::Sql, text, database: None, limits: &limits, row_limit: 10, confirmed: true, read_only: false },
            &CancelToken::new(),
        )
    };
    let open = || -> Arc<dyn Session> { live.provider.open(&connection(ID, ConnectionKind::Db2, None)).expect("a session of our own") };
    let handle = |session: &Arc<dyn Session>| run(session, "SELECT VARCHAR(MON_GET_APPLICATION_HANDLE()) FROM SYSIBM.SYSDUMMY1").unwrap().rows[0][0].trim().to_owned();
    struct DropTable(Arc<dyn Session>);
    impl Drop for DropTable {
        fn drop(&mut self) {
            let limits = Limits::default();
            let _ = self.0.run(
                &RunRequest { language: Language::Sql, text: "DROP TABLE TX_LIVE_MCP_LOCK", database: None, limits: &limits, row_limit: 1, confirmed: true, read_only: false },
                &CancelToken::new(),
            );
        }
    }
    let admin = open();
    let _ = run(&admin, "DROP TABLE TX_LIVE_MCP_LOCK");
    run(&admin, "CREATE TABLE TX_LIVE_MCP_LOCK (ID INT)").expect("a table of our own");
    let _cleanup = DropTable(Arc::clone(&admin));
    run(&admin, "INSERT INTO TX_LIVE_MCP_LOCK VALUES (1)").unwrap();
    let find = |id: &str| live.processes().into_iter().find(|process| process["id"] == json!(id));

    // An idle session: listed, resting, not ours.
    let idle = open();
    let idle_handle = handle(&idle);
    let found = find(&idle_handle).expect("the idle session is listed");
    eprintln!("Db2 idle: {found}");
    assert_eq!(found["own"], false);
    assert!(found.get("seconds").is_none() && found.get("query").is_none(), "{found}");

    // A session that runs a statement.
    let runner = open();
    let runner_handle = handle(&runner);
    let (sender, runs) = mpsc::channel();
    let thread_session = Arc::clone(&runner);
    std::thread::spawn(move || {
        let limits = Limits::default();
        let outcome = thread_session.run(
            &RunRequest {
                language: Language::Sql,
                text: "WITH t(n) AS (VALUES 1 UNION ALL SELECT n + 1 FROM t WHERE n < 2000000000) SELECT COUNT(*), 'tx_live_marker_7f3a' FROM t",
                database: None,
                limits: &limits,
                row_limit: 10,
                confirmed: true,
                read_only: false,
            },
            &CancelToken::new(),
        );
        let _ = sender.send(outcome.map(|_| String::new()).map_err(|error| error.to_string()));
    });
    let started = Instant::now();
    let running = loop {
        if let Some(found) = find(&runner_handle).filter(|found| found["query"].as_str().is_some_and(|text| text.contains(MARKER))) {
            break found;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "the running session never showed its statement");
        std::thread::sleep(Duration::from_millis(500));
    };
    eprintln!("Db2 running: {running}");
    assert!(running["seconds"].is_number() && running["own"] == false, "{running}");
    let killed = live.ok("kill_process", json!({"connection_id": ID, "id": runner_handle, "mode": "terminate"}));
    assert_eq!(killed["done"], true, "{killed}");
    eprintln!("Db2 statement ended: {:?}", ends(&runs, 60, "Db2 running statement"));
    // Db2 cannot stop only a statement.
    let cancel = live.call("kill_process", json!({"connection_id": ID, "id": idle_handle, "mode": "cancel"}));
    assert_eq!(code(&cancel), "agent.invalid_arguments", "{cancel:?}");

    // A session that holds a lock (a transaction with an uncommitted update) and one that waits for it.
    let holder = open();
    let holder_handle = handle(&holder);
    holder.control(engine_agent::TxControl::Begin, &CancelToken::new()).expect("a transaction");
    run(&holder, "UPDATE TX_LIVE_MCP_LOCK SET ID = 2").expect("the holder's update");
    let waiter = open();
    let waiter_handle = handle(&waiter);
    let (sender, waits) = mpsc::channel();
    let thread_session = Arc::clone(&waiter);
    std::thread::spawn(move || {
        let limits = Limits::default();
        let outcome = thread_session.run(
            &RunRequest { language: Language::Sql, text: "UPDATE TX_LIVE_MCP_LOCK SET ID = 3", database: None, limits: &limits, row_limit: 10, confirmed: true, read_only: false },
            &CancelToken::new(),
        );
        let _ = sender.send(outcome.map(|_| String::new()).map_err(|error| error.to_string()));
    });
    let started = Instant::now();
    let waiting = loop {
        if let Some(found) = find(&waiter_handle).filter(|found| found["wait"].is_string()) {
            break found;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "the waiting session never showed what it waits for");
        std::thread::sleep(Duration::from_millis(500));
    };
    eprintln!("Db2 waiting: {waiting}");
    assert_eq!(waiting["wait"], format!("lock held by session {holder_handle}"));
    // Ending the holder rolls it back and lets the waiter through.
    let killed = live.ok("kill_process", json!({"connection_id": ID, "id": holder_handle, "mode": "terminate"}));
    assert_eq!(killed["done"], true, "{killed}");
    eprintln!("Db2 waiter after the holder was ended: {:?}", ends(&waits, 60, "Db2 waiting statement"));
    // Our own session is never the one that goes, and the idle one is still there.
    assert!(find(&idle_handle).is_some());
    let own = live.processes().into_iter().find(|process| process["own"] == json!(true)).expect("our own session");
    let refused = live.call("kill_process", json!({"connection_id": ID, "id": own["id"]}));
    assert_eq!(code(&refused), "agent.invalid_arguments", "{refused:?}");
    for session in [&idle, &waiter, &holder, &runner] {
        session.disconnect();
    }
}

// ---- replication numbers of `server_stats` --------------------------------------------------------------------------------------
//
// One side of a replicated setup of containers per test (`TABLEX_TEST_REPL_*`, the URIs the app's dashboard tests use): the snapshot must
// carry the `replication_*` numbers the side has, and nothing in it may need approval (every statement is a read).

fn replication_case(kind: ConnectionKind, package: &'static str, features: &'static str, env: &str, expect: &[(&str, f64)]) {
    let Some(uri) = uri(env) else { return };
    let live = Live::new(kind, package, features, &uri, ApprovalDecision::Approve);
    let stats = live.ok("server_stats", json!({"connection_id": ID}));
    let items = stats["stats"].as_array().unwrap();
    let get = |name: &str| items.iter().find(|item| item["name"] == name).and_then(|item| item["value"].as_f64());
    let shown: Vec<(&str, Option<f64>)> = items.iter().filter(|item| item["name"].as_str().is_some_and(|name| name.starts_with("replication_"))).map(|item| (item["name"].as_str().unwrap(), item["value"].as_f64())).collect();
    eprintln!("{env}: {shown:?} note: {:?}", stats["note"]);
    for (name, value) in expect {
        assert_eq!(get(name), Some(*value), "{name} in {shown:?}");
    }
    assert!(!stats["note"].as_str().is_some_and(|note| note.contains("replication:")), "nothing could not be read: {}", stats["note"]);
}

#[test]
#[ignore = "needs TABLEX_TEST_REPL_PG_PRIMARY_URI"]
fn replication_postgres_primary() {
    replication_case(ConnectionKind::PostgreSql, "dbengine-postgres", "abi-v2", "TABLEX_TEST_REPL_PG_PRIMARY_URI", &[("replication_is_standby", 0.0), ("replication_standbys_connected", 1.0)]);
}

#[test]
#[ignore = "needs TABLEX_TEST_REPL_PG_STANDBY_URI"]
fn replication_postgres_standby() {
    replication_case(ConnectionKind::PostgreSql, "dbengine-postgres", "abi-v2", "TABLEX_TEST_REPL_PG_STANDBY_URI", &[("replication_is_standby", 1.0), ("replication_replay_delay_seconds", 0.0)]);
}

#[test]
#[ignore = "needs TABLEX_TEST_REPL_MYSQL_REPLICA_URI"]
fn replication_mysql_replica() {
    replication_case(ConnectionKind::MySql, "dbengine-mysql", "abi-v2", "TABLEX_TEST_REPL_MYSQL_REPLICA_URI", &[("replication_channels", 1.0), ("replication_threads_stopped", 0.0), ("replication_lag_seconds", 0.0)]);
}

#[test]
#[ignore = "needs TABLEX_TEST_REPL_MYSQL_SOURCE_URI"]
fn replication_mysql_source() {
    replication_case(ConnectionKind::MySql, "dbengine-mysql", "abi-v2", "TABLEX_TEST_REPL_MYSQL_SOURCE_URI", &[("replication_channels", 0.0), ("replication_replicas_connected", 1.0)]);
}

#[test]
#[ignore = "needs TABLEX_TEST_REPL_MARIADB_REPLICA_URI"]
fn replication_mariadb_replica() {
    replication_case(ConnectionKind::MariaDb, "dbengine-mariadb", "abi-v2", "TABLEX_TEST_REPL_MARIADB_REPLICA_URI", &[("replication_channels", 1.0), ("replication_threads_stopped", 0.0), ("replication_lag_seconds", 0.0)]);
}

#[test]
#[ignore = "needs TABLEX_TEST_REPL_MARIADB_SOURCE_URI"]
fn replication_mariadb_source() {
    replication_case(ConnectionKind::MariaDb, "dbengine-mariadb", "abi-v2", "TABLEX_TEST_REPL_MARIADB_SOURCE_URI", &[("replication_channels", 0.0), ("replication_replicas_connected", 1.0)]);
}

#[test]
#[ignore = "needs TABLEX_TEST_REPL_REDIS_MASTER_URI"]
fn replication_redis_master() {
    replication_case(ConnectionKind::Redis, "dbengine-redis", "abi-v2", "TABLEX_TEST_REPL_REDIS_MASTER_URI", &[("replication_is_replica", 0.0), ("replication_replicas_connected", 1.0)]);
}

#[test]
#[ignore = "needs TABLEX_TEST_REPL_REDIS_REPLICA_URI"]
fn replication_redis_replica() {
    replication_case(ConnectionKind::Redis, "dbengine-redis", "abi-v2", "TABLEX_TEST_REPL_REDIS_REPLICA_URI", &[("replication_is_replica", 1.0), ("replication_link_up", 1.0)]);
}

#[test]
#[ignore = "needs TABLEX_TEST_REPL_MONGO_URI"]
fn replication_mongodb_replica_set() {
    replication_case(ConnectionKind::MongoDb, "dbengine-mongo", "abi-v2", "TABLEX_TEST_REPL_MONGO_URI", &[("replication_members", 3.0), ("replication_members_down", 0.0), ("replication_has_primary", 1.0)]);
}
