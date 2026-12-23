//! The record of a connection made from plain values instead of the New Connection dialog: what
//! `tablex-mcp`'s `add_connection` stores. It builds the same record the dialog does (the
//! uppercase UUID, the persisted URI without a password, the driver id, `save_password`, the
//! connection type, no tunnel) from the same pieces of [`crate::records`], and it accepts less:
//! no tunnel or proxy, no certificate or key files, and only the URI options that
//! [`SHAREABLE_OPTIONS`] lists. The password is never part of the record or of its URI: the caller
//! stores it in the credential store.

use crate::records::{self, ConnectionKind, SHAREABLE_OPTIONS};
use crate::tunnel::plan;
use std::collections::BTreeSet;
use engine_storage::connection::SavedConnectionRecord;

/// The longest connection name.
pub const NAME_MAX_CHARS: usize = 128;
/// The longest URI, path, host, database or user name.
pub const URI_MAX_CHARS: usize = 2048;
pub const HOST_MAX_CHARS: usize = 253;
pub const FIELD_MAX_CHARS: usize = 256;
/// The longest password.
pub const PASSWORD_MAX_CHARS: usize = 1024;

/// The sidebar colour a new connection gets in the dialog.
const DEFAULT_COLOR: &str = "#34C759";

/// The TLS choice of a connection, the part of the dialog's TLS tab that needs no file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tls {
    Disable,
    Require,
    VerifyFull,
}

impl Tls {
    pub const IDS: [&'static str; 3] = ["disable", "require", "verify_full"];

    pub fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "disable" => Self::Disable,
            "require" => Self::Require,
            "verify_full" => Self::VerifyFull,
            _ => return None,
        })
    }
}

/// Whether `host` is this machine: no host at all (the drivers' own local default), `localhost`, a
/// `127.0.0.0/8` or `::1` address, or a Unix-socket directory (an absolute path, as PostgreSQL
/// takes it). Nothing leaves the machine to reach one.
pub fn is_local_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    let host = host.trim_end_matches('.');
    host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host.starts_with('/')
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The TLS choice a **new** connection gets when nobody made one: `require` for PostgreSQL, MySQL and
/// MariaDB on a host that is not this machine (their own default, `prefer`, sends the password in
/// clear text to a server that does not offer TLS), and for ClickHouse on the TLS port
/// convention (8443 or 443). Redis keeps its scheme (`rediss://` is a choice of port as much as of
/// the client), MongoDB, SQL Server and every connection to this machine keep the driver's default.
/// A saved connection is never changed by this: it only fills the choice of a connection being made.
pub fn default_tls(kind: ConnectionKind, host: &str, port: Option<u16>) -> Option<Tls> {
    if is_local_host(host) {
        return None;
    }
    match kind {
        ConnectionKind::Postgres | ConnectionKind::Mysql | ConnectionKind::Mariadb => Some(Tls::Require),
        ConnectionKind::Clickhouse if matches!(port, Some(8443 | 443)) => Some(Tls::Require),
        ConnectionKind::Trino if matches!(port, Some(8443 | 443)) => Some(Tls::Require),
        _ => None,
    }
}

/// Directories that hold tablex's own files: the data and config folders (the connection store,
/// `settings.json`, the audit log, the app channel's token and socket) and the driver store.
fn tablex_dirs() -> Vec<std::path::PathBuf> {
    [
        crate::platform::app_data_dir(),
        crate::platform::config_dir(),
        crate::drivers::driver_data_dir_override(),
        dirs::data_dir().map(|dir| dir.join("Drivers")),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The canonical path of the database file an agent asks to add, or why it cannot be added: it
/// must **exist** (opening a missing file creates it, and an agent must not create files) and be a
/// regular file, and it must not be inside one of tablex's own folders (a copy of the connection
/// store or the settings would let an agent read or edit tablex itself).
pub fn check_database_file(path: &str) -> Result<std::path::PathBuf, String> {
    check_database_file_outside(path, &tablex_dirs())
}

fn check_database_file_outside(path: &str, owned: &[std::path::PathBuf]) -> Result<std::path::PathBuf, String> {
    // Existence is asked of the path as given (`metadata`), never of its canonical form: on Windows
    // `canonicalize` gives a `\\?\` verbatim path and can fail where the file is there.
    let metadata = std::fs::metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "the database file does not exist; tablex does not create database files for an agent (create it first, or ask the user to add the connection in the tablex app)".to_owned()
        } else {
            format!("the database file cannot be read: {error}")
        }
    })?;
    if !metadata.is_file() {
        return Err("the path is not a database file".into());
    }
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(path));
    for dir in owned {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        if canonical.starts_with(&dir) {
            return Err("the database file is inside tablex's own data folder, which an agent may not open as a connection; ask the user to add it in the tablex app".into());
        }
    }
    Ok(canonical)
}

/// The port the driver dials when `uri` writes none: the scheme's own, or the TLS one when the URI
/// asks for TLS (ClickHouse, Trino; `http` and `https` are those of any URL), and a Sentinel's for
/// a Redis Sentinel address.
pub fn default_port(uri: &str) -> u16 {
    let scheme = uri.split_once("://").map_or(String::new(), |(scheme, _)| scheme.to_ascii_lowercase());
    // As the drivers read them: the last of `secure` / `ssl` wins, the names in exactly this case, the value in any.
    let tls = uri
        .split_once('?')
        .and_then(|(_, query)| {
            url::form_urlencoded::parse(query.split('#').next().unwrap_or_default().as_bytes())
                .filter(|(key, _)| key == "secure" || key == "ssl")
                .last()
                .map(|(_, value)| matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"))
        })
        .unwrap_or(false);
    match scheme.as_str() {
        "postgresql" | "postgres" => 5432,
        "mysql" | "mariadb" => 3306,
        "mongodb" | "mongodb+srv" => 27017,
        "redis" | "rediss" if records::redis_mode_of_uri(uri) == Some("sentinel") => 26379,
        "redis" | "rediss" => 6379,
        "clickhouse" if tls => 8443,
        "clickhouse" => 8123,
        "trino" if tls => 443,
        "trino" => 8080,
        "http" => 80,
        "https" => 443,
        "sqlserver" | "mssql" => 1433,
        "oracle" => 1521,
        "db2" => 50000,
        "firebird" => 3050,
        "cassandra" => 9042,
        "elasticsearch" | "opensearch" => 9200,
        "kafka" => 9092,
        "nats" => 4222,
        "dynamodb" => 443,
        _ => 0,
    }
}

/// A host as [`servers_of`] writes it: lowercase, without brackets or a root dot, and a name of
/// this machine as `localhost`.
pub fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    if is_local_host(&host) {
        "localhost".to_owned()
    } else {
        host
    }
}

/// Why the PostgreSQL driver refuses a saved address, if it does: which server it reaches cannot be told
/// then. `None` for any other engine.
pub fn driver_refusal(uri: &str) -> Option<&'static str> {
    is_postgres(uri).then(|| plan::postgres_reading(uri).err()).flatten()
}

/// The hosts a PostgreSQL address names but does not dial (`hostaddr=` is where it goes instead): each
/// with its port and the address dialled.
pub fn names_behind(uri: &str) -> Vec<(String, u16, String)> {
    let servers = if is_postgres(uri) { plan::postgres_reading(uri).unwrap_or_default() } else { Vec::new() };
    servers
        .into_iter()
        .filter_map(|server| Some((normalize_host(&server.name?), server.port, normalize_host(&server.address))))
        .filter(|(name, _, address)| name != address)
        .collect()
}

fn is_postgres(uri: &str) -> bool {
    uri.split_once("://").is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("postgresql") || scheme.eq_ignore_ascii_case("postgres"))
}

/// Where a `dynamodb://` URI goes: its `endpoint`, else the service of its region (the authority names a
/// region, not a host). `None` for another scheme, or when neither is written.
fn dynamodb_endpoint(uri: &str) -> Option<String> {
    let (scheme, rest) = uri.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("dynamodb") {
        return None;
    }
    let (authority, query) = rest.split_once('?').unwrap_or((rest, ""));
    let endpoint = url::form_urlencoded::parse(query.split('#').next().unwrap_or_default().as_bytes())
        .find(|(key, value)| key == "endpoint" && !value.is_empty())
        .map(|(_, value)| value.into_owned());
    match endpoint {
        Some(endpoint) if endpoint.contains("://") => Some(endpoint),
        Some(endpoint) => Some(format!("https://{endpoint}")),
        None => {
            let authority = authority.trim_end_matches('/');
            let region = authority.rsplit_once('@').map_or(authority, |(_, region)| region).to_ascii_lowercase();
            let domain = if region.starts_with("cn-") { "amazonaws.com.cn" } else { "amazonaws.com" };
            (!region.is_empty()).then(|| format!("https://dynamodb.{region}.{domain}"))
        }
    }
}

/// Every server a saved URI reaches, with its port: the hosts of the authority (a replica set, a
/// cluster's contact points) and of the options that list more (`servers` of NATS, `nodes` of
/// Redis). PostgreSQL is read as its driver reads it (`host`, `port` and `hostaddr` options, the address
/// of `hostaddr` being the one reached); for an address the driver refuses, everything it writes. Empty for
/// a database file.
pub fn servers_of(uri: &str) -> Vec<(String, u16)> {
    let endpoint = dynamodb_endpoint(uri);
    let uri = endpoint.as_deref().unwrap_or(uri);
    let Some((scheme, rest)) = uri.split_once("://") else {
        return Vec::new();
    };
    let scheme = scheme.to_ascii_lowercase();
    if matches!(scheme.as_str(), "sqlite" | "duckdb") {
        return Vec::new();
    }
    if is_postgres(uri) {
        let written = plan::postgres_reading(uri).map_or_else(
            |_| plan::postgres_written(uri),
            |found| found.into_iter().map(|server| (server.address, server.port)).collect(),
        );
        let mut servers = Vec::new();
        for (host, port) in written {
            let server = (normalize_host(&host), port);
            if !servers.contains(&server) {
                servers.push(server);
            }
        }
        return servers;
    }
    let port = default_port(uri);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let hosts = authority.rsplit_once('@').map_or(authority, |(_, hosts)| hosts);
    let mut entries: Vec<String> = hosts.split(',').map(str::to_owned).collect();
    let listing = match scheme.as_str() {
        "nats" => "servers",
        "redis" | "rediss" => "nodes",
        _ => "",
    };
    if let Some((_, query)) = rest.split_once('?') {
        for (key, value) in url::form_urlencoded::parse(query.split('#').next().unwrap_or_default().as_bytes()) {
            if key.eq_ignore_ascii_case(listing) {
                entries.extend(value.split(',').map(|entry| entry.rsplit("://").next().unwrap_or_default().to_owned()));
            }
        }
    }
    let mut servers = Vec::new();
    for entry in entries.iter().map(|entry| entry.trim()).filter(|entry| !entry.is_empty()) {
        let (host, written) = match entry.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
            Some((host, after)) => (host, after.strip_prefix(':')),
            // One colon is a port; several are a bare IPv6 address.
            None => match entry.split_once(':') {
                Some((host, written)) if !written.contains(':') => (host, Some(written)),
                _ => (entry, None),
            },
        };
        let server = (normalize_host(host), written.and_then(|written| written.parse().ok()).unwrap_or(port));
        if !servers.contains(&server) {
            servers.push(server);
        }
    }
    servers
}

/// Whether two saved URIs may reach one server: what a new connection is held to. Database files are
/// compared as files; servers by name and port, over every server either names (PostgreSQL's `hostaddr=`
/// by its address and by the name). The plain and TLS default ports of an engine count as one port, so
/// that turning TLS on does not make another server.
pub fn same_server(one: &str, other: &str) -> bool {
    !server_keys(one).is_disjoint(&server_keys(other))
}

fn server_keys(uri: &str) -> BTreeSet<String> {
    // First the URI as a URL reads it, whatever its options say, then every server those name.
    let mut servers = BTreeSet::new();
    let mut keys = BTreeSet::from([address_key(uri)]);
    servers.extend(servers_of(uri));
    let scheme = uri.split_once("://").map_or(String::new(), |(scheme, _)| scheme.to_ascii_lowercase());
    if is_postgres(uri) {
        servers.extend(names_behind(uri).into_iter().map(|(name, port, _)| (name, port)));
    }
    keys.extend(servers.iter().map(|(host, port)| format!("{host}:{port}")));
    // A port nobody wrote also counts as what it was taken for before the TLS options were read.
    let earlier = match scheme.as_str() {
        "clickhouse" | "http" => Some(8123),
        "https" => Some(8443),
        "redis" | "rediss" => Some(6379),
        _ => None,
    };
    if let (Some(port), Ok(url)) = (earlier, url::Url::parse(uri)) {
        if let (None, Some(host)) = (url.port(), url.host_str()) {
            keys.insert(format!("{}:{port}", normalize_host(host)));
        }
    }
    // One key for the default ports of one engine: it says which engine, so that the defaults of two do not meet.
    let (engine, defaults): (&str, &[u16]) = match scheme.as_str() {
        "clickhouse" | "http" | "https" => ("clickhouse", &[8123, 8443, 80, 443]),
        "trino" => ("trino", &[8080, 443]),
        "redis" | "rediss" => ("redis", &[6379, 26379]),
        _ => ("", &[]),
    };
    let on_a_default: Vec<String> = keys
        .iter()
        .filter_map(|key| key.rsplit_once(':'))
        .filter(|(_, port)| port.parse().is_ok_and(|port| defaults.contains(&port)))
        .map(|(host, _)| format!("{host}:default {engine}"))
        .collect();
    keys.extend(on_a_default);
    keys
}

/// Where a saved URI goes, as one comparable text: the canonical file for SQLite and DuckDB, else
/// `host:port` (a name of this machine is `localhost`, a missing port is the scheme's own). The host is
/// compared **by name** (lowercase, without a trailing dot): two names that resolve to one server are
/// not recognised as the same. The
/// database is **not** part of it: the credentials that reach one database of a server reach the
/// others, so a new connection to the same server is the same address as an old one.
fn address_key(uri: &str) -> String {
    let endpoint = dynamodb_endpoint(uri);
    let uri = endpoint.as_deref().unwrap_or(uri);
    let lower = uri.to_ascii_lowercase();
    for scheme in ["sqlite://", "duckdb://"] {
        if lower.starts_with(scheme) {
            let rest = &uri[scheme.len()..];
            let path = if scheme == "duckdb://" { rest.strip_suffix("?mode=ro").unwrap_or(rest) } else { rest };
            let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
            return format!("file:{}", canonical.to_string_lossy());
        }
    }
    // A list of contact points (`a:9042,b`) is no URL: its hosts, in the order given, each with its port.
    let unwritten = default_port(uri).to_string();
    if let Some(rest) = lower.strip_prefix("cassandra://").or_else(|| lower.strip_prefix("kafka://")) {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let hosts = authority.rsplit_once('@').map_or(authority, |(_, hosts)| hosts);
        let hosts: Vec<String> = hosts
            .split(',')
            .map(|entry| {
                let named = entry.trim_end_matches('.');
                let (host, port) = match named.rsplit_once(':') {
                    Some((host, port)) if !host.ends_with(':') && port.bytes().all(|byte| byte.is_ascii_digit()) => (host, port),
                    _ => (named, unwritten.as_str()),
                };
                let host = if is_local_host(host.trim_end_matches('.')) { "localhost" } else { host.trim_end_matches('.') };
                format!("{host}:{port}")
            })
            .collect();
        return hosts.join(",");
    }
    let Ok(url) = url::Url::parse(uri) else {
        return format!("raw:{}", lower.split(['?', '#']).next().unwrap_or_default());
    };
    // A name is the same with or without its root dot and in any case (`DB.example.com.`).
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let host = host.trim_end_matches('.').to_owned();
    let host = if is_local_host(&host) { "localhost".to_owned() } else { host };
    let port = url.port().unwrap_or_else(|| default_port(uri));
    format!("{host}:{port}")
}

/// What the caller gives. Exactly one of `uri` and the fields; the password is not here.
#[derive(Debug, Clone)]
pub struct NewConnection {
    pub name: String,
    pub kind: ConnectionKind,
    pub uri: Option<String>,
    pub host: Option<String>,
    pub port: Option<i64>,
    pub database: Option<String>,
    pub user: Option<String>,
    /// SQLite, DuckDB: the database file.
    pub path: Option<String>,
    pub tls: Option<Tls>,
    /// The id of a connection type that exists (the caller resolves it).
    pub connection_type: String,
}

/// A new connection id, in the spelling the dialog uses.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// A name for the sidebar: not blank, short, one line.
pub fn check_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("the connection name is empty".into());
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(format!("the connection name is longer than {NAME_MAX_CHARS} characters"));
    }
    if name.chars().any(char::is_control) {
        return Err("the connection name has a control character or a line break".into());
    }
    Ok(name.to_owned())
}

/// A password that can be stored: not empty, short, no NUL.
pub fn check_password(password: &str) -> Result<(), String> {
    if password.is_empty() {
        return Err("the password is empty; leave it out for a connection without a saved password".into());
    }
    if password.chars().count() > PASSWORD_MAX_CHARS {
        return Err(format!("the password is longer than {PASSWORD_MAX_CHARS} characters"));
    }
    if password.contains('\0') {
        return Err("the password has a NUL character".into());
    }
    Ok(())
}

fn check_text(what: &str, text: &str, max: usize) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("`{what}` is empty"));
    }
    if text.chars().count() > max {
        return Err(format!("`{what}` is longer than {max} characters"));
    }
    if text.chars().any(char::is_control) {
        return Err(format!("`{what}` has a control character or a line break"));
    }
    Ok(text.to_owned())
}

/// The record `new` describes, with `id` (any UUID spelling) and the time `now` (seconds).
pub fn build_record(new: &NewConnection, id: &str, now: f64) -> Result<SavedConnectionRecord, String> {
    let name = check_name(&new.name)?;
    let fields = [&new.host, &new.database, &new.user, &new.path]
        .iter()
        .any(|field| field.is_some())
        || new.port.is_some();
    let uri = match (&new.uri, fields) {
        (Some(_), true) => return Err("give either `uri` or the separate fields, not both".into()),
        (None, false) => {
            return Err(if new.kind.is_file_database() {
                "give `path` (or a `uri`)".into()
            } else {
                "give `uri`, or `host` and the other fields".into()
            })
        }
        (Some(_), false) if new.tls.is_some() => {
            return Err("`options.tls` goes with the separate fields; put the TLS option in the `uri`".into())
        }
        (Some(uri), false) => from_uri(new.kind, uri)?,
        (None, true) => from_fields(new)?,
    };
    Ok(SavedConnectionRecord {
        id: records::storage_connection_id(id),
        name,
        uri,
        db_type: new.kind.driver_id().to_owned(),
        color_hex: DEFAULT_COLOR.to_owned(),
        save_password: false,
        save_proxy_password: false,
        network_settings_json: "{}".to_owned(),
        is_pinned: false,
        last_connected: None,
        created_at: now,
        updated_at: now,
        connection_type: new.connection_type.clone(),
        overrides_json: String::new(),
    })
}

/// The URI of a file database: `sqlite://<path>` or `duckdb://<path>`.
fn file_uri(kind: ConnectionKind, path: &str) -> Result<String, String> {
    let path = check_text("path", path, URI_MAX_CHARS)?;
    if !std::path::Path::new(&path).is_absolute() {
        return Err(format!("the {} `path` must be an absolute path", file_label(kind)));
    }
    Ok(format!("{}://{path}", kind.expected_scheme()))
}

fn file_label(kind: ConnectionKind) -> &'static str {
    if kind == ConnectionKind::Duckdb {
        "DuckDB"
    } else {
        "SQLite"
    }
}

fn from_fields(new: &NewConnection) -> Result<String, String> {
    if new.kind.is_file_database() {
        if new.host.is_some() || new.port.is_some() || new.database.is_some() || new.user.is_some() || new.tls.is_some() {
            return Err(format!("a {} connection takes only `path`", file_label(new.kind)));
        }
        return file_uri(new.kind, new.path.as_deref().unwrap_or_default());
    }
    if new.path.is_some() {
        return Err("`path` is for SQLite and DuckDB; give `host` for this kind".into());
    }
    if new.kind == ConnectionKind::Dynamodb {
        return Err("a DynamoDB connection has a region, not a host and port: give `uri` instead, such as dynamodb://ACCESS_KEY_ID@eu-west-1, and the secret access key as `password`".into());
    }
    let host = check_text("host", new.host.as_deref().unwrap_or_default(), HOST_MAX_CHARS)?;
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '[' | ']' | ':' | '%'))
    {
        return Err("`host` is not a host name or address (no port, path or user in it)".into());
    }
    let port = new.port.and_then(|port| u16::try_from(port).ok());
    let tls = new.tls.or_else(|| default_tls(new.kind, &host, port));
    let scheme = match new.kind {
        ConnectionKind::Postgres => "postgresql",
        ConnectionKind::Redis if matches!(tls, Some(Tls::Require | Tls::VerifyFull)) => "rediss",
        other => other.expected_scheme(),
    };
    let mut url = url::Url::parse(&format!("{scheme}://{host}")).map_err(|_| "`host` is not a host name or address".to_owned())?;
    if url.host().is_none() || url.path() != "" && url.path() != "/" {
        return Err("`host` is not a host name or address".into());
    }
    if let Some(user) = &new.user {
        let user = check_text("user", user, FIELD_MAX_CHARS)?;
        // The Kafka driver signs in only with a mechanism named, which has no field here.
        if new.kind == ConnectionKind::Kafka {
            return Err("a Kafka user signs in with a SASL mechanism, which the separate fields cannot name: give `uri` instead, such as kafka://user@host:9092?sasl=scram-sha-256 (or sasl=plain, sasl=scram-sha-512), with `tls=true` for TLS".into());
        }
        url.set_username(&crate::records::url_userinfo(&user)).map_err(|()| "`user` cannot be used with this host".to_owned())?;
    }
    if let Some(port) = new.port {
        let port = u16::try_from(port).ok().filter(|port| *port != 0).ok_or("`port` must be between 1 and 65535")?;
        url.set_port(Some(port)).map_err(|()| "`port` cannot be used with this host".to_owned())?;
    }
    if let Some(database) = &new.database {
        let database = check_text("database", database, FIELD_MAX_CHARS)?;
        url.set_path(&format!("/{}", crate::records::url_userinfo(&database)));
    }
    if let Some(tls) = tls {
        let pair = match (new.kind, tls) {
            (ConnectionKind::Postgres, Tls::Disable) => Some(("sslmode", "disable")),
            (ConnectionKind::Postgres, Tls::Require) => Some(("sslmode", "require")),
            (ConnectionKind::Postgres, Tls::VerifyFull) => Some(("sslmode", "verify-full")),
            (ConnectionKind::Mysql | ConnectionKind::Mariadb, Tls::Disable) => Some(("ssl-mode", "DISABLED")),
            (ConnectionKind::Mysql | ConnectionKind::Mariadb, Tls::Require) => Some(("ssl-mode", "REQUIRED")),
            (ConnectionKind::Mysql | ConnectionKind::Mariadb, Tls::VerifyFull) => Some(("ssl-mode", "VERIFY_IDENTITY")),
            (ConnectionKind::Mongodb, Tls::Disable) => Some(("tls", "false")),
            (ConnectionKind::Mongodb, Tls::VerifyFull) => Some(("tls", "true")),
            (ConnectionKind::Mongodb, Tls::Require) => {
                return Err("MongoDB `options.tls` is `disable` or `verify_full`: `require` would accept any certificate".into())
            }
            // The scheme carries it.
            (ConnectionKind::Redis, _) => None,
            (ConnectionKind::Clickhouse, Tls::Disable) => None,
            (ConnectionKind::Clickhouse, _) => Some(("secure", "true")),
            // `require` and `verify_full` both mean HTTPS: the driver checks the certificate against the web roots
            // (and `ca_cert`), there is no mode that skips the check. A password is sent only over it.
            (ConnectionKind::Trino, Tls::Disable) => None,
            (ConnectionKind::Trino, _) => Some(("secure", "true")),
            // `require` encrypts and checks the chain but not the node's name (the driver's `tls_verify=ca`); `verify_full` checks
            // the name too (the default of `tls=true`).
            (ConnectionKind::Cassandra, Tls::Disable) => None,
            (ConnectionKind::Cassandra, Tls::VerifyFull) => Some(("tls", "true")),
            (ConnectionKind::Cassandra, Tls::Require) => {
                url.query_pairs_mut().append_pair("tls", "true");
                Some(("tls_verify", "ca"))
            }
            // `verify_full` is HTTPS checked against the web roots (and `ca_cert`); `require` is HTTPS that accepts any certificate (the
            // driver's `tls_verify=false`). A password or an API key is sent only over either.
            (ConnectionKind::Elasticsearch, Tls::Disable) => None,
            (ConnectionKind::Dynamodb, _) => None,
            (ConnectionKind::Elasticsearch, Tls::VerifyFull) => Some(("secure", "true")),
            (ConnectionKind::Elasticsearch, Tls::Require) => {
                url.query_pairs_mut().append_pair("secure", "true");
                Some(("tls_verify", "false"))
            }
            // `verify_full` checks the chain and the broker's name (the default of `tls=true`); `require` encrypts and checks the chain only.
            (ConnectionKind::Kafka, Tls::Disable) => None,
            (ConnectionKind::Kafka, Tls::VerifyFull) => Some(("tls", "true")),
            (ConnectionKind::Kafka, Tls::Require) => {
                url.query_pairs_mut().append_pair("tls", "true");
                Some(("tls_verify", "ca"))
            }
            // `verify_full` is TLS checked against the web roots (and `ca_cert`); `require` is TLS that accepts any certificate.
            (ConnectionKind::Nats, Tls::Disable) => None,
            (ConnectionKind::Nats, Tls::VerifyFull) => Some(("secure", "true")),
            (ConnectionKind::Nats, Tls::Require) => {
                url.query_pairs_mut().append_pair("secure", "true");
                Some(("tls_verify", "false"))
            }
            (ConnectionKind::Mssql, Tls::Disable) => Some(("encrypt", "false")),
            // `require` encrypts without checking the certificate (SQL Server's own default
            // certificate is self-signed); `verify_full` checks it against the OS trust store.
            (ConnectionKind::Mssql, Tls::Require) => {
                url.query_pairs_mut().append_pair("encrypt", "true");
                Some(("trustServerCertificate", "true"))
            }
            (ConnectionKind::Mssql, Tls::VerifyFull) => Some(("encrypt", "true")),
            // TCPS checks the certificate against the public roots (and `ca_cert` / `wallet`); the
            // client cannot accept an unchecked one, so `require` is refused like MongoDB's.
            (ConnectionKind::Oracle, Tls::Disable) => None,
            (ConnectionKind::Oracle, Tls::VerifyFull) => Some(("tls", "true")),
            (ConnectionKind::Oracle, Tls::Require) => {
                return Err("Oracle `options.tls` is `disable` or `verify_full`: `require` would accept any certificate (a private CA goes in the `ca_cert` URI parameter)".into())
            }
            // Same as Oracle: the driver checks the certificate (`ca_cert` for a private CA).
            (ConnectionKind::Db2, Tls::Disable) => None,
            (ConnectionKind::Db2, Tls::VerifyFull) => Some(("tls", "true")),
            (ConnectionKind::Db2, Tls::Require) => {
                return Err("Db2 `options.tls` is `disable` or `verify_full`: `require` would accept any certificate (a private CA goes in the `ca_cert` URI parameter)".into())
            }
            // No TLS in the wire protocol: encryption is the `wire_crypt` URI option.
            (ConnectionKind::Firebird, Tls::Disable) => None,
            (ConnectionKind::Firebird, _) => {
                return Err("Firebird has no TLS: leave `options.tls` out (wire encryption is the `wire_crypt` URI option)".into())
            }
            (ConnectionKind::Sqlite | ConnectionKind::Duckdb, _) => None,
        };
        if let Some((key, value)) = pair {
            url.query_pairs_mut().append_pair(key, value);
        }
    }
    records::validate_uri(new.kind, url.as_str())?;
    Ok(url.to_string())
}

/// Whether the userinfo of `uri` holds a password.
fn has_password(uri: &str) -> bool {
    match url::Url::parse(uri) {
        Ok(url) => url.password().is_some(),
        // A list of hosts with ports is no URL to the `url` crate: the authority is cut as text.
        Err(_) => {
            let rest = uri.split_once("://").map_or("", |(_, rest)| rest);
            let authority = rest.split(['/', '?']).next().unwrap_or_default();
            authority.rsplit_once('@').is_some_and(|(userinfo, _)| userinfo.contains(':'))
        }
    }
}

fn from_uri(kind: ConnectionKind, uri: &str) -> Result<String, String> {
    let uri = records::normalize_uri_scheme(&check_text("uri", uri, URI_MAX_CHARS)?);
    if uri.chars().any(char::is_whitespace) {
        return Err("`uri` has a blank in it".into());
    }
    if kind.is_file_database() {
        let scheme = format!("{}://", kind.expected_scheme());
        let path = uri
            .get(..scheme.len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(&scheme))
            .map(|_| &uri[scheme.len()..])
            .ok_or_else(|| format!("the {} `uri` must start with {scheme}", file_label(kind)))?;
        return file_uri(kind, path);
    }
    if uri.contains('#') {
        return Err("`uri` has a fragment (#), which is not accepted".into());
    }
    records::validate_uri(kind, &uri)?;
    if has_password(&uri) {
        return Err("the `uri` has a password in it; leave it out of the `uri` and give it as `password`".into());
    }
    if let Some((_, query)) = uri.split_once('?') {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            let lower = key.to_ascii_lowercase();
            // A NATS credentials file or client key is a sign-in read from this machine: chosen in the app, like a CA.
            // An AWS profile is a sign-in read from this machine too, and an endpoint says where that sign-in is sent.
            let file = lower == "ca_cert"
                || (kind == ConnectionKind::Nats && matches!(lower.as_str(), "creds" | "credentials" | "client_cert" | "client_key"))
                || (kind == ConnectionKind::Dynamodb && matches!(lower.as_str(), "profile" | "endpoint"));
            if file || !records::is_shareable_option(&uri, &lower) {
                let shown: String = key.chars().take(40).collect();
                return Err(format!(
                    "the `uri` option `{shown}` is not accepted here; options are limited to routing and TLS choices ({}), set the rest in the tablex app",
                    SHAREABLE_OPTIONS.iter().filter(|option| **option != "ca_cert").copied().collect::<Vec<_>>().join(", ")
                ));
            }
            if kind == ConnectionKind::Nats && lower == "servers" && value.contains('@') {
                return Err("`servers` lists host:port only; the sign-in is that of the `uri`, its secret given as `password`".into());
            }
        }
    }
    // A DynamoDB address without an access key signs in with the AWS profile or environment of this computer.
    if kind == ConnectionKind::Dynamodb && !names_key_and_region(&uri) {
        return Err("a DynamoDB `uri` names the access key id and the region, such as dynamodb://ACCESS_KEY_ID@eu-west-1, with the secret access key as `password`; a sign-in from this computer's AWS files or environment, and another endpoint, are set up in the tablex app".into());
    }
    records::sanitized_uri(&uri).map(|uri| with_default_tls(kind, uri))
}

fn names_key_and_region(uri: &str) -> bool {
    url::Url::parse(uri).is_ok_and(|url| !url.username().is_empty() && url.host_str().is_some_and(|host| !host.is_empty()))
}

/// `uri` with the TLS option a new connection gets ([`default_tls`]) when the URI makes no TLS
/// choice of its own (any `sslmode`, `ssl-mode`, `ssl` or `secure` option, a socket or a `host=`
/// option counts as one).
fn with_default_tls(kind: ConnectionKind, uri: String) -> String {
    let Ok(mut url) = url::Url::parse(&uri) else {
        return uri;
    };
    let Some(host) = url.host_str() else {
        return uri;
    };
    let chosen = url.query_pairs().any(|(key, _)| {
        matches!(key.to_ascii_lowercase().as_str(), "sslmode" | "ssl-mode" | "ssl" | "secure" | "socket" | "host" | "require_ssl")
    }) || url.scheme() == "https";
    let pair = match (default_tls(kind, host, url.port()), kind) {
        (Some(_), ConnectionKind::Postgres) => ("sslmode", "require"),
        (Some(_), ConnectionKind::Mysql | ConnectionKind::Mariadb) => ("ssl-mode", "REQUIRED"),
        (Some(_), ConnectionKind::Clickhouse | ConnectionKind::Trino) => ("secure", "true"),
        _ => return uri,
    };
    if chosen {
        return uri;
    }
    url.query_pairs_mut().append_pair(pair.0, pair.1);
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "7b1d3f0e-3a55-4d8e-9a54-0c6f2f4e9a11";

    fn new(kind: ConnectionKind) -> NewConnection {
        NewConnection {
            name: "local-pg".into(),
            kind,
            uri: None,
            host: None,
            port: None,
            database: None,
            user: None,
            path: None,
            tls: None,
            connection_type: "development".into(),
        }
    }

    fn fields(kind: ConnectionKind) -> NewConnection {
        NewConnection {
            host: Some("db.local".into()),
            port: Some(5432),
            database: Some("shop".into()),
            user: Some("app".into()),
            ..new(kind)
        }
    }

    #[test]
    fn fields_build_the_record_the_dialog_builds() {
        let record = build_record(&fields(ConnectionKind::Postgres), ID, 10.0).unwrap();
        assert_eq!(record.id, "7B1D3F0E-3A55-4D8E-9A54-0C6F2F4E9A11");
        assert_eq!(record.uri, "postgresql://app@db.local:5432/shop?sslmode=require", "a remote host defaults to TLS");
        assert_eq!(record.db_type, "postgresql");
        assert_eq!(record.connection_type, "development");
        assert_eq!((record.network_settings_json.as_str(), record.overrides_json.as_str()), ("{}", ""));
        assert!(!record.save_password && !record.is_pinned);
        assert_eq!((record.created_at, record.updated_at), (10.0, 10.0));
    }

    #[test]
    fn every_kind_gets_its_own_scheme() {
        for (kind, scheme) in [
            (ConnectionKind::Mysql, "mysql"),
            (ConnectionKind::Mariadb, "mariadb"),
            (ConnectionKind::Mongodb, "mongodb"),
            (ConnectionKind::Redis, "redis"),
            (ConnectionKind::Clickhouse, "clickhouse"),
            (ConnectionKind::Mssql, "sqlserver"),
            (ConnectionKind::Oracle, "oracle"),
            (ConnectionKind::Db2, "db2"),
            (ConnectionKind::Firebird, "firebird"),
            (ConnectionKind::Trino, "trino"),
            (ConnectionKind::Cassandra, "cassandra"),
            (ConnectionKind::Elasticsearch, "elasticsearch"),
            (ConnectionKind::Nats, "nats"),
        ] {
            let record = build_record(&fields(kind), ID, 0.0).unwrap();
            assert!(record.uri.starts_with(&format!("{scheme}://app@db.local:5432/shop")), "{}", record.uri);
        }
        let kafka = build_record(&NewConnection { user: None, ..fields(ConnectionKind::Kafka) }, ID, 0.0).unwrap();
        assert!(kafka.uri.starts_with("kafka://db.local:5432/shop"), "{}", kafka.uri);
    }

    #[test]
    fn a_kafka_user_needs_the_uri_that_names_its_mechanism() {
        let error = build_record(&fields(ConnectionKind::Kafka), ID, 0.0).unwrap_err();
        assert!(error.contains("sasl=scram-sha-256") && error.contains("`uri`"), "{error}");
        // Without a user the fields are enough; with one the URI is.
        let anonymous = NewConnection { user: None, database: None, ..fields(ConnectionKind::Kafka) };
        assert_eq!(build_record(&anonymous, ID, 0.0).unwrap().uri, "kafka://db.local:5432");
        let mut input = new(ConnectionKind::Kafka);
        input.uri = Some("kafka://app@b1.example.com:9092,b2.example.com:9093?sasl=scram-sha-512&tls=true".into());
        assert_eq!(build_record(&input, ID, 0.0).unwrap().uri, input.uri.clone().unwrap());
    }

    #[test]
    fn a_user_with_special_characters_is_encoded() {
        let mut input = fields(ConnectionKind::Postgres);
        input.user = Some("a b@c".into());
        let record = build_record(&input, ID, 0.0).unwrap();
        assert!(record.uri.starts_with("postgresql://a%20b%40c@db.local"), "{}", record.uri);
    }

    #[test]
    fn tls_is_written_the_way_the_dialog_writes_it() {
        let with = |kind, tls| build_record(&NewConnection { tls: Some(tls), ..fields(kind) }, ID, 0.0).map(|r| r.uri);
        assert!(with(ConnectionKind::Postgres, Tls::VerifyFull).unwrap().ends_with("?sslmode=verify-full"));
        assert!(with(ConnectionKind::Mysql, Tls::Require).unwrap().ends_with("?ssl-mode=REQUIRED"));
        assert!(with(ConnectionKind::Mongodb, Tls::Disable).unwrap().ends_with("?tls=false"));
        assert!(with(ConnectionKind::Redis, Tls::Require).unwrap().starts_with("rediss://"));
        assert!(with(ConnectionKind::Clickhouse, Tls::Require).unwrap().ends_with("?secure=true"));
        assert!(with(ConnectionKind::Trino, Tls::VerifyFull).unwrap().ends_with("?secure=true"));
        assert!(!with(ConnectionKind::Trino, Tls::Disable).unwrap().contains("secure"));
        assert!(with(ConnectionKind::Cassandra, Tls::VerifyFull).unwrap().ends_with("?tls=true"));
        assert!(with(ConnectionKind::Cassandra, Tls::Require).unwrap().ends_with("?tls=true&tls_verify=ca"));
        assert!(!with(ConnectionKind::Cassandra, Tls::Disable).unwrap().contains("tls"));
        assert!(with(ConnectionKind::Elasticsearch, Tls::VerifyFull).unwrap().ends_with("?secure=true"));
        assert!(with(ConnectionKind::Elasticsearch, Tls::Require).unwrap().ends_with("?secure=true&tls_verify=false"));
        assert!(!with(ConnectionKind::Elasticsearch, Tls::Disable).unwrap().contains("secure"));
        assert!(with(ConnectionKind::Nats, Tls::VerifyFull).unwrap().ends_with("?secure=true"));
        assert!(with(ConnectionKind::Nats, Tls::Require).unwrap().ends_with("?secure=true&tls_verify=false"));
        assert!(!with(ConnectionKind::Nats, Tls::Disable).unwrap().contains("secure"));
        let kafka = |tls| build_record(&NewConnection { tls: Some(tls), user: None, ..fields(ConnectionKind::Kafka) }, ID, 0.0).map(|r| r.uri);
        assert!(kafka(Tls::VerifyFull).unwrap().ends_with("?tls=true"));
        assert!(kafka(Tls::Require).unwrap().ends_with("?tls=true&tls_verify=ca"));
        assert!(!kafka(Tls::Disable).unwrap().contains("tls"));
        assert!(with(ConnectionKind::Mssql, Tls::Disable).unwrap().ends_with("?encrypt=false"));
        assert!(with(ConnectionKind::Mssql, Tls::Require).unwrap().ends_with("?encrypt=true&trustServerCertificate=true"));
        assert!(with(ConnectionKind::Mssql, Tls::VerifyFull).unwrap().ends_with("?encrypt=true"));
        assert!(with(ConnectionKind::Mongodb, Tls::Require).unwrap_err().contains("any certificate"));
        let mut sqlite = new(ConnectionKind::Sqlite);
        sqlite.path = Some("/tmp/shop.db".into());
        sqlite.tls = Some(Tls::Require);
        assert!(build_record(&sqlite, ID, 0.0).is_err());
    }

    #[test]
    fn sqlite_takes_an_absolute_path() {
        // Absolute on every OS (`/tmp/shop.db` has no drive on Windows).
        let path = std::env::temp_dir().join("shop.db").to_string_lossy().into_owned();
        let mut input = new(ConnectionKind::Sqlite);
        input.path = Some(path.clone());
        assert_eq!(build_record(&input, ID, 0.0).unwrap().uri, format!("sqlite://{path}"));
        input.path = Some("shop.db".into());
        assert!(build_record(&input, ID, 0.0).unwrap_err().contains("absolute"));
        let mut by_uri = new(ConnectionKind::Sqlite);
        by_uri.uri = Some(format!("SQLITE://{path}"));
        assert_eq!(build_record(&by_uri, ID, 0.0).unwrap().uri, format!("sqlite://{path}"));
        by_uri.uri = Some("postgresql://h/db".into());
        assert!(build_record(&by_uri, ID, 0.0).is_err());
    }

    #[test]
    fn duckdb_takes_an_absolute_path_like_sqlite() {
        let path = std::env::temp_dir().join("shop.duckdb").to_string_lossy().into_owned();
        let mut input = new(ConnectionKind::Duckdb);
        input.path = Some(path.clone());
        let record = build_record(&input, ID, 0.0).unwrap();
        assert_eq!((record.uri.as_str(), record.db_type.as_str()), (format!("duckdb://{path}").as_str(), "duckdb"));
        input.path = Some("shop.duckdb".into());
        assert!(build_record(&input, ID, 0.0).unwrap_err().contains("DuckDB"));
        input.path = None;
        input.host = Some("db.local".into());
        assert!(build_record(&input, ID, 0.0).unwrap_err().contains("only `path`"));
        let mut by_uri = new(ConnectionKind::Duckdb);
        by_uri.uri = Some(format!("DUCKDB://{path}"));
        assert_eq!(build_record(&by_uri, ID, 0.0).unwrap().uri, format!("duckdb://{path}"));
        by_uri.uri = Some(format!("sqlite://{path}"));
        assert!(build_record(&by_uri, ID, 0.0).is_err());
    }

    #[test]
    fn a_uri_is_normalised_and_checked_against_the_kind() {
        let mut input = new(ConnectionKind::Postgres);
        input.uri = Some("POSTGRESQL://app@db.local:5432/shop?sslmode=require".into());
        assert_eq!(build_record(&input, ID, 0.0).unwrap().uri, "postgresql://app@db.local:5432/shop?sslmode=require");
        input.uri = Some("mysql://app@db.local/shop".into());
        assert!(build_record(&input, ID, 0.0).unwrap_err().contains("does not match"));
        input.uri = Some("not a uri".into());
        assert!(build_record(&input, ID, 0.0).is_err());
    }

    #[test]
    fn a_password_in_the_uri_is_refused_and_not_echoed() {
        for (kind, uri) in [
            (ConnectionKind::Postgres, "postgresql://app:hunter2-secret@db.local/shop"),
            (ConnectionKind::Mongodb, "mongodb://app:hunter2-secret@db.local,db2.local/shop"),
            (ConnectionKind::Kafka, "kafka://app:hunter2-secret@b1.local:9092,b2.local:9092?sasl=plain"),
            (ConnectionKind::Cassandra, "cassandra://app:hunter2-secret@c1.local:9042,c2.local:9042/shop"),
            (ConnectionKind::Mongodb, "mongodb://app:hunter2-secret@m1.local:27017,m2.local:27017/shop"),
        ] {
            let mut input = new(kind);
            input.uri = Some(uri.into());
            let error = build_record(&input, ID, 0.0).unwrap_err();
            assert!(error.contains("password") && !error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn only_routing_options_and_no_fragment_are_accepted_in_a_uri() {
        let mut input = new(ConnectionKind::Postgres);
        for uri in [
            "postgresql://db.local/shop?sslrootcert=/etc/ca.pem",
            "postgresql://db.local/shop?password=hunter2",
            "postgresql://db.local/shop#frag",
            "clickhouse://db.local/shop?ca_cert=/etc/ca.pem",
        ] {
            input.kind = if uri.starts_with("click") { ConnectionKind::Clickhouse } else { ConnectionKind::Postgres };
            input.uri = Some(uri.into());
            let error = build_record(&input, ID, 0.0).unwrap_err();
            assert!(!error.contains("hunter2"), "{error}");
        }
        input.kind = ConnectionKind::Mongodb;
        input.uri = Some("mongodb+srv://app@cluster.local/shop?authSource=admin&tls=true".into());
        assert!(build_record(&input, ID, 0.0).is_ok());
    }

    #[test]
    fn a_nats_uri_takes_its_sign_in_mode_and_no_file_or_secret() {
        let add = |uri: &str| build_record(&NewConnection { uri: Some(uri.into()), ..new(ConnectionKind::Nats) }, ID, 0.0).map(|record| record.uri);
        let uri = "nats://h:4222?auth=token&tls_first=true&discover=false&tls_server_name=n.example.com&name=x&servers=b:4222";
        assert!(add(uri).unwrap().contains("auth=token"));
        for uri in ["nats://h?auth=creds&creds=/home/a.creds", "nats://h?client_cert=/c.pem", "nats://h?ca_cert=/ca.pem"] {
            assert!(add(uri).unwrap_err().contains("not accepted"), "{uri}");
        }
        let error = add("nats://h?servers=u:hunter2@h2").unwrap_err();
        assert!(!error.contains("hunter2"), "{error}");
        // The options are a NATS matter.
        assert!(build_record(&NewConnection { uri: Some("redis://h?auth=token".into()), ..new(ConnectionKind::Redis) }, ID, 0.0).is_err());
    }

    #[test]
    fn bad_input_is_refused_with_a_reason() {
        let bad = |change: &dyn Fn(&mut NewConnection)| {
            let mut input = fields(ConnectionKind::Postgres);
            change(&mut input);
            build_record(&input, ID, 0.0).unwrap_err()
        };
        assert!(bad(&|i| i.name = "  ".into()).contains("empty"));
        assert!(bad(&|i| i.name = "x".repeat(129)).contains("longer"));
        assert!(bad(&|i| i.name = "a\nb".into()).contains("line break"));
        assert!(bad(&|i| i.port = Some(0)).contains("1 and 65535"));
        assert!(bad(&|i| i.port = Some(70_000)).contains("1 and 65535"));
        assert!(bad(&|i| i.port = Some(-1)).contains("1 and 65535"));
        assert!(bad(&|i| i.host = Some("db.local/evil".into())).contains("host"));
        assert!(bad(&|i| i.host = Some("user@db.local".into())).contains("host"));
        assert!(bad(&|i| i.host = Some(" ".into())).contains("empty"));
        assert!(bad(&|i| i.path = Some("/tmp/x.db".into())).contains("SQLite"));
        assert!(bad(&|i| i.uri = Some("postgresql://h/db".into())).contains("not both"));
        assert!(bad(&|i| *i = new(ConnectionKind::Postgres)).contains("`uri`"));
    }

    #[test]
    fn a_new_connection_to_a_remote_host_defaults_to_tls_and_one_to_this_machine_does_not() {
        let uri = |kind, host: &str, port, tls| {
            let input = NewConnection { host: Some(host.into()), port, tls, ..new(kind) };
            build_record(&input, ID, 0.0).unwrap().uri
        };
        assert!(uri(ConnectionKind::Postgres, "db.example.com", None, None).ends_with("?sslmode=require"));
        assert!(uri(ConnectionKind::Mysql, "db.example.com", None, None).ends_with("?ssl-mode=REQUIRED"));
        assert!(uri(ConnectionKind::Mariadb, "10.1.2.3", Some(3306), None).ends_with("?ssl-mode=REQUIRED"));
        assert!(uri(ConnectionKind::Clickhouse, "ch.example.com", Some(8443), None).ends_with("?secure=true"));
        // No TLS convention fits these: the driver's default stays.
        assert!(!uri(ConnectionKind::Clickhouse, "ch.example.com", Some(8123), None).contains("secure"));
        assert!(uri(ConnectionKind::Trino, "trino.example.com", Some(443), None).ends_with("?secure=true"));
        assert!(!uri(ConnectionKind::Trino, "trino.example.com", Some(8080), None).contains("secure"));
        assert!(uri(ConnectionKind::Redis, "cache.example.com", None, None).starts_with("redis://"));
        assert!(!uri(ConnectionKind::Mongodb, "db.example.com", None, None).contains("tls"));
        for local in ["localhost", "LOCALHOST", "127.0.0.1", "127.9.9.9", "[::1]"] {
            let text = uri(ConnectionKind::Postgres, local, None, None);
            assert!(!text.contains("sslmode"), "{local}: {text}");
        }
        // A socket directory (an absolute path as a host) is this machine too.
        assert!(is_local_host("/var/run/postgresql") && !is_local_host("db.example.com"));
        // No host is the drivers' local default, so no remote-host TLS default either.
        assert!(is_local_host("") && is_local_host("  ") && default_tls(ConnectionKind::Postgres, "", None).is_none());
        // An explicit choice, even `disable`, is the caller's.
        assert!(uri(ConnectionKind::Postgres, "db.example.com", None, Some(Tls::Disable)).ends_with("?sslmode=disable"));
        assert!(uri(ConnectionKind::Postgres, "db.example.com", None, Some(Tls::VerifyFull)).ends_with("?sslmode=verify-full"));
    }

    #[test]
    fn a_uri_without_a_tls_choice_gets_the_default_and_one_with_a_choice_keeps_it() {
        let uri = |kind, text: &str| {
            let input = NewConnection { uri: Some(text.into()), ..new(kind) };
            build_record(&input, ID, 0.0).unwrap().uri
        };
        assert!(uri(ConnectionKind::Postgres, "postgresql://app@db.example.com/shop").ends_with("/shop?sslmode=require"));
        assert!(uri(ConnectionKind::Mysql, "mysql://app@db.example.com/shop").ends_with("?ssl-mode=REQUIRED"));
        assert_eq!(uri(ConnectionKind::Postgres, "postgresql://app@db.example.com/shop?sslmode=prefer"), "postgresql://app@db.example.com/shop?sslmode=prefer");
        assert_eq!(uri(ConnectionKind::Mysql, "mysql://app@db.example.com/shop?ssl-mode=DISABLED"), "mysql://app@db.example.com/shop?ssl-mode=DISABLED");
        assert!(!uri(ConnectionKind::Postgres, "postgresql://app@localhost/shop").contains("sslmode"));
    }

    #[test]
    fn an_agent_may_only_add_an_existing_database_file_outside_the_tablex_folders() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shop.db");
        let missing = dir.path().join("missing.db");
        std::fs::write(&file, b"").unwrap();
        let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
        assert!(check_database_file_outside(&path(&file), &[]).is_ok());
        let error = check_database_file_outside(&path(&missing), &[]).unwrap_err();
        assert!(error.contains("does not exist"), "{error}");
        assert!(!missing.exists(), "checking creates nothing");
        assert!(check_database_file_outside(&path(dir.path()), &[]).unwrap_err().contains("not a database file"));
        // Inside a tablex folder, also through a symlink.
        let owned = [dir.path().to_path_buf()];
        let error = check_database_file_outside(&path(&file), &owned).unwrap_err();
        assert!(error.contains("tablex's own data folder"), "{error}");
        let outside = tempfile::tempdir().unwrap();
        assert!(check_database_file_outside(&path(&file), &[outside.path().to_path_buf()]).is_ok());
        #[cfg(unix)]
        {
            let link = outside.path().join("link.db");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(check_database_file_outside(&path(&link), &owned).is_err(), "a symlink is followed");
        }
    }

    #[test]
    fn two_uris_of_one_server_have_one_address_whatever_the_database_user_or_spelling() {
        let key = address_key("postgresql://app@db.example.com:5432/shop?sslmode=require");
        assert_eq!(key, "db.example.com:5432");
        assert_eq!(key, address_key("postgresql://other@DB.example.com/reports"));
        assert_ne!(key, address_key("postgresql://app@db.example.com:5433/shop"));
        assert_ne!(key, address_key("mysql://app@db.example.com/shop"), "another default port");
        // Trino: 8080, or 443 with TLS (the driver's defaults).
        let trino = address_key("trino://u@trino.example.com/tpch");
        assert_eq!(trino, "trino.example.com:8080");
        assert_eq!(trino, address_key("trino://u@trino.example.com:8080/hive?secure=false"));
        assert_eq!(address_key("trino://u@trino.example.com/tpch?secure=true"), "trino.example.com:443");
        assert_eq!(address_key("trino://u@trino.example.com/tpch?ssl=TRUE"), address_key("trino://u@trino.example.com:443/hive?secure=true"));
        assert_ne!(address_key("trino://u@trino.example.com/tpch?secure=true"), trino);
        // Cassandra: 9042; a list of contact points is told by its text.
        assert_eq!(address_key("cassandra://u@cass.example.com/shop"), address_key("cassandra://v@CASS.example.com:9042/other?consistency=one"));
        assert_ne!(address_key("cassandra://u@cass.example.com/shop"), address_key("cassandra://u@cass.example.com:9043/shop"));
        assert_eq!(address_key("cassandra://u@a:9042,b:9042/shop"), address_key("cassandra://V@A:9042,b:9042/shop"));
        // Elasticsearch and OpenSearch: 9200, whichever scheme and whatever the path prefix.
        assert_eq!(address_key("elasticsearch://u@es.example.com/search"), address_key("elasticsearch://v@ES.example.com:9200?secure=true"));
        assert_ne!(address_key("elasticsearch://u@es.example.com"), address_key("elasticsearch://u@es.example.com:9201"));
        assert_eq!(address_key("opensearch://u@es.example.com"), "es.example.com:9200");
        // DynamoDB: the authority is a region; the server is its service, or the endpoint.
        assert_eq!(address_key("dynamodb://AKID@eu-west-1"), "dynamodb.eu-west-1.amazonaws.com:443");
        assert_eq!(address_key("dynamodb://eu-west-1?profile=a"), address_key("dynamodb://AKID@EU-WEST-1"));
        assert_ne!(address_key("dynamodb://AKID@eu-west-1"), address_key("dynamodb://AKID@cn-north-1"));
        assert_eq!(address_key("dynamodb://AKID@us-east-1?endpoint=http%3A%2F%2Flocalhost%3A8000"), "localhost:8000");
        assert_eq!(servers_of("dynamodb://AKID@us-east-1?endpoint=http://127.0.0.1:8000"), [("localhost".to_owned(), 8000)]);
        // Kafka: 9092; the bootstrap servers as a list.
        assert_eq!(address_key("kafka://u@b1.example.com"), address_key("kafka://v@B1.example.com:9092?sasl=plain"));
        assert_eq!(address_key("kafka://u@b1:9092,b2.?tls=true"), "b1:9092,b2:9092");
        assert_ne!(address_key("kafka://b1,b2"), address_key("kafka://b1,b2:9093"));
        // NATS: 4222.
        assert_eq!(address_key("nats://u@n.example.com"), address_key("nats://v@N.example.com:4222?auth=password"));
        assert_eq!(address_key("postgresql://u@localhost/x"), address_key("postgresql://u@127.0.0.1:5432/y"));
        // A trailing root dot and the letter case are the same name.
        assert_eq!(key, address_key("postgresql://app@db.example.com.:5432/shop"));
        assert_eq!(key, address_key("postgresql://app@DB.Example.COM./other"));
        assert_ne!(key, address_key("postgresql://app@db2.example.com./shop"));
        assert_eq!(address_key("postgresql://u@[::1]/x"), address_key("postgresql://u@localhost/y"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.db");
        std::fs::write(&file, b"").unwrap();
        let direct = address_key(&format!("sqlite://{}", file.display()));
        let around = address_key(&format!("sqlite://{}/../{}/a.db", file.parent().unwrap().display(), file.parent().unwrap().file_name().unwrap().to_string_lossy()));
        assert_eq!(direct, around, "`..` does not make another file");
        assert!(direct.starts_with("file:"));
    }

    #[test]
    fn a_password_is_checked_not_judged() {
        assert!(check_password("").is_err());
        assert!(check_password("a\0b").is_err());
        assert!(check_password(&"x".repeat(1025)).is_err());
        assert!(check_password("p@ss/w0rd:Zq81").is_ok());
    }

    #[test]
    fn a_user_and_a_database_with_a_percent_sign_are_written_so_they_read_back_as_typed() {
        let uri = from_fields(&NewConnection {
            user: Some("a%41".into()),
            database: Some("d%42".into()),
            tls: Some(Tls::Disable),
            ..fields(ConnectionKind::Postgres)
        })
        .unwrap();
        assert!(uri.starts_with("postgresql://a%2541@db.local:5432/d%2542"), "{uri}");
    }

    #[test]
    fn a_dynamodb_connection_takes_a_uri_without_secrets_or_sign_ins_of_this_machine() {
        let add = |uri: &str| build_record(&NewConnection { uri: Some(uri.into()), ..new(ConnectionKind::Dynamodb) }, ID, 0.0).map(|record| record.uri);
        assert_eq!(add("dynamodb://AKIDEXAMPLE@eu-west-1").unwrap(), "dynamodb://AKIDEXAMPLE@eu-west-1");
        for uri in [
            "dynamodb://AKID:hunter2@eu-west-1",
            "dynamodb://AKID@eu-west-1?session_token=hunter2",
            "dynamodb://eu-west-1?profile=work",
            "dynamodb://AKID@eu-west-1?PROFILE=work",
            "dynamodb://AKID@eu-west-1?endpoint=https://example.com",
            "dynamodb://AKID@eu-west-1?Endpoint=https%3A%2F%2Fexample.com",
            "dynamodb://AKID@eu-west-1?end%70oint=https://example.com",
            "dynamodb://AKID:12/hunter2@eu-west-1",
            // Without a key the connection would sign in with this computer's AWS profile or environment.
            "dynamodb://eu-west-1",
            "dynamodb://@eu-west-1",
            "dynamodb://AKID@",
        ] {
            let error = add(uri).unwrap_err();
            assert!(!error.contains("hunter2"), "{uri}: {error}");
        }
        assert!(build_record(&fields(ConnectionKind::Dynamodb), ID, 0.0).unwrap_err().contains("region"));
    }
}

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn the_port_nobody_wrote_follows_the_scheme_and_its_tls_options() {
        for (uri, port) in [
            ("clickhouse://h.example.com", 8123),
            ("clickhouse://h.example.com?secure=true", 8443),
            ("clickhouse://h.example.com?ssl=true&secure=false", 8123),
            ("http://h.example.com", 80),
            ("https://h.example.com", 443),
            ("trino://h.example.com", 8080),
            ("trino://u@h.example.com/tpch?ssl=1", 443),
            ("TRINO://u@h.example.com/tpch?secure=TRUE", 443),
            // Not the driver's option: its names are lowercase.
            ("trino://u@h.example.com/tpch?SSL=1", 8080),
            ("clickhouse://h.example.com?Secure=true", 8123),
            ("elasticsearch://h.example.com?secure=true", 9200),
            ("redis://h.example.com?mode=sentinel&master=m", 26379),
        ] {
            assert_eq!(default_port(uri), port, "{uri}");
            assert_eq!(servers_of(uri), [("h.example.com".to_owned(), port)], "{uri}");
            if !uri.starts_with("redis") {
                assert_eq!(address_key(uri), format!("h.example.com:{port}"), "{uri}");
            }
        }
    }

    fn servers(uri: &str) -> Vec<String> {
        servers_of(uri).into_iter().map(|(host, port)| format!("{host} {port}")).collect()
    }

    #[test]
    fn postgresql_options_name_the_server_as_the_driver_dials_it() {
        for (uri, expected) in [
            ("postgresql:///shop?user=app&host=db.example.com", vec!["db.example.com 5432"]),
            ("postgresql:///shop?user=app&host=db.example.com&port=6432", vec!["db.example.com 6432"]),
            // A port written with the host is its own; a `port=` beside one host would be one too many.
            ("postgresql://app@db.example.com:7000/shop?host=b.example.com", vec!["db.example.com 7000", "b.example.com 7000"]),
            ("postgresql://app@db.example.com/shop?host=b.example.com", vec!["db.example.com 5432", "b.example.com 5432"]),
            ("postgresql:///shop?user=app&host=a.example.com&host=b.example.com&port=1&port=2", vec!["a.example.com 1", "b.example.com 2"]),
            ("postgresql:///shop?host=a.example.com&host=b.example.com&port=6432", vec!["a.example.com 6432", "b.example.com 6432"]),
            ("postgresql:///shop?host=a.example.com&host=b.example.com&port=1,", vec!["a.example.com 1", "b.example.com 5432"]),
            ("postgresql:///shop?host=db.example.com&hostaddr=10.0.0.9", vec!["10.0.0.9 5432"]),
            ("postgresql://app@db.example.com:6432/shop?hostaddr=10.0.0.9", vec!["10.0.0.9 6432"]),
            // An `@` in an option is the driver's to read, as long as the user's came first.
            ("postgresql://app@db.example.com/shop?hostaddr=10.0.0.9&application_name=me@laptop", vec!["10.0.0.9 5432"]),
            ("postgresql:///shop?hostaddr=10.0.0.9&sslmode=disable", vec!["10.0.0.9 5432"]),
            ("postgresql://app@a.example.com:1,b.example.com/shop", vec!["a.example.com 1", "b.example.com 5432"]),
            ("postgresql:///shop?host=%2Fvar%2Frun%2Fpostgresql&port=5433", vec!["localhost 5433"]),
        ] {
            assert_eq!(driver_refusal(uri), None, "{uri}");
            assert_eq!(servers(uri), expected, "{uri}");
        }
    }

    #[test]
    fn a_postgresql_address_the_driver_refuses_is_read_every_way() {
        for (uri, why, written) in [
            // The authority's host already has a port of its own, so `port=` is a second one.
            ("postgresql://app@db.example.com/shop?port=6432", "number of ports", vec!["db.example.com 6432"]),
            ("postgresql://app@db.example.com:7000/shop?port=6432", "number of ports", vec!["db.example.com 7000", "db.example.com 6432"]),
            ("postgresql:///shop?host=db.example.com&port=1,2", "number of ports", vec!["db.example.com 1", "db.example.com 2"]),
            ("postgresql:///shop?hostaddr=10.0.0.9", "needs sslmode=disable", vec!["10.0.0.9 5432"]),
            ("postgresql://app@db.example.com/shop?host=b.example.com&hostaddr=10.0.0.9", "addresses", vec!["db.example.com 5432", "b.example.com 5432", "10.0.0.9 5432"]),
            ("postgresql://app@db.example.com/shop?hostaddr=nowhere", "not an IP address", vec!["db.example.com 5432", "nowhere 5432"]),
            ("postgresql://app@db.example.com/shop?HostAddr=10.0.0.9", "does not know", vec!["db.example.com 5432", "10.0.0.9 5432"]),
            ("postgresql://db.example.com/shop?application_name=me@laptop", "%40", vec!["db.example.com 5432"]),
        ] {
            let reason = driver_refusal(uri).unwrap_or_else(|| panic!("{uri} is taken"));
            assert!(reason.contains(why), "{uri}: {reason}");
            assert_eq!(servers(uri), written, "{uri}");
        }
        #[cfg(unix)]
        assert!(driver_refusal("postgresql:///shop?host=a.example.com,b.example.com").is_some_and(|why| why.contains("does not split")));
        // No host at all: the driver refuses it, and there is nothing to name.
        assert!(driver_refusal("postgresql:///shop").is_some() && servers("postgresql:///shop").is_empty());
        assert_eq!(driver_refusal("mysql://db.example.com/shop?port=1"), None);
    }

    #[test]
    fn a_hostaddr_leaves_the_name_behind_it() {
        assert_eq!(names_behind("postgresql://app@db.example.com/shop?hostaddr=10.0.0.9"), [("db.example.com".to_owned(), 5432, "10.0.0.9".to_owned())]);
        assert!(names_behind("postgresql://app@db.example.com/shop").is_empty());
        assert!(names_behind("mysql://db.example.com/shop").is_empty());
    }

    #[test]
    fn a_new_connection_is_held_to_one_of_the_same_server_on_either_default_port() {
        for (one, other) in [
            // TLS turned on or off keeps the server.
            ("clickhouse://ch.example.com", "clickhouse://ch.example.com?secure=true"),
            ("clickhouse://ch.example.com", "http://ch.example.com"),
            ("clickhouse://ch.example.com:8123", "https://CH.example.com./db"),
            ("http://ch.example.com:80", "clickhouse://ch.example.com:8443?ssl=1"),
            ("trino://t.example.com/tpch", "trino://t.example.com/tpch?secure=true"),
            ("trino://t.example.com:8080", "trino://t.example.com:443?secure=true"),
            ("redis://s.example.com?mode=sentinel&master=m", "redis://s.example.com"),
            ("elasticsearch://es.example.com", "opensearch://es.example.com:9200?secure=true"),
            // The options of PostgreSQL, against a plain address of the same server.
            ("postgresql:///shop?user=app&host=db.example.com&port=6432", "postgresql://db.example.com:6432/x"),
            ("postgresql://db.example.com/shop?hostaddr=10.0.0.9", "postgresql://db.example.com/x"),
            ("postgresql://db.example.com/shop?hostaddr=10.0.0.9", "postgresql://10.0.0.9/x"),
            ("postgresql:///shop?host=db.example.com&hostaddr=10.0.0.9", "postgresql://db.example.com/x"),
            ("postgresql:///shop?host=a.example.com,b.example.com", "postgresql://b.example.com/x"),
            // One member of a list is one of its servers.
            ("mongodb://a.example.com,b.example.com/shop", "mongodb://b.example.com/x"),
            ("cassandra://a.example.com,b.example.com/k", "cassandra://b.example.com/k"),
        ] {
            assert!(same_server(one, other) && same_server(other, one), "{one} and {other}");
        }
        for (one, other) in [
            ("clickhouse://ch.example.com", "clickhouse://ch.example.com:9000"),
            ("clickhouse://ch.example.com:9440?secure=true", "clickhouse://ch.example.com?secure=true"),
            ("clickhouse://ch.example.com", "clickhouse://ch2.example.com"),
            ("trino://t.example.com", "trino://t.example.com:9999"),
            ("postgresql://db.example.com", "postgresql://db.example.com:6432"),
            ("postgresql:///shop?host=db.example.com&port=6432", "postgresql://db.example.com/x"),
            ("mysql://db.example.com", "postgresql://db.example.com"),
            // A default port of one engine is not the default port of another.
            ("redis://localhost:6379", "clickhouse://localhost:8123"),
            ("redis://s.example.com", "clickhouse://s.example.com"),
            ("redis://s.example.com", "trino://s.example.com"),
            ("redis://s.example.com:26379", "clickhouse://s.example.com:8443"),
            ("clickhouse://s.example.com", "trino://s.example.com"),
            ("trino://s.example.com", "http://s.example.com"),
        ] {
            assert!(!same_server(one, other) && !same_server(other, one), "{one} and {other}");
        }
    }

    #[test]
    fn every_server_of_a_uri_is_named_with_its_port() {
        assert_eq!(servers("postgresql://app@DB.example.com./shop"), ["db.example.com 5432"]);
        assert_eq!(servers("mongodb://u@a.example.com:27018,b.example.com/db?replicaSet=r"), ["a.example.com 27018", "b.example.com 27017"]);
        assert_eq!(servers("kafka://u@b1.example.com,b2.example.com:9093?sasl=plain"), ["b1.example.com 9092", "b2.example.com 9093"]);
        assert_eq!(servers("nats://u@n1.example.com?servers=n2.example.com:4333,tls://n3.example.com"), ["n1.example.com 4222", "n2.example.com 4333", "n3.example.com 4222"]);
        assert_eq!(servers("redis://s1.example.com?mode=sentinel&master=m&nodes=s2.example.com"), ["s1.example.com 26379", "s2.example.com 26379"]);
        assert_eq!(servers("redis://:@[::1]:6380/0"), ["localhost 6380"]);
        assert_eq!(servers("sqlserver://sa@127.0.0.1/master"), ["localhost 1433"]);
        assert!(servers("sqlite:///tmp/a.db").is_empty());
    }
}
