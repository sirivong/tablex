//! The host, port and database inside a JDBC URL, for the sources (DBeaver,
//! DataGrip) that keep little else.

use super::{parse_port, Secret};
use percent_encoding::percent_decode_str;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct JdbcTarget {
    /// SQLite / DuckDB: the file path.
    pub host: String,
    pub port: Option<u16>,
    pub database: String,
    pub user: String,
    pub password: Option<Secret>,
    /// The URL asks for TLS (`sslmode=require`, `useSSL=true`, an `https` ClickHouse URL...).
    pub tls: bool,
    /// `trustServerCertificate=true` (SQL Server).
    pub trust_certificate: bool,
    /// URI options of tablex the URL's properties map to, as `key=value` text (Firebird: `charset`, `role`, `wire_crypt`,
    /// `connect_timeout`).
    pub options: String,
    /// Why tablex cannot open what the URL names (a Firebird `embedded:` or `native:` URL), said as the product's label.
    pub unsupported: Option<&'static str>,
}

/// `jdbc:<subprotocol>://[user[:password]@]host[:port][,more-hosts][/database][?options]`,
/// `jdbc:sqlite:<path>` and the `;key=value` tails of SQL Server URLs.
pub(super) fn parse(jdbc_url: &str) -> JdbcTarget {
    let url = jdbc_url.trim();
    let url = url
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("jdbc:"))
        .map_or(url, |_| &url[5..]);

    let lower = url.to_ascii_lowercase();
    if let Some(scheme) = ["sqlite:", "duckdb:"]
        .into_iter()
        .find(|scheme| lower.starts_with(scheme))
    {
        let path = url[scheme.len()..].split('?').next().unwrap_or_default();
        return JdbcTarget {
            host: expand_home(path),
            ..JdbcTarget::default()
        };
    }

    if lower.starts_with("oracle:") {
        return oracle_target(url);
    }
    // `firebirdsql:` is the subprotocol of Jaybird, `firebird:` the older one.
    if lower.starts_with("firebirdsql:") || lower.starts_with("firebird:") {
        return firebird_target(url);
    }

    let Some((scheme, rest)) = url.split_once("://") else {
        // `jdbc:postgresql:mydb`: no host, the database follows the subprotocol.
        return match lower.strip_prefix("postgresql:") {
            Some(_) => JdbcTarget {
                database: percent_decode_str(
                    url["postgresql:".len()..].split(['?', ';']).next().unwrap_or_default(),
                )
                .decode_utf8_lossy()
                .into_owned(),
                ..JdbcTarget::default()
            },
            None => JdbcTarget::default(),
        };
    };
    let (rest, query) = rest.split_once(['?', ';']).unwrap_or((rest, ""));
    let (authority, database) = rest.split_once('/').unwrap_or((rest, ""));
    // Db2: `jdbc:db2://host:50000/SAMPLE:sslConnection=true;`: the first property follows the database after a colon.
    let (database, query) = match database.split_once(':').filter(|_| scheme.eq_ignore_ascii_case("db2")) {
        Some((database, property)) => (database, format!("{property};{query}")),
        None => (database, query.to_owned()),
    };
    let (userinfo, hosts) = authority.rsplit_once('@').unwrap_or(("", authority));
    let first = hosts.split(',').next().unwrap_or_default();
    let (host, port) = split_host_port(first);
    let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let decode = |text: &str| percent_decode_str(text).decode_utf8_lossy().into_owned();
    // `user` / `password` may be parameters instead of userinfo (PostgreSQL, MySQL).
    let mut tls = scheme.to_ascii_lowercase().ends_with(":https");
    let (mut param_user, mut param_password) = (String::new(), String::new());
    let (mut param_database, mut trust_certificate) = (String::new(), false);
    for (key, value) in query.split(['&', ';']).filter_map(|pair| pair.split_once('=')) {
        let value = decode(value);
        match key.to_ascii_lowercase().as_str() {
            "user" => param_user = value,
            // SQL Server: `jdbc:sqlserver://host:1433;databaseName=x;encrypt=true;trustServerCertificate=true`.
            "databasename" | "database" => param_database = value,
            "encrypt" => tls |= matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "strict" | "mandatory"),
            "trustservercertificate" => trust_certificate = matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
            "password" => param_password = value,
            "ssl" | "usessl" | "tls" | "secure" | "sslconnection" => {
                tls |= matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
            }
            "sslmode" => {
                tls |= matches!(
                    value.to_ascii_lowercase().as_str(),
                    "require" | "required" | "verify-ca" | "verify-full" | "verify_ca" | "verify_identity"
                )
            }
            _ => {}
        }
    }
    let (user, password) = (decode(user), decode(password));
    // Trino: `/catalog/schema` is the whole path, the way tablex's own URL has it.
    let named = if scheme.eq_ignore_ascii_case("trino") { database.trim_end_matches('/') } else { database.split('/').next().unwrap_or_default() };
    JdbcTarget {
        host,
        port,
        database: Some(decode(named)).filter(|name| !name.is_empty()).unwrap_or(param_database),
        user: if user.is_empty() { param_user } else { user },
        password: Secret::new(if password.is_empty() { param_password } else { password }),
        tls,
        trust_certificate,
        ..JdbcTarget::default()
    }
}

/// Jaybird's URLs: `firebirdsql://host[:port]/<path or alias>[?properties]` and the older `firebirdsql:host[/port]:<path or alias>`.
/// What follows the first `/` after the host is the database as the server reads it (an absolute Unix path starts with a second
/// `/`), the same as in tablex's own URL. `embedded:` and `native:` name a Firebird client library, not the wire protocol: they stay
/// unsupported. The properties `encoding`, `roleName`, `wireCrypt` and `connectTimeout` become tablex's `charset`, `role`,
/// `wire_crypt` and `connect_timeout`; a Firebird URL never asks for TLS (there is none).
fn firebird_target(url: &str) -> JdbcTarget {
    let after = url.split_once(':').map_or("", |(_, rest)| rest);
    let lower = after.to_ascii_lowercase();
    if lower.starts_with("embedded:") || lower.starts_with("local:") {
        return JdbcTarget { unsupported: Some("Firebird (embedded: no server to reach)"), ..JdbcTarget::default() };
    }
    if lower.starts_with("native:") || lower.starts_with("ora:") {
        return JdbcTarget { unsupported: Some("Firebird (through the client library)"), ..JdbcTarget::default() };
    }
    let decode = |text: &str| percent_decode_str(text).decode_utf8_lossy().into_owned();
    let (body, properties) = after.split_once(['?', ';']).unwrap_or((after, ""));
    let (host, port, database) = match body.strip_prefix("//") {
        Some(rest) => {
            let (hostport, database) = rest.split_once('/').unwrap_or((rest, ""));
            let (host, port) = split_host_port(hostport);
            (host, port, database)
        }
        // `host[/port]:<path or alias>`; the path may start with a drive (`C:/data/app.fdb`).
        None => {
            let split = if let Some(bracketed) = body.strip_prefix('[') {
                bracketed.find(']').map(|close| close + 2).filter(|at| body[*at..].starts_with([':', '/'])).map(|at| (&body[..at], &body[at..]))
            } else {
                body.split_once(['/', ':']).map(|(host, _)| (host, &body[host.len()..]))
            };
            match split {
                Some((host, tail)) => {
                    let host = host.trim_start_matches('[').trim_end_matches(']');
                    // `/3050:path` or `:path`.
                    match tail.strip_prefix('/').and_then(|tail| tail.split_once(':')) {
                        Some((port, database)) => (host.to_owned(), parse_port(port), database),
                        None => (host.to_owned(), None, tail.strip_prefix(':').unwrap_or_default()),
                    }
                }
                None => (String::new(), None, body),
            }
        }
    };
    let (mut user, mut password, mut options) = (String::new(), String::new(), Vec::new());
    for (key, value) in properties.split(['&', ';']).filter_map(|pair| pair.split_once('=')) {
        let value = decode(value);
        match key.to_ascii_lowercase().as_str() {
            "user" | "username" => user = value,
            "password" => password = value,
            "encoding" if !value.is_empty() => options.push(format!("charset={}", encode_option(&value))),
            "rolename" | "sqlrole" if !value.is_empty() => options.push(format!("role={}", encode_option(&value))),
            "wirecrypt" => {
                if let mode @ ("required" | "enabled" | "disabled") = value.to_ascii_lowercase().as_str() {
                    options.push(format!("wire_crypt={mode}"));
                }
            }
            "connecttimeout" => {
                if let Some(seconds) = value.parse::<u32>().ok().filter(|seconds| (1..=600).contains(seconds)) {
                    options.push(format!("connect_timeout={seconds}"));
                }
            }
            _ => {}
        }
    }
    JdbcTarget {
        host,
        port,
        database: decode(database),
        user,
        password: Secret::new(password),
        options: options.join("&"),
        ..JdbcTarget::default()
    }
}

/// An option value written into a URL's query.
fn encode_option(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// `oracle:thin:@[//]host[:port][/service | :SID][?options]`: the part after the `@` is the address. A SID is taken as the service name
/// (the two are the same on most installations); a descriptor (`@(DESCRIPTION=...)`) or a TNS alias names no host and stays empty.
fn oracle_target(url: &str) -> JdbcTarget {
    let Some((_, address)) = url.split_once('@') else { return JdbcTarget::default() };
    let address = address.trim().trim_start_matches('/');
    if address.starts_with('(') {
        return JdbcTarget::default();
    }
    let address = address.split(['?', ';']).next().unwrap_or_default();
    let (hostport, database) = match address.split_once('/') {
        Some((hostport, service)) => (hostport.to_owned(), service.to_owned()),
        None => {
            // `host:1521:SID`; `host:1521` and `host` have no database.
            let mut parts = address.rsplitn(2, ':');
            let last = parts.next().unwrap_or_default();
            match parts.next() {
                Some(front) if front.contains(':') && !front.ends_with(']') => (front.to_owned(), last.to_owned()),
                _ => (address.to_owned(), String::new()),
            }
        }
    };
    let (host, port) = split_host_port(&hostport);
    JdbcTarget { host, port, database: percent_decode_str(&database).decode_utf8_lossy().into_owned(), ..JdbcTarget::default() }
}

/// The URL of a MongoDB seed list, SRV record or single host with options (`authSource`,
/// `replicaSet`...) that the host/port fields cannot express, with any password removed.
pub(super) fn mongo_multi_host_uri(jdbc_url: &str) -> Option<String> {
    let url = jdbc_url.trim();
    let url = url
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("jdbc:"))
        .map_or(url, |_| &url[5..]);
    let lower = url.to_ascii_lowercase();
    let srv = lower.starts_with("mongodb+srv://");
    if !srv && !lower.starts_with("mongodb://") {
        return None;
    }
    let authority = url.split_once("://")?.1.split(['/', '?', '#']).next()?;
    let hosts = authority.rsplit_once('@').map_or(authority, |(_, hosts)| hosts);
    (srv || hosts.contains(',') || url.contains('?'))
        .then(|| crate::connections::sanitized_uri(url).ok())
        .flatten()
}

/// The user name and password embedded in a URI's userinfo.
pub(super) fn uri_credentials(uri: &str) -> (String, Option<Secret>) {
    let Some(authority) = uri
        .split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
    else {
        return (String::new(), None);
    };
    let Some((userinfo, _)) = authority.rsplit_once('@') else {
        return (String::new(), None);
    };
    let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let decode = |text: &str| percent_decode_str(text).decode_utf8_lossy().into_owned();
    (decode(user), Secret::new(decode(password)))
}

fn split_host_port(authority: &str) -> (String, Option<u16>) {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, rest)) = bracketed.split_once(']') else {
            return (authority.to_string(), None);
        };
        return (host.to_string(), rest.strip_prefix(':').and_then(parse_port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => (host.to_string(), parse_port(port)),
        _ => (authority.to_string(), None),
    }
}

/// JetBrains stores home-relative paths as `$USER_HOME$/…`.
pub(super) fn expand_home(path: &str) -> String {
    match (path.contains("$USER_HOME$"), dirs::home_dir()) {
        (true, Some(home)) => path.replace("$USER_HOME$", &home.to_string_lossy()),
        _ => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firebird_urls_name_the_database_after_the_first_slash_and_map_their_properties() {
        let url = parse("jdbc:firebirdsql://db.example.com:3051//var/lib/firebird/data/app.fdb?encoding=WIN1252&roleName=REPORTER&wireCrypt=REQUIRED&connectTimeout=9");
        assert_eq!((url.host.as_str(), url.port, url.database.as_str()), ("db.example.com", Some(3051), "/var/lib/firebird/data/app.fdb"));
        assert_eq!(url.options, "charset=WIN1252&role=REPORTER&wire_crypt=required&connect_timeout=9");
        assert!(!url.tls && url.unsupported.is_none());
        // A Windows path and an alias; a default wire crypt and a timeout out of range say nothing.
        let windows = parse("jdbc:firebirdsql://localhost/C:/data/app.fdb?wireCrypt=DEFAULT&connectTimeout=0&user=SYSDBA");
        assert_eq!((windows.host.as_str(), windows.port, windows.database.as_str(), windows.user.as_str()), ("localhost", None, "C:/data/app.fdb", "SYSDBA"));
        assert_eq!(windows.options, "");
        let alias = parse("jdbc:firebirdsql://[::1]:3050/employee");
        assert_eq!((alias.host.as_str(), alias.port, alias.database.as_str()), ("::1", Some(3050), "employee"));
        // The older subprotocol and the older address form: host, an optional port after a slash, then the path.
        let legacy = parse("jdbc:firebirdsql:db.example.com/3050:/var/lib/firebird/data/app.fdb");
        assert_eq!((legacy.host.as_str(), legacy.port, legacy.database.as_str()), ("db.example.com", Some(3050), "/var/lib/firebird/data/app.fdb"));
        let no_port = parse("jdbc:firebird:db.example.com:C:/data/app.fdb");
        assert_eq!((no_port.host.as_str(), no_port.port, no_port.database.as_str()), ("db.example.com", None, "C:/data/app.fdb"));
        let alias_only = parse("jdbc:firebirdsql:db.example.com:employee?encoding=UTF8");
        assert_eq!((alias_only.host.as_str(), alias_only.database.as_str(), alias_only.options.as_str()), ("db.example.com", "employee", "charset=UTF8"));
        // A client library or an embedded engine is no server to reach.
        for url in ["jdbc:firebirdsql:embedded:/data/app.fdb", "jdbc:firebirdsql:native:db.example.com/3050:/data/app.fdb", "jdbc:firebirdsql:local:/data/app.fdb"] {
            assert!(parse(url).unsupported.is_some(), "{url}");
        }
    }

    #[test]
    fn trino_urls_keep_the_catalog_and_the_schema_and_ask_for_tls_with_ssl() {
        let plain = parse("jdbc:trino://trino.example.com:8080/iceberg/sales");
        assert_eq!((plain.host.as_str(), plain.port, plain.database.as_str(), plain.tls), ("trino.example.com", Some(8080), "iceberg/sales", false));
        let tls = parse("jdbc:trino://trino.example.com:443/tpch?user=alice&password=pw&SSL=true&SSLVerification=NONE");
        assert_eq!((tls.database.as_str(), tls.user.as_str(), tls.tls), ("tpch", "alice", true));
        assert_eq!(tls.password.unwrap().expose(), "pw");
        let bare = parse("jdbc:trino://trino.example.com/");
        assert_eq!((bare.host.as_str(), bare.port, bare.database.as_str()), ("trino.example.com", None, ""));
    }

    #[test]
    fn cassandra_urls_have_no_standard_form_so_the_common_one_is_read() {
        let url = parse("jdbc:cassandra://app:pw@c1.example.com:9043/shop?ssl=true");
        assert_eq!((url.host.as_str(), url.port, url.database.as_str(), url.user.as_str(), url.tls), ("c1.example.com", Some(9043), "shop", "app", true));
        assert_eq!(url.password.unwrap().expose(), "pw");
    }

    #[test]
    fn authority_form_with_port_database_and_credentials() {
        let target = parse("jdbc:postgresql://u%40x:p%2Fw@db.example.com:5433/shop?ssl=true");
        assert_eq!(target.host, "db.example.com");
        assert_eq!(target.port, Some(5433));
        assert_eq!(target.database, "shop");
        assert_eq!(target.user, "u@x");
        assert_eq!(target.password.unwrap().expose(), "p/w");
    }

    #[test]
    fn db2_urls_name_the_database_before_the_first_property_and_ask_for_tls_with_sslconnection() {
        let plain = parse("jdbc:db2://db.example.com:50000/SAMPLE");
        assert_eq!((plain.host.as_str(), plain.port, plain.database.as_str(), plain.tls), ("db.example.com", Some(50000), "SAMPLE", false));
        let tls = parse("jdbc:db2://db.example.com:50443/SAMPLE:sslConnection=true;currentSchema=APP;");
        assert_eq!((tls.host.as_str(), tls.port, tls.database.as_str(), tls.tls), ("db.example.com", Some(50443), "SAMPLE", true));
        let user = parse("jdbc:db2://h/SAMPLE:user=db2inst1;");
        assert_eq!((user.database.as_str(), user.user.as_str()), ("SAMPLE", "db2inst1"));
    }

    #[test]
    fn oracle_urls_have_no_double_slash_authority_and_name_a_service_or_a_sid() {
        let service = parse("jdbc:oracle:thin:@//db.example.com:1522/FREEPDB1");
        assert_eq!((service.host.as_str(), service.port, service.database.as_str()), ("db.example.com", Some(1522), "FREEPDB1"));
        assert_eq!(parse("jdbc:oracle:thin:@db.example.com:1521/ORCLPDB").database, "ORCLPDB");
        let sid = parse("jdbc:oracle:thin:@db.example.com:1521:XE");
        assert_eq!((sid.host.as_str(), sid.port, sid.database.as_str()), ("db.example.com", Some(1521), "XE"));
        let bare = parse("jdbc:oracle:thin:@db.example.com:1521");
        assert_eq!((bare.host.as_str(), bare.port, bare.database.as_str()), ("db.example.com", Some(1521), ""));
        let v6 = parse("jdbc:oracle:thin:@//[::1]:1521/svc");
        assert_eq!((v6.host.as_str(), v6.port, v6.database.as_str()), ("::1", Some(1521), "svc"));
        // A descriptor or a TNS alias names no host: nothing is guessed from it.
        assert_eq!(parse("jdbc:oracle:thin:@(DESCRIPTION=(ADDRESS=(HOST=h)(PORT=1521)))"), JdbcTarget::default());
        assert_eq!(parse("jdbc:oracle:thin:db"), JdbcTarget::default());
    }

    #[test]
    fn hosts_without_port_ipv6_multi_host_and_sql_server_tail() {
        assert_eq!(parse("jdbc:mysql://localhost/app").port, None);
        let v6 = parse("jdbc:mysql://[::1]:3307/app");
        assert_eq!((v6.host.as_str(), v6.port), ("::1", Some(3307)));
        let multi = parse("jdbc:mongodb://a:1,b:2/db");
        assert_eq!((multi.host.as_str(), multi.port), ("a", Some(1)));
        let mssql = parse("jdbc:sqlserver://srv:1433;databaseName=x");
        assert_eq!((mssql.host.as_str(), mssql.port), ("srv", Some(1433)));
        let tails = parse("jdbc:sqlserver://srv:1433;databaseName=sales;user=app;password=pw;encrypt=true;trustServerCertificate=true");
        assert_eq!((tails.database.as_str(), tails.user.as_str(), tails.tls, tails.trust_certificate), ("sales", "app", true, true));
        assert!(!parse("jdbc:sqlserver://srv;encrypt=false").tls);
    }

    #[test]
    fn mongo_seed_lists_and_srv_keep_the_uri_but_lose_the_password() {
        assert_eq!(
            mongo_multi_host_uri("mongodb://u:pw@a:1,b:2/db?replicaSet=r").as_deref(),
            Some("mongodb://u@a:1,b:2/db?replicaSet=r")
        );
        assert!(mongo_multi_host_uri("jdbc:mongodb+srv://c.example.com/db").is_some());
        assert_eq!(mongo_multi_host_uri("mongodb://a:1/db"), None);
        assert_eq!(mongo_multi_host_uri("jdbc:mysql://a,b/db"), None);
    }

    #[test]
    fn sqlite_paths_and_unparsable_urls() {
        assert_eq!(parse("jdbc:sqlite:/tmp/a.db?x=1").host, "/tmp/a.db");
        let home = dirs::home_dir().unwrap();
        assert_eq!(
            parse("jdbc:sqlite:$USER_HOME$/a.db").host,
            format!("{}/a.db", home.display())
        );
        assert_eq!(parse("not a url"), JdbcTarget::default());
    }

    #[test]
    fn options_set_tls_and_carry_the_login_when_userinfo_has_none() {
        let tls = |url: &str| parse(url).tls;
        assert!(tls("jdbc:postgresql://h/db?sslmode=require"));
        assert!(tls("jdbc:postgresql://h/db?sslmode=verify-full"));
        assert!(!tls("jdbc:postgresql://h/db?sslmode=disable"));
        assert!(tls("jdbc:mysql://h/db?useSSL=true&x=1"));
        assert!(!tls("jdbc:mysql://h/db?useSSL=false"));
        assert!(tls("jdbc:mysql://h/db?sslMode=REQUIRED"));
        assert!(tls("jdbc:clickhouse:https://h:8443/db"));
        assert!(!tls("jdbc:clickhouse://h:8123/db"));
        assert!(tls("jdbc:sqlserver://h:1433;encrypt=true;ssl=true"));
        let target = parse("jdbc:postgresql://h/db?user=app%40x&password=p%26w");
        assert_eq!((target.user.as_str(), target.password.unwrap().expose()), ("app@x", "p&w"));
        // The userinfo wins over the parameters.
        assert_eq!(parse("jdbc:postgresql://u1:p1@h/db?user=u2&password=p2").user, "u1");
    }

    #[test]
    fn a_single_host_mongo_url_keeps_its_options_and_a_postgres_url_without_slashes_its_database() {
        assert_eq!(
            mongo_multi_host_uri("jdbc:mongodb://u:pw@a:1/db?authSource=admin&tls=true").as_deref(),
            Some("mongodb://u@a:1/db?authSource=admin&tls=true")
        );
        assert_eq!(mongo_multi_host_uri("mongodb://a:1/db"), None);
        let target = parse("jdbc:postgresql:mydb?ssl=true");
        assert_eq!((target.host.as_str(), target.database.as_str()), ("", "mydb"));
        assert_eq!(parse("jdbc:mysql:mydb"), JdbcTarget::default());
    }
}
