//! The database a write is aimed at, for the connection's "Production databases" list (override
//! `agent.production_databases`): a statement or command whose target is in the list is treated as a
//! write to a production connection. **Fails closed**: with a non-empty list, a target that cannot be
//! told counts as production. Reads never come here.
//!
//! A target is the database the call runs in (the call's `database`, the one a pinned session
//! switched to with `USE`, else the connection's own) and every database the text itself names: a
//! qualified name (`db.table`, `db.schema.table`, `CREATE|DROP DATABASE db`) and, for MongoDB, the
//! `{db, coll}` of `$out`, `$merge`, `$lookup` and `$unionWith`. A name that merely looks qualified
//! (`alias.column`) counts too: a false alarm refuses a write, it never lets one through.

use crate::ports::{ConnectionInfo, ConnectionKind, Language};
use engine_driver_kit::sql::{tokens, SqlLexOptions, SqlToken, SqlTokenKind};
use serde_json::Value;

/// The databases a write names, and whether some target could not be told.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Targets {
    pub names: Vec<String>,
    pub unknown: bool,
}

impl Targets {
    /// Whether the write counts as production for `list`: any target in it, or a target nobody can
    /// tell. An empty list marks nothing.
    pub(crate) fn is_production(&self, list: &[String]) -> bool {
        !list.is_empty()
            && (self.unknown
                || self.names.iter().any(|name| {
                    let name = name.trim().to_lowercase();
                    list.iter().any(|listed| listed.trim().to_lowercase() == name)
                }))
    }

    fn add(&mut self, name: Option<String>) {
        match name.filter(|name| !name.is_empty()) {
            Some(name) => self.names.push(name),
            None => self.unknown = true,
        }
    }
}

/// The database a connection's endpoint (`host:port/database`) names.
pub(crate) fn endpoint_database(endpoint: Option<&str>) -> Option<String> {
    let endpoint = endpoint?;
    let path = endpoint.split(['?', '#']).next().unwrap_or(endpoint);
    path.rsplit_once('/')
        .map(|(_, name)| name.to_owned())
        .filter(|name| !name.is_empty())
}

/// Whether a write of `statements` (SQL text, or a Redis command) on `info` is aimed at a database
/// of its "Production databases" list. The database it runs in is `current` (the call's `database`, or
/// the one a pinned session switched to), else the connection's own (its endpoint), else `listed`
/// (the only database the navigator shows).
pub(crate) fn is_production_write(
    info: &ConnectionInfo,
    language: Language,
    lex: Option<&SqlLexOptions>,
    current: Option<String>,
    listed: Option<String>,
    statements: &[&str],
) -> bool {
    if info.production_databases.is_empty() {
        return false;
    }
    let mut targets = Targets::default();
    // The endpoint of an Elasticsearch connection ends in a path prefix, not a database: the cluster is the database.
    let own = if matches!(info.kind, ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Dynamodb) { None } else { endpoint_database(info.endpoint.as_deref()) };
    targets.add(current.or(own).or(listed));
    if language == Language::Sql {
        for statement in statements {
            named_databases(statement, info.kind, lex, &mut targets);
        }
    }
    targets.is_production(&info.production_databases)
}

/// [`Targets`] of a MongoDB write: the database it runs in and the ones its pipeline names.
pub(crate) fn mongo_is_production(info: &ConnectionInfo, database: &str, command: &Value) -> bool {
    if info.production_databases.is_empty() {
        return false;
    }
    let mut targets = Targets::default();
    targets.add(Some(database.to_owned()));
    let mut documents = Vec::new();
    collect_documents(command, &mut documents, &mut targets);
    for named in crate::mongo_shell::pipeline_databases(&documents) {
        targets.add(Some(named));
    }
    targets.is_production(&info.production_databases)
}

fn collect_documents(value: &Value, out: &mut Vec<bson::Document>, targets: &mut Targets) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| collect_documents(item, out, targets)),
        Value::Object(_) => match bson::Bson::try_from(value.clone()) {
            Ok(bson::Bson::Document(document)) => out.push(document),
            _ => targets.unknown = true,
        },
        _ => {}
    }
}

/// How many dotted parts a name needs before its first part is a database: `db.table` on the
/// engines whose schema is the database, `db.schema.table` on the others.
fn parts_for_database(kind: ConnectionKind) -> usize {
    match kind {
        ConnectionKind::MySql
        | ConnectionKind::MariaDb
        | ConnectionKind::ClickHouse
        | ConnectionKind::Sqlite
        | ConnectionKind::Cassandra => 2,
        _ => 3,
    }
}

fn is_dot(sql: &str, token: &SqlToken) -> bool {
    token.kind == SqlTokenKind::Other && &sql[token.range.clone()] == "."
}

/// The identifier a name token spells (`None`: not an identifier, a string for one).
fn identifier(sql: &str, token: &SqlToken) -> Option<String> {
    let text = &sql[token.range.clone()];
    match token.kind {
        SqlTokenKind::Word => Some(text.to_owned()),
        SqlTokenKind::Quoted => {
            let (open, close) = match text.chars().next()? {
                '"' => ('"', '"'),
                '`' => ('`', '`'),
                '[' => ('[', ']'),
                _ => return None,
            };
            let inner = text.strip_prefix(open)?.strip_suffix(close)?;
            Some(inner.replace(&format!("{close}{close}"), &close.to_string()))
        }
        _ => None,
    }
}

/// Adds the databases `sql` names. A text the lexer cannot read to the end names an unknown one.
pub(crate) fn named_databases(sql: &str, kind: ConnectionKind, lex: Option<&SqlLexOptions>, targets: &mut Targets) {
    // A console request names the indices it writes to in its path and its body; a pattern, date math or an unreadable body names
    // an unknown one.
    // A Kafka command names a topic or a group, never a database: the cluster is the one database.
    if kind == ConnectionKind::Kafka {
        return;
    }
    // PartiQL names tables and indexes, never a database: the region of the connection is the one database.
    if kind == ConnectionKind::Dynamodb {
        return;
    }
    if kind == ConnectionKind::Elasticsearch {
        match crate::elasticsearch::Request::parse(sql) {
            Ok(request) if crate::elasticsearch::is_console(sql) => {
                let (names, unknown) = request.targets();
                targets.unknown |= unknown;
                names.into_iter().for_each(|name| targets.add(Some(name)));
            }
            // A SQL write (OpenSearch's `DELETE FROM idx`, off by default) names its index with one part, which is no database:
            // the target is not told.
            _ => targets.unknown = true,
        }
        return;
    }
    let Some(lex) = lex.copied().or_else(|| kind.lex_options()) else {
        targets.unknown = true;
        return;
    };
    let scan = tokens(sql, &lex);
    if scan.unterminated || scan.executable_comment {
        targets.unknown = true;
        return;
    }
    let tokens = &scan.tokens;
    let needed = parts_for_database(kind);
    let mut at = 0;
    while at < tokens.len() {
        // `CREATE|DROP|ALTER DATABASE [IF [NOT] EXISTS] name` (`SCHEMA` where it is the database,
        // `KEYSPACE` on Cassandra).
        if tokens[at].kind == SqlTokenKind::Word {
            let word = sql[tokens[at].range.clone()].to_ascii_uppercase();
            let schema_is_database = needed == 2;
            let keyspace = kind == ConnectionKind::Cassandra && word == "KEYSPACE";
            if word == "DATABASE" || keyspace || (word == "SCHEMA" && schema_is_database) {
                let mut next = at + 1;
                while tokens.get(next).is_some_and(|token| {
                    token.kind == SqlTokenKind::Word
                        && matches!(sql[token.range.clone()].to_ascii_uppercase().as_str(), "IF" | "NOT" | "EXISTS")
                }) {
                    next += 1;
                }
                if let Some(name) = tokens.get(next).and_then(|token| identifier(sql, token)) {
                    targets.add(Some(name));
                }
            }
        }
        let Some(first) = identifier(sql, &tokens[at]) else {
            at += 1;
            continue;
        };
        let mut parts = vec![first];
        let mut end = at + 1;
        while end + 1 < tokens.len() && is_dot(sql, &tokens[end]) {
            match identifier(sql, &tokens[end + 1]) {
                Some(part) => {
                    parts.push(part);
                    end += 2;
                }
                // SQL Server's `db..table`: the schema is left out.
                None if is_dot(sql, &tokens[end + 1]) => {
                    parts.push(String::new());
                    end += 1;
                }
                None => break,
            }
        }
        if parts.len() >= needed {
            targets.add(parts.into_iter().next());
        }
        at = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::connection;
    use serde_json::json;

    fn production(kind: ConnectionKind, current: Option<&str>, sql: &str) -> bool {
        let mut info = connection("c1", kind, None);
        info.production_databases = vec!["Shop".into()];
        info.endpoint = Some("db.internal:5432/app".into());
        is_production_write(&info, Language::Sql, None, current.map(str::to_owned), None, &[sql])
    }

    #[test]
    fn the_current_database_and_the_names_in_the_text_are_the_targets() {
        use ConnectionKind::{MySql, PostgreSql};
        // The call's database, else the connection's own.
        assert!(production(PostgreSql, Some("shop"), "DELETE FROM t WHERE a = 1"));
        assert!(!production(PostgreSql, Some("other"), "DELETE FROM t WHERE a = 1"));
        assert!(!production(PostgreSql, None, "DELETE FROM t WHERE a = 1"), "the endpoint is `app`");
        // Qualified names: MySQL `db.table`, PostgreSQL `db.schema.table` only.
        assert!(production(MySql, Some("other"), "UPDATE shop.orders SET a = 1 WHERE id = 2"));
        assert!(production(MySql, Some("other"), "UPDATE `Shop`.`orders` SET a = 1 WHERE id = 2"));
        assert!(production(PostgreSql, Some("other"), r#"UPDATE "shop".public.orders SET a = 1 WHERE id = 2"#));
        assert!(!production(PostgreSql, Some("other"), "UPDATE shop.orders SET a = 1 WHERE id = 2"), "a schema");
        assert!(production(PostgreSql, Some("other"), "DROP DATABASE IF EXISTS shop"));
        assert!(production(MySql, Some("other"), "DROP SCHEMA shop"));
        // SQL Server: `db.schema.table` and `db..table`; Oracle and Db2 only name a database in a three-part name.
        for kind in [ConnectionKind::Mssql, ConnectionKind::Oracle, ConnectionKind::Db2] {
            assert!(production(kind, Some("other"), "DELETE FROM shop.dbo.orders WHERE id = 1"), "{kind:?}");
            assert!(!production(kind, Some("other"), "DELETE FROM shop.orders WHERE id = 1"), "{kind:?}: a schema");
        }
        assert!(production(ConnectionKind::Mssql, Some("other"), "DELETE FROM shop..orders WHERE id = 1"));
        // A string is not a name.
        assert!(!production(MySql, Some("other"), "UPDATE t SET a = 'shop.orders' WHERE id = 2"));
    }

    #[test]
    fn a_cassandra_keyspace_is_a_target() {
        let cql = |sql: &str| production(ConnectionKind::Cassandra, Some("dev"), sql);
        assert!(cql("INSERT INTO shop.orders (id) VALUES (1)"));
        assert!(cql("INSERT INTO \"Shop\".orders (id) VALUES (1)"));
        assert!(cql("UPDATE shop.orders SET a = 1 WHERE id = 2"));
        assert!(cql("DELETE FROM shop.orders WHERE id = 2"));
        assert!(cql("ALTER KEYSPACE shop WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}"));
        assert!(cql("DROP KEYSPACE shop"));
        assert!(cql("DROP KEYSPACE IF EXISTS shop"));
        assert!(cql("CREATE KEYSPACE IF NOT EXISTS shop WITH replication = {'class': 'SimpleStrategy'}"));
        assert!(cql("TRUNCATE shop.orders"));
        assert!(!cql("INSERT INTO other.orders (id) VALUES (1)"));
        assert!(!cql("DROP KEYSPACE other"));
        assert!(!cql("INSERT INTO orders (id) VALUES ('shop.orders')"), "a string is not a name");
        // KEYSPACE names a database on Cassandra only.
        assert!(!production(ConnectionKind::MySql, Some("other"), "DROP KEYSPACE shop"));
    }

    #[test]
    fn an_elasticsearch_index_is_a_target() {
        let es = |listed: Option<&str>, text: &str| {
            let mut info = connection("c1", ConnectionKind::Elasticsearch, None);
            info.production_databases = vec!["Shop".into()];
            // The endpoint ends in a path prefix, which is no database.
            info.endpoint = Some("es.internal:9200/shop".into());
            is_production_write(&info, Language::Sql, None, None, listed.map(str::to_owned), &[text])
        };
        let cluster = Some("cluster-one");
        assert!(es(cluster, "POST shop/_doc {}"));
        assert!(es(cluster, "PUT Shop/_doc/1 {}"));
        assert!(es(cluster, "POST other,shop/_delete_by_query {\"query\":{}}"));
        assert!(es(cluster, "DELETE shop"));
        assert!(es(cluster, "POST _bulk\n{\"index\":{\"_index\":\"shop\"}}\n{}"));
        assert!(es(cluster, "POST _reindex {\"source\":{\"index\":\"other\"},\"dest\":{\"index\":\"shop\"}}"));
        assert!(!es(cluster, "POST other/_doc {}"));
        assert!(!es(cluster, "PUT _cluster/settings {}"), "no index in it");
        // A pattern or date math may reach a listed index; an unreadable body too.
        assert!(es(cluster, "DELETE sho*"));
        assert!(es(cluster, "POST _all/_delete_by_query {}"));
        assert!(es(cluster, "POST _bulk\n{broken"));
        // The index named outside the leading segment of the path, or only in the body.
        for text in [
            "DELETE _data_stream/shop",
            "POST _snapshot/r/s/_restore {\"indices\":\"shop\"}",
            "POST other/_clone/shop",
            "POST other/_shrink/shop",
            "POST other/_split/shop",
            "POST a/_rollover/shop",
            "PUT x/_alias/shop",
            "POST _aliases {\"actions\":[{\"add\":{\"index\":\"x\",\"alias\":\"shop\"}}]}",
        ] {
            assert!(es(cluster, text), "{text}");
        }
        // What the agent cannot read counts as production: a path of no known shape, a restore of everything.
        for text in [
            "DELETE _data_stream/*",
            "POST _snapshot/r/s/_restore",
            "PUT _transform/t {\"dest\":{\"index\":\"shop\"}}",
            "POST _plugins/_sql {\"query\":\"DELETE FROM shop\"}",
            "POST other/_doc/_bulk\n{\"index\":{\"_index\":\"shop\"}}\n{}",
            "POST other/orders/_doc {}",
            "POST other/_bulk\n{\"index\":{}}\n\n{\"delete\":{\"_index\":\"shop\"}}\n{\"index\":{}}\n{}",
        ] {
            assert!(es(cluster, text), "{text}");
        }
        // Only the cluster-only APIs name no index.
        for text in ["PUT _scripts/s {}", "PUT _snapshot/r {}", "PUT _security/user/x {}", "PUT _cluster/settings {}", "POST other/_doc {}"] {
            assert!(!es(cluster, text), "{text}");
        }
        // What the parameters, the body or a pipeline move: the target is not told, so it counts as production.
        for text in [
            "POST _bulk?index=shop\n{\"index\":{}}\n{\"a\":1}",
            "PUT other/_alias/a {\"index\":\"shop\"}",
            "PUT ,/_settings {\"index.number_of_replicas\":0}",
            "POST ,/_update_by_query {\"query\":{\"term\":{\"a\":1}}}",
            "PUT _ingest/pipeline/p {\"processors\":[]}",
            "POST other/_doc?pipeline=p {}",
            "PUT other {\"aliases\":{\"shop\":{}}}",
            "PUT _index_template/t {\"index_patterns\":[\"shop*\"]}",
            "POST _cluster/reroute {}",
            "POST _snapshot/r/s/_restore {\"indices\":[]}",
            "POST _reindex {\"source\":{\"index\":\"a\"},\"dest\":{\"index\":\"b\"},\"script\":{\"source\":\"ctx._index='shop'\"}}",
            "DELETE FROM shop WHERE a = 1",
            "DELETE FROM other",
        ] {
            assert!(es(cluster, text), "{text}");
        }
        assert!(!es(cluster, "PUT _index_template/t {\"index_patterns\":[\"logs\"]}"));
        // The cluster itself, when it is the listed database.
        assert!(es(Some("shop"), "POST other/_doc {}"));
        assert!(es(None, "POST other/_doc {}"), "no database to tell");
    }

    #[test]
    fn a_target_nobody_can_tell_fails_closed_only_with_a_list() {
        let mut info = connection("c1", ConnectionKind::PostgreSql, None);
        let ask = |info: &ConnectionInfo, sql: &str| {
            is_production_write(info, Language::Sql, None, None, None, &[sql])
        };
        assert!(!ask(&info, "DELETE FROM t WHERE a = 1"), "no list");
        info.production_databases = vec!["shop".into()];
        assert!(ask(&info, "DELETE FROM t WHERE a = 1"), "no endpoint database, no call database");
        info.endpoint = Some("host:5432/app".into());
        assert!(!ask(&info, "DELETE FROM t WHERE a = 1"));
        assert!(ask(&info, "DELETE FROM t WHERE a = 'unterminated"), "unreadable text");
    }

    #[test]
    fn mongodb_targets_are_the_database_and_the_pipeline_databases() {
        let mut info = connection("m1", ConnectionKind::MongoDb, None);
        info.production_databases = vec!["shop".into()];
        let insert = json!({"insert": "orders", "documents": [{"a": 1}]});
        assert!(mongo_is_production(&info, "Shop", &insert));
        assert!(!mongo_is_production(&info, "scratch", &insert));
        let out = json!({"aggregate": "orders", "pipeline": [{"$match": {}}, {"$out": {"db": "shop", "coll": "copy"}}]});
        assert!(mongo_is_production(&info, "scratch", &out), "$out into a listed database");
        let merge = json!({"aggregate": "orders", "pipeline": [{"$merge": {"into": {"db": "shop", "coll": "x"}}}]});
        assert!(mongo_is_production(&info, "scratch", &merge));
        let elsewhere = json!({"aggregate": "orders", "pipeline": [{"$out": {"db": "other", "coll": "x"}}]});
        assert!(!mongo_is_production(&info, "scratch", &elsewhere));
        let unreadable = json!({"aggregate": "orders", "pipeline": [{"$out": {"db": 7, "coll": "x"}}]});
        assert!(mongo_is_production(&info, "scratch", &unreadable), "a db that is not a name");
        assert!(mongo_is_production(&info, "", &insert), "no database");
        info.production_databases.clear();
        assert!(!mongo_is_production(&info, "shop", &insert), "no list");
    }
}
