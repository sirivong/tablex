//! Saved-connection loading compatible with the Swift app's storage formats:
//! records live in `~/Library/Application Support/tablex/connections.db`
//! (via `engine-storage`), passwords live in the OS credential store (see
//! `credentials`) under the exact service/account identifiers the Swift
//! `ConnectionCredentialStore` writes. This module never persists passwords
//! outside it.

use engine_storage::connection::{self, SavedConnectionRecord};
use uuid::Uuid;

/// Persisted `db_type` values the GPUI shell can drive.
pub const DB_TYPE_POSTGRESQL: &str = "postgresql";
pub const DB_TYPE_SQLITE: &str = "sqlite";
pub const DB_TYPE_MONGODB: &str = "mongodb";
pub const DB_TYPE_MYSQL: &str = "mysql";
pub const DB_TYPE_MARIADB: &str = "mariadb";
pub const DB_TYPE_REDIS: &str = "redis";
pub const DB_TYPE_CLICKHOUSE: &str = "clickhouse";
pub const DB_TYPE_DUCKDB: &str = "duckdb";
pub const DB_TYPE_MSSQL: &str = "mssql";
pub const DB_TYPE_ORACLE: &str = "oracle";
pub const DB_TYPE_DB2: &str = "db2";
pub const DB_TYPE_FIREBIRD: &str = "firebird";
pub const DB_TYPE_TRINO: &str = "trino";
pub const DB_TYPE_CASSANDRA: &str = "cassandra";
pub const DB_TYPE_ELASTICSEARCH: &str = "elasticsearch";
pub const DB_TYPE_KAFKA: &str = "kafka";
pub const DB_TYPE_NATS: &str = "nats";
pub const DB_TYPE_DYNAMODB: &str = "dynamodb";

pub fn missing_password_error() -> String {
    format!(
        "Saved password was not found in {}",
        crate::platform::CREDENTIAL_STORE_LABEL
    )
}

pub fn is_missing_password_error(message: &str) -> bool {
    message.contains(&missing_password_error())
}

/// Whether a connect failure says the server refused the credentials. The drivers report no
/// typed code for it, so this reads their texts (PostgreSQL "password authentication failed",
/// MySQL "Access denied", Redis "WRONGPASS", MongoDB / ClickHouse "authentication failed").
pub fn is_auth_failure(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ["wrongpass", "noauth", "access denied", "unauthorized", "authorization violation", "invalid password", "wrong password", "incorrect password", "invalid username-password"]
        .iter()
        .any(|needle| lower.contains(needle))
        || (lower.contains("authentication")
            && ["fail", "denied", "invalid", "rejected"]
                .iter()
                .any(|needle| lower.contains(needle)))
}

/// [`is_auth_failure`] for a connect of a `kind` connection. DynamoDB says it with AWS error codes: `ExpiredTokenException`
/// and `UnrecognizedClientException` (the API reference's Common Errors: an expired session token, a key or token it does not
/// know) and `SignatureDoesNotMatch` (the signing troubleshooting guide). `InvalidSignatureException` is not on the Common
/// Errors page; it is how DynamoDB spells a signature that does not match, which the driver already handles.
pub fn is_auth_failure_of(kind: ConnectionKind, message: &str) -> bool {
    const AWS: [&str; 4] = ["ExpiredTokenException", "UnrecognizedClientException", "SignatureDoesNotMatch", "InvalidSignatureException"];
    is_auth_failure(message) || kind == ConnectionKind::Dynamodb && AWS.iter().any(|code| message.contains(code))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionKind {
    Postgres,
    Sqlite,
    Mongodb,
    Mysql,
    Mariadb,
    Redis,
    Clickhouse,
    Duckdb,
    Mssql,
    Oracle,
    Db2,
    Firebird,
    Trino,
    Cassandra,
    Elasticsearch,
    Kafka,
    Nats,
    Dynamodb,
}

impl ConnectionKind {
    /// Every kind. The test of the agent tools walks it (a `match` there with no `_` arm fails to
    /// compile when a kind is added and left out).
    pub const ALL: [Self; 18] = [
        Self::Postgres,
        Self::Sqlite,
        Self::Mongodb,
        Self::Mysql,
        Self::Mariadb,
        Self::Redis,
        Self::Clickhouse,
        Self::Duckdb,
        Self::Mssql,
        Self::Oracle,
        Self::Db2,
        Self::Firebird,
        Self::Trino,
        Self::Cassandra,
        Self::Elasticsearch,
        Self::Kafka,
        Self::Nats,
        Self::Dynamodb,
    ];

    pub fn from_persisted(db_type: &str) -> Option<Self> {
        match db_type {
            DB_TYPE_POSTGRESQL => Some(Self::Postgres),
            DB_TYPE_SQLITE => Some(Self::Sqlite),
            DB_TYPE_MONGODB => Some(Self::Mongodb),
            DB_TYPE_MYSQL => Some(Self::Mysql),
            DB_TYPE_MARIADB => Some(Self::Mariadb),
            DB_TYPE_REDIS => Some(Self::Redis),
            DB_TYPE_CLICKHOUSE => Some(Self::Clickhouse),
            DB_TYPE_DUCKDB => Some(Self::Duckdb),
            DB_TYPE_MSSQL => Some(Self::Mssql),
            DB_TYPE_ORACLE => Some(Self::Oracle),
            DB_TYPE_DB2 => Some(Self::Db2),
            DB_TYPE_FIREBIRD => Some(Self::Firebird),
            DB_TYPE_TRINO => Some(Self::Trino),
            DB_TYPE_CASSANDRA => Some(Self::Cassandra),
            DB_TYPE_ELASTICSEARCH => Some(Self::Elasticsearch),
            DB_TYPE_KAFKA => Some(Self::Kafka),
            DB_TYPE_NATS => Some(Self::Nats),
            DB_TYPE_DYNAMODB => Some(Self::Dynamodb),
            _ => None,
        }
    }

    /// The scheme prefix the engine accepts for this kind.
    pub fn expected_scheme(&self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Sqlite => "sqlite",
            Self::Mongodb => "mongodb",
            Self::Mysql => "mysql",
            Self::Mariadb => "mariadb",
            Self::Redis => "redis",
            Self::Clickhouse => "clickhouse",
            Self::Duckdb => "duckdb",
            Self::Mssql => "sqlserver",
            Self::Oracle => "oracle",
            Self::Db2 => "db2",
            Self::Firebird => "firebird",
            Self::Trino => "trino",
            Self::Cassandra => "cassandra",
            Self::Elasticsearch => "elasticsearch",
            Self::Kafka => "kafka",
            Self::Nats => "nats",
            Self::Dynamodb => "dynamodb",
        }
    }

    /// The id of the driver that serves this kind (the installed-driver id and
    /// the `DriverCapabilities::driver` it reports). Differs from
    /// [`Self::expected_scheme`] for PostgreSQL: `postgresql` vs `postgres`.
    pub fn driver_id(&self) -> &'static str {
        match self {
            Self::Postgres => DB_TYPE_POSTGRESQL,
            Self::Sqlite => DB_TYPE_SQLITE,
            Self::Mongodb => DB_TYPE_MONGODB,
            Self::Mysql => DB_TYPE_MYSQL,
            Self::Mariadb => DB_TYPE_MARIADB,
            Self::Redis => DB_TYPE_REDIS,
            Self::Clickhouse => DB_TYPE_CLICKHOUSE,
            Self::Duckdb => DB_TYPE_DUCKDB,
            Self::Mssql => DB_TYPE_MSSQL,
            Self::Oracle => DB_TYPE_ORACLE,
            Self::Db2 => DB_TYPE_DB2,
            Self::Firebird => DB_TYPE_FIREBIRD,
            Self::Trino => DB_TYPE_TRINO,
            Self::Cassandra => DB_TYPE_CASSANDRA,
            Self::Elasticsearch => DB_TYPE_ELASTICSEARCH,
            Self::Kafka => DB_TYPE_KAFKA,
            Self::Nats => DB_TYPE_NATS,
            Self::Dynamodb => DB_TYPE_DYNAMODB,
        }
    }

    pub fn is_supported(&self) -> bool {
        matches!(
            self,
            Self::Postgres
                | Self::Sqlite
                | Self::Mongodb
                | Self::Mysql
                | Self::Mariadb
                | Self::Redis
                | Self::Clickhouse
                | Self::Duckdb
                | Self::Mssql
                | Self::Oracle
                | Self::Db2
                | Self::Firebird
                | Self::Trino
                | Self::Cassandra
                | Self::Elasticsearch
                | Self::Kafka
                | Self::Nats
                | Self::Dynamodb
        )
    }

    /// A database that is a file on disk: no host, user or password, and the rest of its URI is a
    /// path (spaces and `#` in it are part of the name).
    pub fn is_file_database(&self) -> bool {
        matches!(self, Self::Sqlite | Self::Duckdb)
    }

    /// `false` when a staged batch can be left half-applied after a failure
    /// (ClickHouse has no transactions, Trino has none a driver can count on across connectors,
    /// a Cassandra batch is a series of writes that stops at the first failure, a `_bulk` request of Elasticsearch is validated
    /// and not atomic), which the Apply dialog must say.
    pub fn applies_batches_atomically(&self) -> bool {
        !matches!(self, Self::Clickhouse | Self::Trino | Self::Cassandra | Self::Elasticsearch | Self::Nats)
    }
}

/// A saved connection the shell can open, paired with its persisted type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedConnection {
    pub id: Uuid,
    pub name: String,
    pub uri: String,
    pub kind: ConnectionKind,
    pub save_password: bool,
    pub is_pinned: bool,
    /// `true` when the persisted record exists but has an unsupported type
    /// (redis/…). Rendered disabled; never deleted.
    pub disabled: bool,
    /// The connection goes through an SSH tunnel and / or a proxy (read with the record). A
    /// connection flagged like this is never connected without one; settings that cannot be read
    /// count as flagged.
    pub ssh_tunnel: bool,
    /// The database the connection was made for, when it is not the driver's own (TiDB on the
    /// MySQL driver, ...): its quirks and label. `None` for a plain connection of the kind.
    pub preset: Option<&'static crate::preset::Preset>,
}

impl SavedConnection {
    pub fn from_record(record: &SavedConnectionRecord) -> Self {
        Self {
            id: Uuid::parse_str(&record.id).unwrap_or_else(|_| Uuid::nil()),
            name: record.name.clone(),
            uri: record.uri.clone(),
            kind: ConnectionKind::from_persisted(&record.db_type).unwrap_or(ConnectionKind::Sqlite),
            // After "Don't save passwords" no connection uses a saved one: each asks when connecting.
            save_password: record.save_password && crate::key_home::passwords_saved(),
            is_pinned: record.is_pinned,
            disabled: ConnectionKind::from_persisted(&record.db_type)
                .is_none_or(|kind| !kind.is_supported()),
            // A switch that cannot be read is not "off": the connect then fails on it.
            ssh_tunnel: crate::tunnel::ssh::SshSettings::parse(&record.network_settings_json)
                .map_or(true, |settings| settings.routed()),
            preset: crate::preset::of_network_json(&record.network_settings_json),
        }
    }

    /// `true` when this connection's engine has `quirk` (see [`crate::preset::Quirk`]).
    pub fn has_quirk(&self, quirk: crate::preset::Quirk) -> bool {
        self.preset.is_some_and(|preset| preset.has(quirk))
    }

    pub fn matches_id(&self, value: &str) -> bool {
        Uuid::parse_str(value)
            .map(|id| id == self.id)
            .unwrap_or(false)
    }

    /// The connection does not save its password and its URI names a user: the password has to
    /// be typed (a no-user connection, `redis://:@host`, a file database, needs none). A NATS
    /// token or seed is the password of a connection with no user.
    pub fn expects_password(&self) -> bool {
        if self.save_password || self.kind.is_file_database() {
            return false;
        }
        if self.kind == ConnectionKind::Nats
            && url::Url::parse(&self.uri).is_ok_and(|url| url.query_pairs().any(|(key, value)| key.eq_ignore_ascii_case("auth") && (value.eq_ignore_ascii_case("token") || value.eq_ignore_ascii_case("nkey"))))
        {
            return true;
        }
        let Some((_, rest)) = self.uri.split_once("://") else {
            return false;
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        authority
            .rsplit_once('@')
            .is_some_and(|(userinfo, _)| !userinfo.split(':').next().unwrap_or_default().is_empty())
    }
}

/// Every persisted record, in the store's pinned-then-name order. The error is the store's own
/// (a database that is damaged, from a newer tablex, or an old file that cannot be moved in and
/// cannot be used either): a front end says it instead of showing an empty list as if it were true.
pub fn try_load_saved_records() -> Result<Vec<SavedConnectionRecord>, String> {
    connection::list_connections().map_err(|error| error.to_string())
}

/// [`try_load_saved_records`] for a caller with nowhere to say the error: it goes to stderr.
pub fn load_saved_records() -> Vec<SavedConnectionRecord> {
    try_load_saved_records().unwrap_or_else(|error| {
        eprintln!("[tablex] the saved connections could not be read: {error}");
        Vec::new()
    })
}

/// The id as the agent tools and logs show it: a UUID in the canonical lowercase form
/// `SavedConnection::id.to_string()` prints, else the stored text.
pub fn display_connection_id(value: &str) -> String {
    Uuid::parse_str(value)
        .map(|id| id.to_string())
        .unwrap_or_else(|_| value.to_string())
}

pub fn storage_connection_id(value: &str) -> String {
    Uuid::parse_str(value)
        .map(|id| id.to_string().to_ascii_uppercase())
        .unwrap_or_else(|_| value.to_string())
}

/// The scheme (lowercase, with `://`) of a file database's URI, whatever its letter case.
fn file_database_scheme(uri: &str) -> Option<&'static str> {
    ["sqlite://", "duckdb://"].into_iter().find(|scheme| {
        uri.get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    })
}

pub fn normalize_uri_scheme(uri: &str) -> String {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return uri.to_string();
    };
    let normalized = scheme.to_ascii_lowercase();
    if normalized == scheme {
        uri.to_string()
    } else {
        format!("{normalized}://{rest}")
    }
}

/// The query options that carry a password (`?password=...`): the form moves their value into the
/// credential store like the userinfo password, and a saved URI never keeps them.
const PASSWORD_OPTIONS: [&str; 3] = ["password", "passwd", "pwd"];

/// Whether the query option `key` is Oracle's `walletpassword` (the Oracle driver reads the name
/// in any case, with or without the underscore: `wallet_password`).
fn is_wallet_password_key(key: &str) -> bool {
    key.replace('_', "").eq_ignore_ascii_case("walletpassword")
}

/// The query option that carries the password of the Sentinels of a Redis connection
/// (`mode=sentinel`), which is not the one of the data nodes.
const SENTINEL_PASSWORD_OPTION: &str = "sentinel_password";

/// The query option of the session token of temporary DynamoDB keys.
const SESSION_TOKEN_OPTION: &str = "session_token";

/// Whether `key` is the query option of a secret of its own (an Oracle wallet's password, the Sentinels',
/// a DynamoDB session token): a saved URI never keeps it.
fn is_extra_password_key(key: &str) -> bool {
    is_wallet_password_key(key) || key.eq_ignore_ascii_case(SENTINEL_PASSWORD_OPTION) || key.eq_ignore_ascii_case(SESSION_TOKEN_OPTION)
}

/// The query option `name` of the URI, decoded (`None` when it is absent or empty).
fn uri_option(uri: &str, name: &str) -> Option<String> {
    let query = uri.split('#').next()?.split_once('?')?.1;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, value)| !value.is_empty() && key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.into_owned())
}

/// The deployment a Redis URI names besides a single server: `"sentinel"` or `"cluster"` (`mode=`, any case).
pub fn redis_mode_of_uri(uri: &str) -> Option<&'static str> {
    let mode = uri_option(uri, "mode")?;
    ["sentinel", "cluster"].into_iter().find(|name| mode.eq_ignore_ascii_case(name))
}

/// Whether the Redis URI names Sentinels (`mode=sentinel`): only then a Sentinel password means anything.
pub fn uri_has_sentinels(uri: &str) -> bool {
    uri_option(uri, "mode").is_some_and(|mode| mode.eq_ignore_ascii_case("sentinel"))
}

/// The Sentinel password a Redis URI carries as the query option `sentinel_password`, if any: the form
/// moves it into the credential store, and a saved URI never keeps it (see [`sanitized_uri`]).
pub fn sentinel_password_option_of_uri(uri: &str) -> Option<String> {
    uri_option(uri, SENTINEL_PASSWORD_OPTION)
}

/// `uri` with `password` as its Sentinel password option, replacing the one it has.
pub fn with_sentinel_password(uri: &str, password: &str) -> String {
    with_option(uri, SENTINEL_PASSWORD_OPTION, password)
}

/// Whether the DynamoDB URI says its keys are temporary (`session_token=`, with or without a value: a saved URI keeps the
/// option empty, the token is in the credential store).
pub fn uri_has_session_token(uri: &str) -> bool {
    uri.get(..11).is_some_and(|scheme| scheme.eq_ignore_ascii_case("dynamodb://"))
        && uri.split('#').next().and_then(|text| text.split_once('?')).is_some_and(|(_, query)| {
            query.split('&').any(|pair| pair.split_once('=').map_or(pair, |(key, _)| key).eq_ignore_ascii_case(SESSION_TOKEN_OPTION))
        })
}

/// The session token a DynamoDB URI carries as the query option `session_token`, if any.
pub fn session_token_option_of_uri(uri: &str) -> Option<String> {
    uri_option(uri, SESSION_TOKEN_OPTION)
}

/// `uri` with `token` as its session token option, replacing the one it has.
pub fn with_session_token(uri: &str, token: &str) -> String {
    with_option(uri, SESSION_TOKEN_OPTION, token)
}

/// `uri` with the query option `name` set to `value` (form encoded), replacing every one it has.
fn with_option(uri: &str, name: &str, value: &str) -> String {
    let (before_fragment, fragment) = uri.split_once('#').map_or((uri, None), |(a, b)| (a, Some(b)));
    let (base, query) = before_fragment.split_once('?').unwrap_or((before_fragment, ""));
    let mut out = base.to_owned();
    out.push('?');
    for pair in query.split('&').filter(|pair| {
        !pair.is_empty() && !pair.split_once('=').map_or(*pair, |(key, _)| key).eq_ignore_ascii_case(name)
    }) {
        out.push_str(pair);
        out.push('&');
    }
    out.push_str(name);
    out.push('=');
    out.extend(url::form_urlencoded::byte_serialize(value.as_bytes()));
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

/// The value of the URI's query option `name` (any case, `_` ignored), read as the Oracle driver
/// reads it (form decoding). `None` when it is absent or empty.
fn oracle_option_of_uri(uri: &str, name: &str) -> Option<String> {
    let query = uri.split('#').next()?.split_once('?')?.1;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, value)| !value.is_empty() && key.replace('_', "").eq_ignore_ascii_case(name))
        .map(|(_, value)| value.into_owned())
}

/// The wallet password an Oracle URI carries as the query option `walletpassword` (or
/// `wallet_password`), if any: the form moves it into the credential store, and a saved URI never
/// keeps it (see [`sanitized_uri`]).
pub fn wallet_password_option_of_uri(uri: &str) -> Option<String> {
    oracle_option_of_uri(uri, "walletpassword")
}

/// Whether the Oracle URI names a wallet (`wallet=`): only then a wallet password means anything.
pub fn uri_has_wallet(uri: &str) -> bool {
    oracle_option_of_uri(uri, "wallet").is_some()
}

/// `uri` with `password` as its wallet password option (`walletpassword=`), replacing the one it
/// has. The password is form-encoded, as the Oracle driver reads its options.
pub fn with_wallet_password(uri: &str, password: &str) -> String {
    let (before_fragment, fragment) = uri.split_once('#').map_or((uri, None), |(a, b)| (a, Some(b)));
    let (base, query) = before_fragment.split_once('?').unwrap_or((before_fragment, ""));
    let mut out = base.to_owned();
    out.push('?');
    for pair in query.split('&').filter(|pair| !pair.is_empty() && !is_wallet_password_key(pair.split_once('=').map_or(pair, |(key, _)| key))) {
        out.push_str(pair);
        out.push('&');
    }
    out.push_str("walletpassword=");
    out.extend(url::form_urlencoded::byte_serialize(password.as_bytes()));
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

/// `query` (the raw text after `?`) without its password options (an Oracle wallet password too),
/// and the value of the first of the passwords (percent-decoded). The other options keep their
/// exact text.
fn split_password_option(query: &str) -> (String, Option<String>) {
    let mut password = None;
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if is_extra_password_key(key) {
                return false;
            }
            if !PASSWORD_OPTIONS.iter().any(|option| key.eq_ignore_ascii_case(option)) {
                return true;
            }
            if password.is_none() && !value.is_empty() {
                password = Some(percent_encoding::percent_decode_str(value).decode_utf8_lossy().into_owned());
            }
            false
        })
        .collect();
    (kept.join("&"), password)
}

/// The password a URI carries as a query option (`postgres://u@h/db?password=x`), if any. An Elasticsearch or OpenSearch URI's is its
/// API key (`?api_key=...`): the one secret such a connection has besides a password.
pub fn password_option_of_uri(uri: &str) -> Option<String> {
    let query = uri.split('#').next()?.split_once('?')?.1;
    split_password_option(query).1.or_else(|| if is_search_uri(uri) { uri_option(uri, API_KEY_OPTION) } else { None })
}

/// The query option of an Elasticsearch or OpenSearch API key.
const API_KEY_OPTION: &str = "api_key";

/// The driver reads the name of an option decoded (`api%5Fkey` is `api_key`, as `+` is a space), so it is compared decoded.
fn is_api_key_option(key: &str) -> bool {
    url::form_urlencoded::parse(key.as_bytes()).next().is_some_and(|(name, _)| name.eq_ignore_ascii_case(API_KEY_OPTION))
}

/// `elasticsearch://` and `opensearch://`.
fn is_search_uri(uri: &str) -> bool {
    uri.get(..16).is_some_and(|scheme| scheme.eq_ignore_ascii_case("elasticsearch://"))
        || uri.get(..13).is_some_and(|scheme| scheme.eq_ignore_ascii_case("opensearch://"))
}

/// Whether the saved URI of an Elasticsearch or OpenSearch connection says that its secret is an API key (`api_key=` without a value).
pub fn uri_uses_api_key(uri: &str) -> bool {
    is_search_uri(uri)
        && uri.split('#').next().and_then(|text| text.split_once('?')).is_some_and(|(_, query)| {
            query.split('&').any(|pair| is_api_key_option(pair.split_once('=').map_or(pair, |(key, _)| key)))
        })
}

/// `uri` without a password query option (the text is otherwise kept as it is).
fn without_password_option(uri: &str) -> String {
    let (before_fragment, fragment) = uri.split_once('#').map_or((uri, None), |(a, b)| (a, Some(b)));
    let Some((base, query)) = before_fragment.split_once('?') else {
        return uri.to_owned();
    };
    let (mut kept, password) = split_password_option(query);
    // Elasticsearch and OpenSearch: an API key is the secret of the connection (it is in the credential store, as a password
    // is); the saved URI keeps the option without its value, which says that the secret is a key and not a password.
    let search = is_search_uri(uri);
    let api_key = search && query.split('&').any(|pair| is_api_key_option(pair.split_once('=').map_or(pair, |(key, _)| key)));
    let api_key_with_value = search && query.split('&').any(|pair| pair.split_once('=').is_some_and(|(key, value)| is_api_key_option(key) && !value.is_empty()));
    if api_key {
        kept = kept.split('&').filter(|pair| !is_api_key_option(pair.split_once('=').map_or(pair, |(key, _)| key))).collect::<Vec<_>>().join("&");
        if !kept.is_empty() {
            kept.push('&');
        }
        kept.push_str(API_KEY_OPTION);
        kept.push('=');
    }
    // DynamoDB: the same for the session token of temporary keys, which the credential store holds too.
    if uri_has_session_token(uri) {
        if !kept.is_empty() {
            kept.push('&');
        }
        kept.push_str(SESSION_TOKEN_OPTION);
        kept.push('=');
    }
    let any_option = query.split('&').any(|pair| {
        let key = pair.split_once('=').map_or(pair, |(key, _)| key);
        PASSWORD_OPTIONS.iter().any(|option| key.eq_ignore_ascii_case(option)) || is_extra_password_key(key)
    }) || api_key_with_value;
    if password.is_none() && !any_option {
        return uri.to_owned();
    }
    let mut out = base.to_owned();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept);
    }
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

/// A sanitized copy of the URI with the password component removed (the userinfo password and a
/// `password=` query option), matching Swift
/// `ConnectionCredentialResolver.sanitizedURIForStorage`.
pub fn sanitized_uri(uri: &str) -> Result<String, String> {
    let uri = normalize_uri_scheme(uri);
    if let Some(scheme) = file_database_scheme(&uri) {
        return Ok(format!("{scheme}{}", &uri[scheme.len()..]));
    }
    if let Some(error) = unencoded_password_error(&uri) {
        return Err(error.to_string());
    }
    if is_mongodb_uri(&uri) || is_cassandra_uri(&uri) || is_kafka_uri(&uri) {
        let (authority_start, authority_end) = mongodb_authority_bounds(&uri)?;
        let authority = &uri[authority_start..authority_end];
        let Some(at) = authority.rfind('@') else {
            return Ok(without_password_option(&uri));
        };
        let userinfo = &authority[..at];
        let username = userinfo.split(':').next().unwrap_or_default();
        let mut sanitized = String::with_capacity(uri.len());
        sanitized.push_str(&uri[..authority_start]);
        // A password with no user name leaves no user info at all (`mongodb://:pw@h` -> `mongodb://h`);
        // an address saved with an empty one (`mongodb://@h`) stays as it is.
        if !(username.is_empty() && userinfo.contains(':')) {
            sanitized.push_str(username);
            sanitized.push('@');
        }
        sanitized.push_str(&authority[at + 1..]);
        sanitized.push_str(&uri[authority_end..]);
        return Ok(without_password_option(&sanitized));
    }
    let mut url = url::Url::parse(&uri).map_err(|_| "Invalid connection URI".to_string())?;
    if url.scheme() == "dynamodb" && !is_dynamodb_address(&url) {
        return Err(DYNAMODB_URI_ENCODING.to_string());
    }
    if url.password().is_some() {
        url.set_password(None)
            .map_err(|_| "Invalid connection URI".to_string())?;
    }
    if url.scheme() == "nats" {
        sanitize_nats(&mut url);
    }
    Ok(without_password_option(url.as_str()))
}

/// What a saved or shared `nats://` URI must not hold beside its password: a `servers=` entry with user information, an `auth=` that
/// names no way to sign in (a secret typed in the wrong place) and, for a sign-in that takes no user name, whatever stands there (a
/// token written as other clients write it, `nats://token@host`).
fn sanitize_nats(url: &mut url::Url) {
    let mode = url.query_pairs().filter(|(key, _)| key.eq_ignore_ascii_case("auth")).last().map(|(_, value)| value.to_ascii_lowercase());
    if matches!(mode.as_deref(), Some("none" | "token" | "nkey" | "creds" | "credentials")) {
        let _ = url.set_username("");
    }
    let secret = |key: &str, value: &str| {
        (key.eq_ignore_ascii_case("servers") && value.contains('@'))
            || (key.eq_ignore_ascii_case("auth") && !["none", "password", "user", "userpass", "token", "nkey", "creds", "credentials"].contains(&value.to_ascii_lowercase().as_str()))
    };
    if url.query_pairs().any(|(key, value)| secret(&key, &value)) {
        let kept: Vec<(String, String)> = url.query_pairs().into_owned().filter(|(key, value)| !secret(key, value)).collect();
        url.set_query(None);
        if !kept.is_empty() {
            url.query_pairs_mut().extend_pairs(kept);
        }
    }
}

/// The URI options (lowercase) that [`public_connection_uri`] keeps: routing and TLS choices, never
/// a secret.
pub const SHAREABLE_OPTIONS: [&str; 40] = [
    "authsource",
    "authmechanism",
    "replicaset",
    "tls",
    "ssl",
    "sslmode",
    "ssl-mode",
    "retrywrites",
    "readpreference",
    "connecttimeoutms",
    "serverselectiontimeoutms",
    "directconnection",
    "appname",
    "w",
    "wtimeoutms",
    "secure",
    "ca_cert",
    // SQL Server: how the connection is encrypted, never a credential.
    "encrypt",
    "trustservercertificate",
    "hostnameincertificate",
    // Db2: the name the certificate must carry, and how the sign-in travels (encrypted or not), never a credential.
    "server_name",
    "security",
    // Firebird: what the client asks of wire encryption (`required`, `enabled`, `disabled`), never a credential.
    "wire_crypt",
    // Redis: the deployment (`mode=sentinel|cluster`), its other nodes, the monitored master and the Sentinels' user name.
    "mode",
    "nodes",
    "master",
    "sentinel_user",
    // Cassandra: the datacenter, the consistency levels, how far TLS is checked, and the page size and the request timeout, never a credential.
    "datacenter",
    "consistency",
    "serial_consistency",
    "tls_verify",
    "page_size",
    "request_timeout",
    "discovery",
    // Elasticsearch and OpenSearch: whether the system indices are listed; the API key is not here (see
    // `public_connection_uri_keeping`).
    "system_indices",
    // Kafka: how the clients sign in (the mechanism, never the credentials), the client certificate files, the client id and whether the
    // internal topics are listed (`ca_cert`, `tls` and `tls_verify` are above).
    "sasl",
    "client_cert",
    "client_key",
    "client_id",
    "show_internal",
];

/// The options of a `nats://` URI kept beside [`SHAREABLE_OPTIONS`]: how it signs in (the mode, and the path of the credentials file,
/// never a secret: a token and a seed are the password), the other servers (without user information, see [`sanitized_uri`]) and
/// how the server is reached. Without them a copy would sign in another way or not at all.
pub const NATS_SHAREABLE_OPTIONS: [&str; 8] = ["auth", "creds", "credentials", "servers", "tls_first", "tls_server_name", "discover", "name"];

/// The options of a `dynamodb://` URI kept beside [`SHAREABLE_OPTIONS`]: the name of the AWS profile and the endpoint, never a
/// credential.
const DYNAMODB_SHAREABLE_OPTIONS: [&str; 2] = ["profile", "endpoint"];

/// Whether the option `key` (lowercase) of `uri` is a routing or TLS choice that a shared URI keeps.
pub fn is_shareable_option(uri: &str, key: &str) -> bool {
    let is = |scheme: &str| uri.get(..scheme.len()).is_some_and(|written| written.eq_ignore_ascii_case(scheme));
    SHAREABLE_OPTIONS.contains(&key)
        || (is("nats://") && NATS_SHAREABLE_OPTIONS.contains(&key))
        || (is("dynamodb://") && DYNAMODB_SHAREABLE_OPTIONS.contains(&key))
}

/// A shareable URI: no userinfo password, secret-valued query option, or fragment.
pub fn public_connection_uri(uri: &str) -> Result<String, String> {
    public_connection_uri_keeping(uri, |key| is_shareable_option(uri, key))
}

/// [`public_connection_uri`] with `keep` saying which query options (lowercase name) stay.
pub fn public_connection_uri_keeping(uri: &str, keep: impl Fn(&str) -> bool) -> Result<String, String> {
    let sanitized = sanitized_uri(uri)?;
    // The API key of an Elasticsearch or OpenSearch URI has no value left in a sanitized one: the option is kept as the sign of it.
    let search = is_search_uri(&sanitized);
    let keep = |key: &str| keep(key) || (search && key == API_KEY_OPTION);
    if sanitized.starts_with("sqlite://") {
        // SQLite's engine treats `#` as a filename byte, not a URL fragment.
        return Ok(sanitized
            .split_once('?')
            .map_or(sanitized.as_str(), |(path, _)| path)
            .to_string());
    }
    if sanitized.starts_with("duckdb://") {
        // The same, and the one option DuckDB reads, `mode=ro`, is a choice and not a secret.
        let (path, query) = sanitized.split_once('?').unwrap_or((sanitized.as_str(), ""));
        let read_only = query.split('&').any(|pair| pair.eq_ignore_ascii_case("mode=ro"));
        return Ok(if read_only { format!("{path}?mode=ro") } else { path.to_string() });
    }
    let without_fragment = sanitized.split('#').next().unwrap_or_default();
    let Some((base, query)) = without_fragment.split_once('?') else {
        return Ok(without_fragment.into());
    };
    let mut safe = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let key_lower = key.to_ascii_lowercase();
        // Unknown driver options may carry credentials; only known routing options are shareable.
        // DynamoDB: that the keys are temporary is kept, never the token.
        if key_lower == SESSION_TOKEN_OPTION && uri_has_session_token(&sanitized) {
            safe.append_pair(SESSION_TOKEN_OPTION, "");
            continue;
        }
        if !keep(&key_lower) {
            continue;
        }
        safe.append_pair(&key, &value);
    }
    let query = safe.finish();
    if query.is_empty() {
        Ok(base.into())
    } else {
        Ok(format!("{base}?{query}"))
    }
}

pub fn duplicate_record(
    source: &SavedConnectionRecord,
    id: &str,
    timestamp: f64,
) -> Result<SavedConnectionRecord, String> {
    Uuid::parse_str(id).map_err(|_| "Invalid new connection id")?;
    let settings = redacted_network_settings(&source.network_settings_json, true)?;
    let mut copy = source.clone();
    copy.id = id.to_ascii_uppercase();
    copy.name = format!("{} copy", source.name);
    copy.uri = public_connection_uri(&source.uri)?;
    copy.save_password = false;
    copy.save_proxy_password = false;
    copy.network_settings_json = settings.to_string();
    copy.is_pinned = false;
    // The copy may point at another database: what agents may do there is a decision of its own. It
    // keeps its type, so it gets what a NEW connection of that type gets (the type's preset, never
    // for Production), not necessarily `off`.
    copy.overrides_json = crate::profile::without_agent_access(&source.overrides_json);
    copy.last_connected = None;
    copy.created_at = timestamp;
    copy.updated_at = timestamp;
    Ok(copy)
}

/// The network settings without anything that is a secret or that an untrusted file could use to
/// reach out: only the route's coordinates and choices survive (the bastion, its jump hosts, the
/// proxy). `keep_ssh_enabled` is for a local duplicate (the user's own tunnel and proxy keep
/// working; like the database password, their secrets are not copied and the copy asks for them);
/// an exported or imported file always comes back with the tunnel **and** the proxy switched off.
pub fn redacted_network_settings(
    json: &str,
    keep_ssh_enabled: bool,
) -> Result<serde_json::Value, String> {
    let settings: serde_json::Value =
        serde_json::from_str(json).map_err(|_| "Invalid saved connection network settings")?;
    if !settings.is_object() {
        return Err("Invalid saved connection network settings".into());
    }
    let mut redacted = serde_json::Map::new();
    for (section, keys, flags) in [
        (
            "ssh",
            &[
                "host",
                "port",
                "user",
                "authMethod",
                "privateKeyPath",
                "configHost",
                "remoteHost",
                "remotePort",
            ][..],
            &["allowLegacyAlgorithms"][..],
        ),
        ("proxy", &["host", "port", "kind", "user"][..], &[][..]),
    ] {
        let Some(value) = settings.get(section) else {
            continue;
        };
        let object = value
            .as_object()
            .ok_or("Invalid saved connection network settings")?;
        let mut safe = serde_json::Map::new();
        for key in keys {
            match object.get(*key) {
                Some(value) if value.is_string() => {
                    safe.insert((*key).into(), value.clone());
                }
                // Ports written as numbers by other tools.
                Some(serde_json::Value::Number(number)) if key.ends_with("ort") => {
                    safe.insert((*key).into(), serde_json::Value::String(number.to_string()));
                }
                _ => {}
            }
        }
        for key in flags {
            // Legacy algorithms weaken the SSH handshake: only the user's own duplicate keeps
            // the choice; an exported or imported file always starts from the safe default.
            if !keep_ssh_enabled {
                continue;
            }
            if let Some(value) = object.get(*key).filter(|value| value.is_boolean()) {
                safe.insert((*key).into(), value.clone());
            }
        }
        let enabled = keep_ssh_enabled
            && object.get("isEnabled").and_then(serde_json::Value::as_bool) == Some(true);
        safe.insert("isEnabled".into(), serde_json::Value::Bool(enabled));
        // Mirrors `save_password = false`: the copy does not inherit saved secrets.
        safe.insert("saveSecrets".into(), serde_json::Value::Bool(false));
        if section == "ssh" {
            // The profile's name is shown, and is how an import finds the profile again. The id is
            // an app-local link: only a duplicate in this app keeps it, a file never carries it.
            for (key, wanted) in [("profileName", true), ("profileId", keep_ssh_enabled)] {
                if let Some(value) = object.get(key).filter(|value| wanted && value.is_string()) {
                    safe.insert(key.into(), value.clone());
                }
            }
            if let Some(jumps) = object.get("jumps") {
                safe.insert(
                    "jumps".into(),
                    redacted_jumps(jumps).map_err(|error| error.to_string())?,
                );
            }
        }
        redacted.insert(section.into(), serde_json::Value::Object(safe));
    }
    Ok(serde_json::Value::Object(redacted))
}

/// The jump hosts of an `ssh` object with only their coordinates: a smuggled key stays out, so the
/// import's comparison against the redacted form rejects it.
fn redacted_jumps(jumps: &serde_json::Value) -> Result<serde_json::Value, InvalidNetworkSettings> {
    let jumps = jumps.as_array().ok_or(InvalidNetworkSettings)?;
    if jumps.len() > engine_net::MAX_JUMPS {
        return Err(InvalidNetworkSettings);
    }
    jumps
        .iter()
        .map(|jump| {
            let object = jump.as_object().ok_or(InvalidNetworkSettings)?;
            let mut safe = serde_json::Map::new();
            for key in ["host", "port", "user", "authMethod", "privateKeyPath"] {
                match object.get(key) {
                    Some(value) if value.is_string() => {
                        safe.insert(key.into(), value.clone());
                    }
                    Some(serde_json::Value::Number(number)) if key == "port" => {
                        safe.insert(key.into(), serde_json::Value::String(number.to_string()));
                    }
                    _ => {}
                }
            }
            Ok(serde_json::Value::Object(safe))
        })
        .collect::<Result<Vec<_>, InvalidNetworkSettings>>()
        .map(serde_json::Value::Array)
}

/// The jump list of a record or a file is not a list of at most `MAX_JUMPS` objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InvalidNetworkSettings;

impl std::fmt::Display for InvalidNetworkSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Invalid saved connection network settings")
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ConnectionConfigBundle {
    version: u8,
    connections: Vec<ConnectionConfig>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ConnectionConfig {
    name: String,
    db_type: String,
    uri: String,
    color_hex: String,
    network_settings: serde_json::Value,
}

/// The network settings of an exported connection with the route of its SSH profile written into
/// them (the file has no profile table to link to) and the link itself removed; the profile's name
/// stays, for an import to find a profile of the same route. A profile that cannot be read leaves the
/// snapshot the connection holds, which has the same route. Nothing else changes.
fn inline_profile_route(
    network_json: &str,
    find: &dyn Fn(&str) -> Result<Option<crate::tunnel::profile::SshProfile>, String>,
) -> String {
    let Ok(settings) = crate::tunnel::ssh::SshSettings::parse(network_json) else {
        return network_json.to_owned();
    };
    if settings.profile_id.is_none() {
        return network_json.to_owned();
    }
    let resolved = settings.resolve(find).unwrap_or_else(|_| settings.clone());
    crate::tunnel::ssh::SshSettings { profile_id: None, ..resolved }.write_into(network_json)
}

pub fn export_connection_configs(records: &[SavedConnectionRecord]) -> Result<Vec<u8>, String> {
    let db = engine_storage::app_db::default_path();
    export_connection_configs_with(records, &|id| crate::tunnel::profile::get(&db, id))
}

/// [`export_connection_configs`] with the lookup of the SSH profiles a connection links to.
pub fn export_connection_configs_with(
    records: &[SavedConnectionRecord],
    find: &dyn Fn(&str) -> Result<Option<crate::tunnel::profile::SshProfile>, String>,
) -> Result<Vec<u8>, String> {
    let connections = records
        .iter()
        .map(|record| {
            Ok(ConnectionConfig {
                name: record.name.clone(),
                db_type: record.db_type.clone(),
                uri: public_connection_uri(&record.uri)?,
                color_hex: record.color_hex.clone(),
                network_settings: redacted_network_settings(
                    &inline_profile_route(&record.network_settings_json, find),
                    false,
                )?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    serde_json::to_vec_pretty(&ConnectionConfigBundle {
        version: 1,
        connections,
    })
    .map_err(|_| "Could not encode connection configuration".into())
}

/// The staged settings of an imported connection: linked to the profile of the file's
/// `profileName` when one of that name has the same servers (the tunnel and the proxy stay off, as
/// for every import), else the route stays inline and the name is dropped. A profile with a proxy is
/// never linked here: its proxy would come back on with it.
fn relink_profile(network_json: &str, profiles: &[crate::tunnel::profile::SshProfile]) -> String {
    use crate::tunnel::ssh::SshSettings;
    let Ok(staged) = SshSettings::parse(network_json) else {
        return network_json.to_owned();
    };
    if staged.profile_name.is_empty() {
        return network_json.to_owned();
    }
    let same = profiles.iter().find(|profile| {
        profile.name == staged.profile_name
            && !profile.settings.proxy.enabled
            && profile.settings.same_servers(&staged)
    });
    match same {
        Some(profile) => staged.linked_to(profile).write_into(network_json),
        None => SshSettings { profile_name: String::new(), ..staged }.write_into(network_json),
    }
}

pub fn stage_connection_configs(
    json: &[u8],
    timestamp: f64,
) -> Result<Vec<SavedConnectionRecord>, String> {
    // The profile table is only read for a file that names a profile.
    let names_a_profile = std::str::from_utf8(json).is_ok_and(|text| text.contains("\"profileName\""));
    let profiles = if names_a_profile {
        crate::tunnel::profile::list(&engine_storage::app_db::default_path()).unwrap_or_default()
    } else {
        Vec::new()
    };
    stage_connection_configs_with(json, timestamp, &profiles)
}

/// [`stage_connection_configs`] with the SSH profiles a connection may be linked to.
pub fn stage_connection_configs_with(
    json: &[u8],
    timestamp: f64,
    profiles: &[crate::tunnel::profile::SshProfile],
) -> Result<Vec<SavedConnectionRecord>, String> {
    if json.len() > 1_048_576 {
        return Err("Connection configuration is too large".into());
    }
    let bundle: ConnectionConfigBundle =
        serde_json::from_slice(json).map_err(|_| "Invalid connection configuration JSON")?;
    if bundle.version != 1 || bundle.connections.is_empty() || bundle.connections.len() > 100 {
        return Err("Unsupported connection configuration version or count".into());
    }
    bundle
        .connections
        .into_iter()
        .map(|config| {
            let kind = ConnectionKind::from_persisted(&config.db_type)
                .filter(ConnectionKind::is_supported)
                .ok_or("Unsupported connection type")?;
            if config.name.trim().is_empty() || config.name.len() > 200 {
                return Err("Invalid connection name".into());
            }
            if config.uri != public_connection_uri(&config.uri)? {
                return Err(
                    "Connection configuration contains credentials; remove them before importing"
                        .into(),
                );
            }
            validate_uri(kind, &config.uri)?;
            // An empty color is the "no color" swatch.
            if !config.color_hex.is_empty()
                && (config.color_hex.len() != 7
                    || !config.color_hex.starts_with('#')
                    || !config.color_hex.as_bytes()[1..]
                        .iter()
                        .all(u8::is_ascii_hexdigit))
            {
                return Err("Invalid connection color".into());
            }
            if !config.network_settings.is_object() {
                return Err("Invalid connection network settings".into());
            }
            // Import resets `allowLegacyAlgorithms`: the staged settings never carry it.
            let mut incoming = config.network_settings.clone();
            if let Some(ssh) = incoming
                .get_mut("ssh")
                .and_then(serde_json::Value::as_object_mut)
            {
                ssh.remove("allowLegacyAlgorithms");
            }
            // Files exported before the proxy had a switch for saved secrets have none.
            if let Some(proxy) = incoming
                .get_mut("proxy")
                .and_then(serde_json::Value::as_object_mut)
            {
                proxy
                    .entry("saveSecrets")
                    .or_insert(serde_json::Value::Bool(false));
            }
            let settings = incoming.to_string();
            if incoming != redacted_network_settings(&settings, false)? {
                return Err("Connection configuration contains network credentials".into());
            }
            let settings = relink_profile(&settings, profiles);
            Ok(SavedConnectionRecord {
                id: Uuid::new_v4().to_string().to_ascii_uppercase(),
                name: config.name.trim().into(),
                uri: config.uri,
                db_type: config.db_type,
                color_hex: config.color_hex,
                network_settings_json: settings,
                save_password: false,
                save_proxy_password: false,
                is_pinned: false,
                last_connected: None,
                created_at: timestamp,
                updated_at: timestamp,
                connection_type: String::new(),
                overrides_json: String::new(),
            })
        })
        .collect()
}

/// Compares persisted URIs after removing secrets and normalizing aliases.
pub fn persisted_uris_match(kind: ConnectionKind, left: &str, right: &str) -> bool {
    fn canonical(kind: ConnectionKind, uri: &str) -> Option<String> {
        let uri = sanitized_uri(uri).ok()?;
        if kind == ConnectionKind::Mongodb {
            let Ok(mut parsed) = url::Url::parse(&uri) else {
                return Some(canonicalize_mongodb_query(&uri));
            };
            let mut query = parsed
                .query_pairs()
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect::<Vec<_>>();
            query.sort_unstable();
            parsed.set_query(None);
            if !query.is_empty() {
                let mut pairs = parsed.query_pairs_mut();
                for (key, value) in query {
                    pairs.append_pair(&key, &value);
                }
            }
            return Some(parsed.to_string());
        }
        // The same options in another order lead to the same server (the form does not write them in the order New Connection
        // does). As text: several hosts are more than the url crate reads. A name given twice keeps its order.
        let (address, query) = uri.split_once('?').unwrap_or((&uri, ""));
        let mut options: Vec<&str> = query.split('&').filter(|option| !option.is_empty()).collect();
        options.sort_by_key(|option| option.split('=').next());
        // Two names of one driver's scheme.
        let (alias, name) = match kind {
            ConnectionKind::Elasticsearch => ("opensearch://", "elasticsearch://"),
            ConnectionKind::Postgres => ("postgres://", "postgresql://"),
            _ => ("", ""),
        };
        let address = match address.strip_prefix(alias) {
            Some(rest) => format!("{name}{rest}"),
            None => address.to_owned(),
        };
        if kind == ConnectionKind::Postgres {
            url::Url::parse(&address).ok()?;
        }
        Some(format!("{address}?{}", options.join("&")))
    }

    match (canonical(kind, left), canonical(kind, right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn canonicalize_mongodb_query(uri: &str) -> String {
    let Some(query_start) = uri.find('?') else {
        return uri.to_string();
    };
    let query_end = uri[query_start + 1..]
        .find('#')
        .map(|offset| query_start + 1 + offset)
        .unwrap_or(uri.len());
    let mut options = uri[query_start + 1..query_end]
        .split('&')
        .collect::<Vec<_>>();
    options.sort_unstable();
    let mut canonical = String::with_capacity(uri.len());
    canonical.push_str(&uri[..query_start + 1]);
    canonical.push_str(&options.join("&"));
    canonical.push_str(&uri[query_end..]);
    canonical
}

/// `text` (a user name or a password) as `url::Url::set_username` / `set_password` must be given it
/// to write it back unchanged: their user-info encoding leaves `%` as it is, so `x%41y` would read
/// back as `xAy`.
pub fn url_userinfo(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('%') {
        std::borrow::Cow::Owned(text.replace('%', "%25"))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// Rebuilds the runtime URI with the Keychain password placed into the
/// userinfo section. The `url` crate percent-encodes userinfo automatically,
/// matching Swift `ConnectionCredentialResolver.runtimeURI` behavior.
pub fn runtime_uri(uri: &str, password: &str) -> Result<String, String> {
    let uri = normalize_uri_scheme(uri);
    if password.is_empty() {
        return Ok(uri);
    }
    if is_mongodb_uri(&uri) || is_cassandra_uri(&uri) || is_kafka_uri(&uri) {
        let (authority_start, authority_end) = mongodb_authority_bounds(&uri)?;
        let authority = &uri[authority_start..authority_end];
        let encoded_password = encode_mongodb_password(password)?;
        let mut runtime = String::with_capacity(uri.len() + encoded_password.len() + 1);
        runtime.push_str(&uri[..authority_start]);
        if let Some(at) = authority.rfind('@') {
            let username = authority[..at].split(':').next().unwrap_or_default();
            runtime.push_str(username);
            runtime.push(':');
            runtime.push_str(&encoded_password);
            runtime.push('@');
            runtime.push_str(&authority[at + 1..]);
        } else {
            runtime.push(':');
            runtime.push_str(&encoded_password);
            runtime.push('@');
            runtime.push_str(authority);
        }
        runtime.push_str(&uri[authority_end..]);
        return Ok(runtime);
    }
    // The secret of an Elasticsearch or OpenSearch connection that says it is an API key is the key, in its option.
    if uri_uses_api_key(&uri) {
        let (before_fragment, fragment) = uri.split_once('#').map_or((uri.as_str(), None), |(a, b)| (a, Some(b)));
        let (base, query) = before_fragment.split_once('?').unwrap_or((before_fragment, ""));
        let mut out = base.to_owned();
        out.push('?');
        for pair in query.split('&').filter(|pair| !pair.is_empty() && !is_api_key_option(pair.split_once('=').map_or(pair, |(key, _)| key))) {
            out.push_str(pair);
            out.push('&');
        }
        out.push_str(API_KEY_OPTION);
        out.push('=');
        out.extend(url::form_urlencoded::byte_serialize(password.as_bytes()));
        if let Some(fragment) = fragment {
            out.push('#');
            out.push_str(fragment);
        }
        return Ok(out);
    }
    let mut url = url::Url::parse(&uri).map_err(|_| "Invalid connection URI".to_string())?;
    url.set_password(Some(&url_userinfo(password)))
        .map_err(|_| "Invalid connection URI".to_string())?;
    Ok(url.to_string())
}

/// The user name a saved URI carries, decoded: its userinfo's, else a `user` or `username` option.
pub fn user_of_uri(uri: &str) -> Option<String> {
    let in_authority = uri.split_once("://").and_then(|(_, rest)| {
        let authority = rest.split(['/', '?', '#']).next()?;
        let (userinfo, _) = authority.rsplit_once('@')?;
        let name = userinfo.split(':').next()?;
        Some(percent_encoding::percent_decode_str(name).decode_utf8_lossy().into_owned())
    });
    in_authority.filter(|name| !name.is_empty()).or_else(|| uri_option(uri, "user")).or_else(|| uri_option(uri, "username"))
}

/// `uri` with `user` as the user name of its userinfo. Every other character is kept as it was
/// (the hosts of a list, the path, the options and their order). Refused when the URI names no
/// host, or writes its user as an option, which would win over the userinfo.
pub fn with_uri_user(uri: &str, user: &str) -> Result<String, String> {
    if uri_option(uri, "user").or_else(|| uri_option(uri, "username")).is_some() {
        return Err("its address writes the user name as an option; change it in the tablex app".into());
    }
    let (start, end) = mongodb_authority_bounds(uri).map_err(|_| "its address names no host to put a user name before".to_owned())?;
    // The `url` crate's own user-info encoding, as `runtime_uri` uses it for a password.
    let mut probe = url::Url::parse("mongodb://host.invalid").map_err(|_| "Invalid connection URI".to_string())?;
    probe.set_username(&url_userinfo(user)).map_err(|()| "Invalid connection URI".to_string())?;
    let encoded = probe
        .as_str()
        .strip_prefix("mongodb://")
        .and_then(|rest| rest.split_once('@'))
        .map(|(encoded, _)| encoded)
        .ok_or_else(|| "the user name is empty".to_owned())?;
    let authority = &uri[start..end];
    let (userinfo, hosts) = authority.rsplit_once('@').map_or((None, authority), |(userinfo, hosts)| (Some(userinfo), hosts));
    let mut out = String::with_capacity(uri.len() + encoded.len() + 1);
    out.push_str(&uri[..start]);
    out.push_str(encoded);
    // What stood after the name (an empty password, `user:@host`) stays.
    if let Some(at) = userinfo.and_then(|userinfo| userinfo.find(':')) {
        out.push_str(&authority[at..userinfo.map_or(at, str::len)]);
    }
    out.push('@');
    out.push_str(hosts);
    out.push_str(&uri[end..]);
    Ok(out)
}

/// Why the user name and password of a saved connection cannot be set, as far as its URI tells
/// how it signs in. `new_user`: a user name is given too.
pub fn sign_in_refusal(kind: ConnectionKind, uri: &str, new_user: bool) -> Option<&'static str> {
    if kind.is_file_database() {
        return Some("it is a database file, which has no user name or password");
    }
    let option = |name: &str| uri_option(uri, name).map(|value| value.to_ascii_lowercase());
    let has_certificate = ["client_cert", "sslcert", "ssl-cert", "tlscertificatekeyfile"].iter().any(|name| option(name).is_some());
    let has_user = user_of_uri(uri).is_some();
    match kind {
        ConnectionKind::Nats => match option("auth").as_deref() {
            Some("token" | "nkey" | "creds" | "credentials") => {
                return Some("it signs in with a token, an NKey or a credentials file, not a user name and password")
            }
            Some("none") => return Some("its address says it signs in with nothing (auth=none)"),
            _ => {}
        },
        ConnectionKind::Dynamodb if option("profile").is_some() => {
            return Some("it signs in with an AWS profile, not an access key and secret given here")
        }
        // Temporary keys: another key or secret beside the old session token would not sign in. A saved URI keeps the option
        // empty, so it is looked for by name.
        ConnectionKind::Dynamodb if uri.split_once('?').is_some_and(|(_, query)| url::form_urlencoded::parse(query.as_bytes()).any(|(key, _)| key.eq_ignore_ascii_case("session_token"))) => {
            return Some("it signs in with temporary keys and a session token, which are set in the tablex app")
        }
        ConnectionKind::Elasticsearch if uri_uses_api_key(uri) || option("api_key").is_some() => {
            return Some("it signs in with an API key, not a user name and password")
        }
        ConnectionKind::Mongodb => {
            if matches!(option("authmechanism").as_deref(), Some("mongodb-x509" | "mongodb-aws" | "gssapi" | "mongodb-oidc")) {
                return Some("its sign-in mechanism (authMechanism) takes no saved user name and password");
            }
        }
        ConnectionKind::Kafka if option("sasl").is_none() => {
            return Some(if has_certificate {
                "it signs in with a client certificate only"
            } else {
                "its address names no SASL mechanism (`sasl`), so it signs in with no user name"
            })
        }
        _ => {}
    }
    // Redis takes a password alone, and ClickHouse has a default user.
    if !new_user && !has_user && !matches!(kind, ConnectionKind::Redis | ConnectionKind::Clickhouse) {
        return Some(if has_certificate {
            "it signs in with a client certificate only"
        } else {
            "its address has no user name: give `user` too"
        });
    }
    None
}

/// Validates that a URI matches the persisted connection kind's scheme.
pub fn validate_uri(kind: ConnectionKind, uri: &str) -> Result<(), String> {
    if kind.is_file_database() && file_database_scheme(uri) == Some(kind_file_scheme(kind)) {
        return Ok(());
    }
    // A list of contact points with ports (`h1:9042,h2:9042`) is no URL to the `url` crate: the authority is checked as text.
    if kind == ConnectionKind::Cassandra && is_cassandra_uri(uri) {
        if has_unencoded_cassandra_password(uri) {
            return Err(CASSANDRA_PASSWORD_ENCODING.to_string());
        }
        return mongodb_authority_bounds(uri).map(|_| ());
    }
    if kind == ConnectionKind::Kafka && is_kafka_uri(uri) {
        if has_unencoded_kafka_password(uri) {
            return Err(KAFKA_PASSWORD_ENCODING.to_string());
        }
        return mongodb_authority_bounds(uri).map(|_| ());
    }
    if kind == ConnectionKind::Nats && has_unencoded_nats_password(uri) {
        return Err(NATS_PASSWORD_ENCODING.to_string());
    }
    if kind == ConnectionKind::Mongodb && is_mongodb_uri(uri) {
        if has_unencoded_mongodb_password(uri) {
            return Err(MONGODB_PASSWORD_ENCODING.to_string());
        }
        mongodb_authority_bounds(uri).map(|_| ())?;
        return Ok(());
    }
    let url = url::Url::parse(uri).map_err(|_| "Invalid connection URI".to_string())?;
    let scheme = url.scheme();
    let expected = kind.expected_scheme();
    let scheme_ok = match kind {
        ConnectionKind::Postgres => scheme == "postgres" || scheme == "postgresql",
        ConnectionKind::Sqlite => scheme == "sqlite",
        ConnectionKind::Duckdb => scheme == "duckdb",
        ConnectionKind::Mongodb => scheme == "mongodb" || scheme == "mongodb+srv",
        ConnectionKind::Mysql => scheme == "mysql",
        ConnectionKind::Mariadb => scheme == "mariadb",
        ConnectionKind::Redis => matches!(scheme, "redis" | "rediss"),
        // The driver also accepts the plain HTTP(S) interface URLs.
        ConnectionKind::Clickhouse => matches!(scheme, "clickhouse" | "http" | "https"),
        ConnectionKind::Mssql => matches!(scheme, "sqlserver" | "mssql"),
        ConnectionKind::Oracle => scheme == "oracle",
        ConnectionKind::Db2 => scheme == "db2",
        ConnectionKind::Firebird => scheme == "firebird",
        ConnectionKind::Trino => scheme == "trino",
        ConnectionKind::Cassandra => scheme == "cassandra",
        ConnectionKind::Elasticsearch => matches!(scheme, "elasticsearch" | "opensearch"),
        ConnectionKind::Kafka => scheme == "kafka",
        ConnectionKind::Nats => scheme == "nats",
        ConnectionKind::Dynamodb => scheme == "dynamodb",
    };
    if !scheme_ok {
        return Err(format!(
            "URI scheme '{scheme}' does not match connection type (expected '{expected}')"
        ));
    }
    if kind == ConnectionKind::Dynamodb && !is_dynamodb_address(&url) {
        return Err(DYNAMODB_URI_ENCODING.to_string());
    }
    Ok(())
}

/// A `dynamodb://` address is a region: a port or a path is the rest of a secret whose `/`, `?` or `#`
/// ended the address early, and it must not be saved as part of the address.
fn is_dynamodb_address(url: &url::Url) -> bool {
    url.port().is_none()
        && matches!(url.path(), "" | "/")
        && url.fragment().is_none()
        // The endpoint is kept as written: a user or password in it (which the driver refuses) would be saved with it.
        && !url.query_pairs().any(|(key, value)| key == "endpoint" && value.contains('@'))
}

const DYNAMODB_URI_ENCODING: &str =
    "a DynamoDB URI is dynamodb://ACCESS_KEY_ID@region: percent-encode `/`, `+`, `?` and `#` in a secret";

/// The scheme of a file database kind's URIs.
fn kind_file_scheme(kind: ConnectionKind) -> &'static str {
    if kind == ConnectionKind::Duckdb {
        "duckdb://"
    } else {
        "sqlite://"
    }
}

fn is_mongodb_uri(uri: &str) -> bool {
    uri.get(..10)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("mongodb://"))
        || uri
            .get(..14)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("mongodb+srv://"))
}

/// `cassandra://`, whose host list (`h1:9042,h2:9042`) the `url` crate cannot read: the authority is cut as text, as MongoDB's is.
fn is_cassandra_uri(uri: &str) -> bool {
    uri.get(..12).is_some_and(|scheme| scheme.eq_ignore_ascii_case("cassandra://"))
}

/// `kafka://`, whose bootstrap list (`b1:9092,b2:9092`) the `url` crate cannot read either: the authority is cut as text.
fn is_kafka_uri(uri: &str) -> bool {
    uri.get(..8).is_some_and(|scheme| scheme.eq_ignore_ascii_case("kafka://"))
}

fn mongodb_authority_bounds(uri: &str) -> Result<(usize, usize), String> {
    let authority_start = uri
        .find("://")
        .map(|index| index + 3)
        .ok_or_else(|| "Invalid connection URI".to_string())?;
    let authority_end = uri[authority_start..]
        .find(['/', '?', '#'])
        .map(|offset| authority_start + offset)
        .unwrap_or(uri.len());
    let authority = &uri[authority_start..authority_end];
    let hosts = authority
        .rsplit_once('@')
        .map(|(_, hosts)| hosts)
        .unwrap_or(authority);
    if hosts.is_empty() {
        return Err("Invalid connection URI".to_string());
    }
    Ok((authority_start, authority_end))
}

/// What a MongoDB URI with an unencoded `/` or `#` in its password is refused with (the app shows
/// its own translated text where it checks first).
pub const MONGODB_PASSWORD_ENCODING: &str =
    "The password has a / or # that must be percent-encoded (%2F, %23) in a MongoDB URI";

/// What a Cassandra URI with an unencoded `/`, `?` or `#` in its password is refused with (the app
/// shows its own translated text where it checks first).
pub const CASSANDRA_PASSWORD_ENCODING: &str =
    "The password has a / ? or # that must be percent-encoded (%2F, %3F, %23) in a Cassandra URI";

/// What a Kafka URI with an unencoded `/`, `?` or `#` in its password is refused with.
pub const KAFKA_PASSWORD_ENCODING: &str =
    "The password has a / ? or # that must be percent-encoded (%2F, %3F, %23) in a Kafka URI";

/// What a NATS URI with an unencoded `/` or `#` in its password is refused with.
pub const NATS_PASSWORD_ENCODING: &str =
    "The password has a / or # that must be percent-encoded (%2F, %23) in a NATS URI";

/// A MongoDB URI whose password holds a `/` or `#` that ended the authority early: the authority
/// has no `@`, and one follows before the query (`mongodb://admin:pa/ss@db/app`), so the rest of
/// the password would be saved, shown and exported as part of the path. What came first has to
/// read as `user:password`: not a host list (`h1:27017,h2:27017/my@db`), an IPv6 literal, or a
/// `host:port` (`h:27017/my@db`, a database name with an `@`), which is a URI of its own.
pub fn has_unencoded_mongodb_password(uri: &str) -> bool {
    is_mongodb_uri(uri) && password_ended_the_authority(uri, false)
}

/// The same for a `cassandra://` URI, where a `?` ends the authority too (`cassandra://app:pa?ss@h1/shop`), and where any `@`
/// in the path is refused: a keyspace cannot hold one. An `@` in an option value stays one.
pub fn has_unencoded_cassandra_password(uri: &str) -> bool {
    is_cassandra_uri(uri) && (password_ended_the_authority(uri, true) || at_in_the_path(uri))
}

/// The same for a `kafka://` URI, whose path names nothing.
pub fn has_unencoded_kafka_password(uri: &str) -> bool {
    is_kafka_uri(uri) && (password_ended_the_authority(uri, true) || at_in_the_path(uri))
}

/// The same for a `nats://` URI, whose path names nothing either.
pub fn has_unencoded_nats_password(uri: &str) -> bool {
    uri.get(..7).is_some_and(|scheme| scheme.eq_ignore_ascii_case("nats://")) && at_in_the_path(uri)
}

/// Whether an `@` follows the authority, before the query or in the name of one of its options. Where neither can hold one it is the
/// rest of a password that a raw `/`, `#` or `?` cut off, whatever came before it looks like (`app:12/secret@b1`, `app:p,w/x@b1`,
/// `app:12?secret@b1`). The value of an option may hold one.
fn at_in_the_path(uri: &str) -> bool {
    let Some((_, rest)) = uri.split_once("://") else {
        return false;
    };
    rest.find(['/', '?', '#']).is_some_and(|end| {
        let (path, query) = rest[end..].split_once('?').unwrap_or((&rest[end..], ""));
        path.contains('@') || query.split('&').any(|pair| pair.split('=').next().is_some_and(|name| name.contains('@')))
    })
}

/// The refusal for a URI whose password ended its authority early, `None` for any other URI.
pub fn unencoded_password_error(uri: &str) -> Option<&'static str> {
    if has_unencoded_mongodb_password(uri) {
        Some(MONGODB_PASSWORD_ENCODING)
    } else if has_unencoded_cassandra_password(uri) {
        Some(CASSANDRA_PASSWORD_ENCODING)
    } else if has_unencoded_kafka_password(uri) {
        Some(KAFKA_PASSWORD_ENCODING)
    } else if has_unencoded_nats_password(uri) {
        Some(NATS_PASSWORD_ENCODING)
    } else {
        None
    }
}

fn password_ended_the_authority(uri: &str, query_counts: bool) -> bool {
    let Some(authority_start) = uri.find("://").map(|index| index + 3) else {
        return false;
    };
    let Some(end) = uri[authority_start..].find(['/', '?', '#']) else {
        return false;
    };
    let authority = &uri[authority_start..authority_start + end];
    let rest = &uri[authority_start + end..];
    // Not a list of hosts: one of its entries has a "port" that is no number (`app:p,w`, `app:secret`).
    let userinfo = authority.split(',').any(|entry| {
        !entry.starts_with('[') && entry.split_once(':').is_some_and(|(_, port)| !port.bytes().all(|byte| byte.is_ascii_digit()))
    });
    let after = if query_counts {
        rest.starts_with(['/', '?', '#']) && rest.contains('@')
    } else {
        rest.starts_with(['/', '#']) && rest.split('?').next().is_some_and(|path| path.contains('@'))
    };
    userinfo && !authority.contains('@') && after
}

fn encode_mongodb_password(password: &str) -> Result<String, String> {
    let mut url = url::Url::parse("mongodb://tablex@host.invalid")
        .map_err(|_| "Invalid connection URI".to_string())?;
    url.set_password(Some(&url_userinfo(password)))
        .map_err(|_| "Invalid connection URI".to_string())?;
    let authority = url
        .as_str()
        .strip_prefix("mongodb://")
        .and_then(|value| value.split_once('@'))
        .map(|(userinfo, _)| userinfo)
        .ok_or_else(|| "Invalid connection URI".to_string())?;
    authority
        .split_once(':')
        .map(|(_, password)| password.to_string())
        .ok_or_else(|| "Invalid connection URI".to_string())
}

/// The forms `password` takes inside a runtime URI, taken from [`runtime_uri`] itself (the code that
/// builds the URI the driver gets: the `url` crate's user-info encoding, and the MongoDB path), not
/// re-implemented: they differ from a plain percent-encoding (`! $ & ' ( ) * + ,` stay as they are).
/// Without the raw password itself; empty for a password that needs no encoding.
pub fn encoded_password_forms(password: &str) -> Vec<String> {
    let mut forms = Vec::new();
    for template in ["postgresql://u@h/d", "mongodb://u@h/d"] {
        let Ok(uri) = runtime_uri(template, password) else {
            continue;
        };
        let form = uri
            .split_once("://")
            .and_then(|(_, rest)| rest.split_once('@'))
            .and_then(|(userinfo, _)| userinfo.split_once(':'))
            .map(|(_, encoded)| encoded.to_owned());
        if let Some(form) = form.filter(|form| form != password && !forms.contains(form)) {
            forms.push(form);
        }
    }
    forms
}

pub use crate::credentials::SecretKind;
use crate::credentials::{self, CredentialStore};

/// A connection URI that may carry a password: wiped when dropped, `Debug` prints nothing of it,
/// and its text can only be read inside this crate (to hand it to a driver, the tunnel plan or
/// [`RuntimeUri::tool_endpoint`], which gives a native tool's connection as parts with the password as a
/// [`engine_net::Secret`]). The app keeps the one of an open session in this type to open the session's siblings.
///
/// ```compile_fail,E0624
/// fn read(uri: engine_connect::records::RuntimeUri) {
///     let _ = uri.expose(); // crate-private
/// }
/// ```
#[derive(Clone)]
pub struct RuntimeUri(zeroize::Zeroizing<String>);

impl RuntimeUri {
    pub fn new(uri: impl Into<String>) -> Self {
        Self(zeroize::Zeroizing::new(uri.into()))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// This address with `password` as its Oracle wallet password (see [`with_wallet_password`]).
    #[must_use]
    pub fn with_wallet_password(&self, password: &str) -> Self {
        Self::new(with_wallet_password(&self.0, password))
    }

    /// This address with `password` as its Sentinel password (see [`with_sentinel_password`]).
    #[must_use]
    pub fn with_sentinel_password(&self, password: &str) -> Self {
        Self::new(with_sentinel_password(&self.0, password))
    }

    /// This address with `token` as its DynamoDB session token (see [`with_session_token`]).
    #[must_use]
    pub fn with_session_token(&self, token: &str) -> Self {
        Self::new(with_session_token(&self.0, token))
    }

    /// The text, for tests only.
    #[cfg(any(test, feature = "testing"))]
    pub fn expose_for_test(&self) -> &str {
        &self.0
    }
}

impl From<String> for RuntimeUri {
    fn from(uri: String) -> Self {
        Self::new(uri)
    }
}

impl From<&str> for RuntimeUri {
    fn from(uri: &str) -> Self {
        Self::new(uri)
    }
}

impl std::fmt::Debug for RuntimeUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RuntimeUri(<hidden>)")
    }
}

/// Why the connectable URI of a saved connection could not be made. The messages are the ones the
/// front ends show (and [`is_missing_password_error`] reads).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum RuntimeUriError {
    /// The connection saves its password and the store has none.
    #[error("{}", missing_password_error())]
    MissingPassword,
    /// The credential store holds the password but cannot hand it over (a locked or denied key, a
    /// damaged app database): said as it is, never as "not found".
    #[error("Saved password could not be read: {0}")]
    Store(String),
    /// The persisted URI cannot carry the password (see [`runtime_uri`]).
    #[error("{0}")]
    Invalid(String),
}

/// Resolves the connectable URI for a saved connection: the persisted URI
/// plus its saved password when the user opted into saving it.
pub fn resolve_runtime_uri(conn: &SavedConnection) -> Result<RuntimeUri, String> {
    resolve_runtime_uri_with(conn, &*credentials::default_store(), None)
        .map(RuntimeUri::new)
        .map_err(|error| error.to_string())
}

/// [`resolve_runtime_uri`] over any credential store (the Connector's). A connection that does not
/// save its password uses `session`, the one typed for this run of the app, when there is one.
pub(crate) fn resolve_runtime_uri_with(
    conn: &SavedConnection,
    store: &dyn CredentialStore,
    session: Option<&str>,
) -> Result<String, RuntimeUriError> {
    // DynamoDB: a secret key typed for this run (temporary keys the saved ones no longer are) wins over the saved one.
    let password = if conn.save_password && !(conn.kind == ConnectionKind::Dynamodb && session.is_some()) {
        let account = conn.id.to_string();
        // No store at all is "no password"; any other failure to read is its own error.
        let load = |account: &str| match store.load(SecretKind::Database, account) {
            Ok(password) => Ok(password),
            Err(credentials::CredentialError::NoKeyring) => Ok(None),
            Err(error) => Err(RuntimeUriError::Store(error.to_string())),
        };
        match load(&account.to_uppercase())? {
            Some(password) => Some(password),
            None => load(&account)?,
        }
    } else {
        session.map(str::to_owned)
    };
    let uri = resolve_runtime_uri_from(conn, password.as_deref())?;
    let uri = match load_wallet_password(conn, store)? {
        Some(wallet) => with_wallet_password(&uri, &wallet),
        None => uri,
    };
    let uri = match load_sentinel_password(conn, store)? {
        Some(sentinel) => with_sentinel_password(&uri, &sentinel),
        None => uri,
    };
    Ok(match load_session_token(conn, store)? {
        Some(token) => with_session_token(&uri, &token),
        None => uri,
    })
}

/// [`load_session_token`] for a front end (the dialog's Test button).
pub fn saved_session_token(conn: &SavedConnection, store: &dyn CredentialStore) -> Result<Option<String>, String> {
    load_session_token(conn, store).map_err(|error| error.to_string())
}

/// The session token saved for a DynamoDB connection with temporary keys (read the way the password is). Any other
/// connection reads nothing.
fn load_session_token(conn: &SavedConnection, store: &dyn CredentialStore) -> Result<Option<String>, RuntimeUriError> {
    if conn.kind != ConnectionKind::Dynamodb || !uri_has_session_token(&conn.uri) {
        return Ok(None);
    }
    let account = conn.id.to_string();
    let load = |account: &str| match store.load(SecretKind::SessionToken, account) {
        Ok(token) => Ok(token),
        Err(credentials::CredentialError::NoKeyring) => Ok(None),
        Err(error) => Err(RuntimeUriError::Store(error.to_string())),
    };
    let found = match load(&account.to_uppercase())? {
        Some(token) => Some(token),
        None => load(&account)?,
    };
    Ok(found.filter(|token| !token.is_empty()))
}

/// [`load_sentinel_password`] for a front end (the dialog's Test button).
pub fn saved_sentinel_password(conn: &SavedConnection, store: &dyn CredentialStore) -> Result<Option<String>, String> {
    load_sentinel_password(conn, store).map_err(|error| error.to_string())
}

/// The Sentinel password saved for a Redis connection that names Sentinels (read the way the
/// password is: the record's id in capitals, else in lowercase). Any other connection reads nothing:
/// a store that is locked does not matter to it.
fn load_sentinel_password(conn: &SavedConnection, store: &dyn CredentialStore) -> Result<Option<String>, RuntimeUriError> {
    if conn.kind != ConnectionKind::Redis || !uri_has_sentinels(&conn.uri) {
        return Ok(None);
    }
    let account = conn.id.to_string();
    let load = |account: &str| match store.load(SecretKind::SentinelPassword, account) {
        Ok(password) => Ok(password),
        Err(credentials::CredentialError::NoKeyring) => Ok(None),
        Err(error) => Err(RuntimeUriError::Store(error.to_string())),
    };
    let found = match load(&account.to_uppercase())? {
        Some(password) => Some(password),
        None => load(&account)?,
    };
    Ok(found.filter(|password| !password.is_empty()))
}

/// [`load_wallet_password`] for a front end (the dialog's Test button).
pub fn saved_wallet_password(conn: &SavedConnection, store: &dyn CredentialStore) -> Result<Option<String>, String> {
    load_wallet_password(conn, store).map_err(|error| error.to_string())
}

/// The wallet password saved for an Oracle connection that names a wallet (read the way the
/// password is: the record's id in capitals, else in lowercase). A connection without a wallet
/// reads nothing: a store that is locked does not matter to it.
fn load_wallet_password(conn: &SavedConnection, store: &dyn CredentialStore) -> Result<Option<String>, RuntimeUriError> {
    if conn.kind != ConnectionKind::Oracle || !uri_has_wallet(&conn.uri) {
        return Ok(None);
    }
    let account = conn.id.to_string();
    let load = |account: &str| match store.load(SecretKind::WalletPassword, account) {
        Ok(password) => Ok(password),
        Err(credentials::CredentialError::NoKeyring) => Ok(None),
        Err(error) => Err(RuntimeUriError::Store(error.to_string())),
    };
    let found = match load(&account.to_uppercase())? {
        Some(password) => Some(password),
        None => load(&account)?,
    };
    Ok(found.filter(|password| !password.is_empty()))
}

/// The connectable URI of a saved connection from a password that was already read (`None`: the
/// store has none, or none was typed for this run). A connection that saves its password needs
/// one; one that does not connects without it.
pub(crate) fn resolve_runtime_uri_from(
    conn: &SavedConnection,
    password: Option<&str>,
) -> Result<String, RuntimeUriError> {
    let password = if conn.save_password {
        password.ok_or(RuntimeUriError::MissingPassword)?
    } else {
        password.unwrap_or_default()
    };
    runtime_uri(&conn.uri, password)
        .map(with_default_postgres_database)
        .map_err(RuntimeUriError::Invalid)
}

/// A PostgreSQL URI without a database makes libpq/tokio-postgres connect to a
/// database named after the user, which usually does not exist. The form
/// treats Database as optional, so default to the `postgres` maintenance DB
/// unless the URI names one via path or `dbname=`.
pub fn with_default_postgres_database(uri: String) -> String {
    let lower = uri.get(..13).unwrap_or(&uri).to_ascii_lowercase();
    if !(lower.starts_with("postgres://") || lower.starts_with("postgresql://")) {
        return uri;
    }
    let Ok(mut url) = url::Url::parse(&uri) else {
        return uri;
    };
    let has_path_db = !url.path().trim_matches('/').is_empty();
    let has_query_db = url.query_pairs().any(|(key, _)| key == "dbname");
    if has_path_db || has_query_db {
        return uri;
    }
    url.set_path("/postgres");
    url.to_string()
}

/// The URI schemes [`redact_secrets`] treats as the start of a connection string (lowercase).
const URI_MARKERS: [&str; 25] = [
    "postgres://",
    "postgresql://",
    "sqlite://",
    "duckdb://",
    "mongodb://",
    "mongodb+srv://",
    "mysql://",
    "mariadb://",
    "redis://",
    "rediss://",
    "clickhouse://",
    "sqlserver://",
    "mssql://",
    "oracle://",
    "db2://",
    "firebird://",
    "trino://",
    "cassandra://",
    "elasticsearch://",
    "opensearch://",
    "kafka://",
    "nats://",
    "dynamodb://",
    "http://",
    "https://",
];

/// Key names whose value is a password in a connection string (`password=...`, `Pwd=...`).
const PASSWORD_KEYS: [&str; 3] = ["password", "passwd", "pwd"];

/// Removes credentials from driver error text before it reaches the UI: drivers echo connection
/// strings in some failure modes. A URI (any letter case) is replaced whole: it ends at whitespace
/// or a quote, except that a userinfo reaches to the last `@` before the next `/`, so a password
/// holding a quote or a space does not end it early. `password=` / `pwd=` pairs (`;`, `&` or
/// space separated, quoted or not) keep their key and lose their value.
pub fn redact_secrets(message: &str) -> String {
    redact_password_pairs(&redact_uris(message))
}

/// [`redact_secrets`] that also masks every exact value of `secrets` (and the forms a password
/// takes inside a URI) wherever it appears: for a caller that has the saved secrets of the
/// connection the text is about.
pub fn redact_secrets_with(message: &str, secrets: &[&str]) -> String {
    let mut forms: Vec<String> = Vec::new();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        forms.push((*secret).to_owned());
        forms.extend(encoded_password_forms(secret));
    }
    // The longest first: a secret that holds another is masked whole.
    forms.sort_by_key(|form| std::cmp::Reverse(form.len()));
    let mut redacted = message.to_owned();
    for form in &forms {
        redacted = redacted.replace(form.as_str(), "***");
    }
    redact_secrets(&redacted)
}

fn redact_uris(message: &str) -> String {
    let mut redacted = message.to_string();
    let mut from = 0;
    loop {
        // ASCII lowercase keeps every byte offset of `redacted`.
        let lower = redacted[from..].to_ascii_lowercase();
        let Some((offset, marker)) = URI_MARKERS
            .iter()
            .filter_map(|marker| lower.find(marker).map(|at| (at, *marker)))
            .min_by_key(|(at, marker)| (*at, std::cmp::Reverse(marker.len())))
        else {
            return redacted;
        };
        let start = from + offset;
        let after = &redacted[start + marker.len()..];
        let region_end = after.find(['/', '\n']).unwrap_or(after.len());
        let token = match after[..region_end].rfind('@') {
            Some(at) => {
                at + 1
                    + after[at + 1..]
                        .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                        .unwrap_or(after.len() - at - 1)
            }
            None => after
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .unwrap_or(after.len()),
        };
        let end = start + marker.len() + token;
        redacted.replace_range(start..end, "<redacted-uri>");
        from = start + "<redacted-uri>".len();
    }
}

fn redact_password_pairs(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    let bytes = message.as_bytes();
    let mut out = String::with_capacity(message.len());
    let mut at = 0;
    while at < message.len() {
        let key = PASSWORD_KEYS
            .iter()
            .find(|key| lower[at..].starts_with(**key));
        let Some(key) = key else {
            let next = message[at..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&message[at..at + next]);
            at += next;
            continue;
        };
        let mut cursor = at + key.len();
        // A JSON member (`"password": "x"`, `"password_hash": "x"`: the name goes on after the key, and a server may echo a request
        // body in its error text) has `:` for its separator, and its value may start on the next line.
        let name_start = bytes[..at].iter().rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_')).map_or(0, |found| found + 1);
        let json = name_start > 0 && bytes[name_start - 1] == b'"' && {
            let mut end = cursor;
            while bytes.get(end).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') {
                end += 1;
            }
            let mut colon = end + 1;
            while bytes.get(colon).is_some_and(u8::is_ascii_whitespace) {
                colon += 1;
            }
            let found = bytes.get(end) == Some(&b'"') && bytes.get(colon) == Some(&b':');
            if found {
                cursor = colon;
            }
            found
        };
        let blank = |b: &u8| if json { b.is_ascii_whitespace() } else { *b == b' ' || *b == b'\t' };
        while bytes.get(cursor).is_some_and(|b| blank(b) && !json) {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&if json { b':' } else { b'=' }) {
            out.push_str(&message[at..at + key.len()]);
            at += key.len();
            continue;
        }
        cursor += 1;
        while bytes.get(cursor).is_some_and(blank) {
            cursor += 1;
        }
        let value_end = match bytes.get(cursor) {
            Some(&quote @ (b'\'' | b'"')) => {
                // Up to the closing quote; a backslash or a doubled quote keeps the value going.
                let mut end = cursor + 1;
                while end < bytes.len() {
                    if bytes[end] == b'\\' {
                        end += 2;
                    } else if bytes[end] == quote {
                        if bytes.get(end + 1) == Some(&quote) {
                            end += 2;
                        } else {
                            end += 1;
                            break;
                        }
                    } else {
                        end += 1;
                    }
                }
                end.min(bytes.len())
            }
            // A JSON value that is null, a number or a boolean ends at the next `,`, `}` or `]`.
            _ if json => message[cursor..]
                .find(|c: char| c.is_whitespace() || matches!(c, ',' | '}' | ']'))
                .map_or(bytes.len(), |end| cursor + end),
            Some(b'{') => message[cursor..].find('}').map_or(bytes.len(), |close| cursor + close + 1),
            _ => message[cursor..]
                .find(|c: char| c.is_whitespace() || c == ';' || c == '&')
                .map_or(bytes.len(), |end| cursor + end),
        };
        let value_end = value_end.max(cursor);
        let value = &message[cursor..value_end];
        // What stands before the value stays as written (`password = `).
        out.push_str(&message[at..cursor]);
        let (open, close) = match value.as_bytes().first() {
            Some(b'\'') => ("'", "'"),
            Some(b'"') => ("\"", "\""),
            Some(b'{') => ("{", "}"),
            _ => ("", ""),
        };
        let inner = value.trim_matches(['\'', '"', '{', '}']);
        // Nothing to hide in an empty value or one that is already masked (`'********'`).
        if inner.chars().all(|c| c == '*') {
            out.push_str(value);
        } else {
            out.push_str(open);
            out.push_str("***");
            out.push_str(close);
        }
        at = value_end;
    }
    out
}

/// Adds the global connect timeout (Settings › Query & Connections) to a
/// PostgreSQL / MongoDB URI that carries none of its own; `0` and other
/// connection kinds leave the URI as it is.
pub fn with_default_connect_timeout(uri: String, kind: ConnectionKind, seconds: u32) -> String {
    let (key, value) = match kind {
        ConnectionKind::Postgres => ("connect_timeout", u64::from(seconds)),
        ConnectionKind::Mongodb => ("connectTimeoutMS", u64::from(seconds) * 1000),
        _ => return uri,
    };
    if seconds == 0
        || uri
            .to_ascii_lowercase()
            .contains(&format!("{}=", key.to_ascii_lowercase()))
    {
        return uri;
    }
    let mut uri = uri;
    let after_scheme = uri.find("://").map_or(0, |at| at + 3);
    let has_path_or_query = uri[after_scheme..].contains(['/', '?']);
    if !has_path_or_query && kind == ConnectionKind::Mongodb {
        uri.push('/');
    }
    uri.push(if uri.contains('?') { '&' } else { '?' });
    uri.push_str(&format!("{key}={value}"));
    uri
}

/// Whether `zone` can be a session time zone: a zone name or an offset (`UTC`, `Asia/Tokyo`,
/// `+07:00`, `-03:30`), a name's characters and nothing else, so it can be put inside a quoted
/// statement or a URI without escaping.
pub fn is_session_time_zone(zone: &str) -> bool {
    !zone.is_empty()
        && zone.len() <= 64
        && zone.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_+-/:".contains(&byte))
}

/// Whether a connection of `kind` takes `zone` as its session time zone: ClickHouse's `session_timezone`
/// (23.6 or later) takes an IANA name, never an offset.
pub fn takes_session_time_zone(kind: ConnectionKind, zone: &str) -> bool {
    is_session_time_zone(zone) && !(kind == ConnectionKind::Clickhouse && zone.starts_with(['+', '-']))
}

/// The kinds whose sessions take a time zone from tablex (see [`with_session_time_zone`]).
pub const fn supports_session_time_zone(kind: ConnectionKind) -> bool {
    matches!(
        kind,
        ConnectionKind::Postgres | ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse
    )
}

/// Puts the connection's session time zone into its URI, the way each driver takes it: PostgreSQL as the
/// startup option `-c TimeZone=<zone>` (the session's `SET TIME ZONE`), MySQL and MariaDB as `time_zone=`
/// (the driver runs `SET time_zone = '<zone>'` on each connection it opens), ClickHouse as the
/// `session_timezone` setting. Other kinds, an empty or malformed zone, and a URI that sets the zone
/// itself are left as they are; a PostgreSQL URI with startup `options` of its own gets the zone added.
pub fn with_session_time_zone(uri: String, kind: ConnectionKind, zone: &str) -> String {
    let zone = zone.trim();
    if !supports_session_time_zone(kind) || !is_session_time_zone(zone) {
        return uri;
    }
    let encode = |text: &str| -> String {
        text.bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || b"_-./:".contains(&byte) {
                    char::from(byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect()
    };
    let (key, value) = match kind {
        ConnectionKind::Postgres => ("options", encode(&format!("-c TimeZone={}", postgres_time_zone(zone)))),
        ConnectionKind::Clickhouse => ("session_timezone", encode(zone)),
        _ => ("time_zone", encode(zone)),
    };
    let mut uri = uri;
    let mut found = None;
    if let Some(query_start) = uri.find('?').map(|at| at + 1) {
        let mut offset = query_start;
        for pair in uri[query_start..].split('&') {
            if pair.split('=').next().is_some_and(|name| name.eq_ignore_ascii_case(key)) {
                found = Some((offset, offset + pair.len()));
                break;
            }
            offset += pair.len() + 1;
        }
    }
    match found {
        // PostgreSQL's `options` already holds the URI's own startup options (a search_path, a pooler's
        // endpoint): the zone is added to them, unless they set one. The value stays percent-encoded as it is.
        Some((start, end)) if kind == ConnectionKind::Postgres => {
            let own = uri[start..end].replace("%3D", "=").replace("%3d", "=").to_ascii_lowercase();
            if !own.contains("timezone=") {
                uri.insert_str(end, &format!("%20{value}"));
            }
        }
        Some(_) => {}
        None => {
            uri.push(if uri.contains('?') { '&' } else { '?' });
            uri.push_str(&format!("{key}={value}"));
        }
    }
    uri
}

/// The zone as PostgreSQL's `TimeZone` setting reads it. A name stays as it is; an offset (`+07:00`) would be
/// read as a POSIX zone, whose sign is the other way round (`UTC-7`), so it becomes the quoted POSIX form
/// (`<+07:00>-07:00`), exact for half and quarter hours too.
fn postgres_time_zone(zone: &str) -> String {
    let Some((sign, digits)) = zone.split_at_checked(1).filter(|(sign, _)| matches!(*sign, "+" | "-")) else {
        return zone.to_owned();
    };
    let (hours, minutes) = digits.split_once(':').unwrap_or((digits, ""));
    let digits_only = |text: &str, most: usize| !text.is_empty() && text.len() <= most && text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits_only(hours, 2) || !(minutes.is_empty() || digits_only(minutes, 2) && minutes.len() == 2) {
        return zone.to_owned();
    }
    let amount = if minutes.is_empty() || minutes == "00" { hours.to_owned() } else { format!("{hours}:{minutes}") };
    let opposite = if sign == "+" { '-' } else { '+' };
    format!("<{sign}{amount}>{opposite}{amount}")
}

/// A plain saved record for tests in other modules (and the app's, with the `testing` feature).
#[cfg(any(test, feature = "testing"))]
pub fn tests_record_for(id: &str) -> SavedConnectionRecord {
    SavedConnectionRecord {
        id: id.to_string(),
        name: "fixture".into(),
        uri: "postgresql://localhost/app".into(),
        db_type: DB_TYPE_POSTGRESQL.to_string(),
        color_hex: "#34C759".to_string(),
        save_password: false,
        save_proxy_password: false,
        network_settings_json: "{}".to_string(),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: String::new(),
        overrides_json: String::new(),
    }
}

#[cfg(test)]
mod sign_in_tests {
    use super::*;

    #[test]
    fn a_user_name_is_set_with_everything_else_kept_byte_for_byte() {
        for (before, after) in [
            ("postgresql://old@db.example.com:5432/shop?sslmode=require&application_name=a%20b", "postgresql://new@db.example.com:5432/shop?sslmode=require&application_name=a%20b"),
            ("postgresql://db.example.com/shop", "postgresql://new@db.example.com/shop"),
            ("mongodb://old@a.example.com:27017,b.example.com:27018/shop?replicaSet=r0&authSource=admin", "mongodb://new@a.example.com:27017,b.example.com:27018/shop?replicaSet=r0&authSource=admin"),
            ("kafka://old@b1:9092,b2:9092?sasl=scram-sha-256", "kafka://new@b1:9092,b2:9092?sasl=scram-sha-256"),
            ("cassandra://old@h1,h2/keyspace", "cassandra://new@h1,h2/keyspace"),
            ("nats://old@n1.example.com?servers=n2.example.com", "nats://new@n1.example.com?servers=n2.example.com"),
            ("redis://:@cache.example.com/0", "redis://new:@cache.example.com/0"),
            ("redis://old:@cache.example.com/0", "redis://new:@cache.example.com/0"),
            ("oracle://old@db.example.com/SVC", "oracle://new@db.example.com/SVC"),
        ] {
            assert_eq!(with_uri_user(before, "new").as_deref(), Ok(after), "{before}");
        }
    }

    #[test]
    fn a_user_name_with_special_characters_reads_back_as_it_was_given() {
        let user = "dom\\a b:c@d/e?f#g%41h,i";
        for uri in ["postgresql://old@db.example.com/shop", "mongodb://a.example.com,b.example.com/shop", "kafka://old@b1,b2?sasl=plain"] {
            let out = with_uri_user(uri, user).unwrap();
            assert_eq!(user_of_uri(&out).as_deref(), Some(user), "{out}");
            assert_eq!(out.matches('@').count(), 1, "{out}");
            assert!(!out.contains(' ') && !out.contains('#'), "{out}");
        }
        let url = url::Url::parse(&with_uri_user("mysql://old@db.example.com/shop", user).unwrap()).unwrap();
        assert_eq!(percent_encoding::percent_decode_str(url.username()).decode_utf8_lossy(), user);
    }

    #[test]
    fn a_uri_whose_user_cannot_be_set_is_refused() {
        assert!(with_uri_user("postgresql://db.example.com/shop?user=old", "new").unwrap_err().contains("option"));
        assert!(with_uri_user("postgresql:///shop?host=/var/run/postgresql", "new").is_err());
    }

    #[test]
    fn only_a_user_and_password_sign_in_can_be_set() {
        use ConnectionKind::*;
        for (kind, uri) in [
            (Sqlite, "sqlite:///tmp/a.db"),
            (Duckdb, "duckdb:///tmp/a.db"),
            (Nats, "nats://n.example.com?auth=token"),
            (Nats, "nats://n.example.com?auth=nkey"),
            (Nats, "nats://n.example.com?auth=creds&creds=%2Ftmp%2Fa.creds"),
            (Nats, "nats://n.example.com?client_cert=%2Fa&client_key=%2Fb"),
            (Nats, "nats://n.example.com?auth=none"),
            (Elasticsearch, "elasticsearch://es.example.com?api_key="),
            (Mongodb, "mongodb://m.example.com/?authMechanism=MONGODB-X509"),
            (Kafka, "kafka://b.example.com?tls=true&client_cert=%2Fa&client_key=%2Fb"),
            (Kafka, "kafka://b.example.com"),
            (Postgres, "postgresql://db.example.com/shop?sslcert=%2Fa&sslkey=%2Fb"),
            (Postgres, "postgresql://db.example.com/shop"),
        ] {
            assert!(sign_in_refusal(kind, uri, false).is_some(), "{uri}");
        }
        for (kind, uri, new_user) in [
            (Postgres, "postgresql://app@db.example.com/shop?sslcert=%2Fa&sslkey=%2Fb", false),
            (Postgres, "postgresql://db.example.com/shop?user=app", false),
            (Postgres, "postgresql://db.example.com/shop", true),
            (Redis, "redis://cache.example.com", false),
            (Clickhouse, "clickhouse://ch.example.com", false),
            (Nats, "nats://app@n.example.com", false),
            (Kafka, "kafka://app@b.example.com?sasl=plain", false),
            (Mongodb, "mongodb://app@m.example.com/?authMechanism=SCRAM-SHA-256", false),
        ] {
            assert_eq!(sign_in_refusal(kind, uri, new_user), None, "{uri}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_storage::connection::SavedConnectionRecord;

    fn record(id: &str, name: &str, db_type: &str, uri: &str) -> SavedConnectionRecord {
        SavedConnectionRecord {
            id: id.to_string(),
            name: name.to_string(),
            uri: uri.to_string(),
            db_type: db_type.to_string(),
            color_hex: "#34C759".to_string(),
            save_password: false,
            save_proxy_password: false,
            network_settings_json: r#"{"ssh":{"isEnabled":false},"proxy":{"isEnabled":false}}"#
                .to_string(),
            is_pinned: false,
            last_connected: None,
            created_at: 1_700_000_000.0,
            updated_at: 1_700_000_000.0,
            connection_type: String::new(),
            overrides_json: String::new(),
        }
    }

    #[test]
    fn global_connect_timeout_fills_in_only_when_the_uri_has_none() {
        use super::with_default_connect_timeout as with;
        assert_eq!(
            with("postgres://u@h/db".into(), ConnectionKind::Postgres, 7),
            "postgres://u@h/db?connect_timeout=7"
        );
        assert_eq!(
            with(
                "postgres://u@h/db?sslmode=require".into(),
                ConnectionKind::Postgres,
                7
            ),
            "postgres://u@h/db?sslmode=require&connect_timeout=7"
        );
        assert_eq!(
            with("mongodb://h".into(), ConnectionKind::Mongodb, 5),
            "mongodb://h/?connectTimeoutMS=5000"
        );
        // The connection's own timeout, zero, and other kinds win.
        let own = "postgres://u@h/db?connect_timeout=3";
        assert_eq!(with(own.into(), ConnectionKind::Postgres, 7), own);
        assert_eq!(
            with("postgres://h/db".into(), ConnectionKind::Postgres, 0),
            "postgres://h/db"
        );
        assert_eq!(
            with("sqlite:///x.db".into(), ConnectionKind::Sqlite, 9),
            "sqlite:///x.db"
        );
    }

    #[test]
    fn the_session_time_zone_goes_into_the_uri_the_way_each_driver_takes_it() {
        use super::with_session_time_zone as with;
        assert_eq!(
            with("postgres://u@h/db".into(), ConnectionKind::Postgres, "Asia/Tokyo"),
            "postgres://u@h/db?options=-c%20TimeZone%3DAsia/Tokyo"
        );
        assert_eq!(
            with("postgres://u@h/db?sslmode=require".into(), ConnectionKind::Postgres, "+07:00"),
            "postgres://u@h/db?sslmode=require&options=-c%20TimeZone%3D%3C%2B07%3E-07"
        );
        // An offset is sent as the POSIX form, whose sign is the other way round, so +07:00 is not read as UTC-7.
        for (zone, posix) in [
            ("+07:00", "<+07>-07"),
            ("-03:00", "<-03>+03"),
            ("+05:30", "<+05:30>-05:30"),
            ("+05:45", "<+05:45>-05:45"),
            ("-9:30", "<-9:30>+9:30"),
            ("+7", "<+7>-7"),
            ("UTC", "UTC"),
            ("Asia/Tokyo", "Asia/Tokyo"),
        ] {
            assert_eq!(super::postgres_time_zone(zone), posix, "{zone}");
        }
        assert_eq!(with("mysql://h/db".into(), ConnectionKind::Mysql, "UTC"), "mysql://h/db?time_zone=UTC");
        assert_eq!(with("mariadb://h/db?x=1".into(), ConnectionKind::Mariadb, "-03:30"), "mariadb://h/db?x=1&time_zone=-03:30");
        assert_eq!(
            with("clickhouse://h/db".into(), ConnectionKind::Clickhouse, "Europe/Paris"),
            "clickhouse://h/db?session_timezone=Europe/Paris"
        );
        // The URI's own option wins; other kinds, an empty zone and anything that is not a name stay as they are.
        let own = "postgres://u@h/db?options=-c%20TimeZone%3DUTC";
        assert_eq!(with(own.into(), ConnectionKind::Postgres, "Asia/Tokyo"), own);
        let own = "postgres://u@h/db?options=-c%20timezone=UTC&sslmode=require";
        assert_eq!(with(own.into(), ConnectionKind::Postgres, "Asia/Tokyo"), own);
        // Startup options of its own get the zone added to them, wherever `options` stands in the query.
        assert_eq!(
            with("postgres://u@h/db?options=-c%20search_path%3Dapp".into(), ConnectionKind::Postgres, "Asia/Tokyo"),
            "postgres://u@h/db?options=-c%20search_path%3Dapp%20-c%20TimeZone%3DAsia/Tokyo"
        );
        assert_eq!(
            with("postgres://u@h/db?sslmode=require&options=endpoint%3Dep-1&application_name=x".into(), ConnectionKind::Postgres, "-03:30"),
            "postgres://u@h/db?sslmode=require&options=endpoint%3Dep-1%20-c%20TimeZone%3D%3C-03:30%3E%2B03:30&application_name=x"
        );
        let own = "mysql://h/db?time_zone=UTC";
        assert_eq!(with(own.into(), ConnectionKind::Mysql, "+02:00"), own);
        assert_eq!(with("sqlserver://h".into(), ConnectionKind::Mssql, "UTC"), "sqlserver://h");
        for bad in ["", "  ", "UTC'; DROP", "a b", "x\"y", "é"] {
            assert_eq!(with("mysql://h/db".into(), ConnectionKind::Mysql, bad), "mysql://h/db", "{bad:?}");
        }
        assert!(super::is_session_time_zone("America/Argentina/Buenos_Aires") && super::is_session_time_zone("-03:30"));
        use super::takes_session_time_zone as takes;
        assert!(takes(ConnectionKind::Clickhouse, "Asia/Tokyo") && takes(ConnectionKind::Postgres, "+07:00") && takes(ConnectionKind::Mysql, "-03:30"));
        assert!(!takes(ConnectionKind::Clickhouse, "+07:00") && !takes(ConnectionKind::Clickhouse, "-03:30") && !takes(ConnectionKind::Postgres, "a b"));
    }

    #[test]
    fn redaction_covers_every_driver_scheme() {
        for uri in [
            "clickhouse://default:hunter2@ch.example.com:8123/db",
            "https://default:hunter2@ch.example.com:8443/db",
            "http://default:hunter2@ch.example.com/db",
            "rediss://default:hunter2@cache.example.com:6380/0",
            "sqlserver://sa:hunter2@db.example.com:1433/app?encrypt=true",
            "mssql://sa:hunter2@db.example.com/app",
            "redis://default:hunter2@cache.example.com/0",
        ] {
            let redacted = redact_secrets(&format!("connect failed for {uri} (refused)"));
            assert!(!redacted.contains("hunter2"), "{redacted}");
            assert!(
                redacted.contains("<redacted-uri>") && redacted.ends_with("(refused)"),
                "{redacted}"
            );
        }
    }

    #[test]
    fn redaction_keeps_the_rest_of_a_message_that_ends_with_a_url() {
        for (message, expected) in [
            (
                "could not connect to postgres://u:hunter2@db.example.com:5432/app",
                "could not connect to <redacted-uri>",
            ),
            (
                "failed: redis://default:hunter2@cache.example.com/0",
                "failed: <redacted-uri>",
            ),
            (
                "see https://user:hunter2@host/x then retry",
                "see <redacted-uri> then retry",
            ),
            (
                "clickhouse://default:hunter2@ch.example.com",
                "<redacted-uri>",
            ),
            (
                "a user@example.com wrote postgres://u:hunter2@h/d",
                "a user@example.com wrote <redacted-uri>",
            ),
            (
                "no url here, user@example.com",
                "no url here, user@example.com",
            ),
        ] {
            assert_eq!(redact_secrets(message), expected, "{message}");
        }
    }

    #[test]
    fn redaction_handles_multiple_uris_and_trailing_text() {
        let redacted = redact_secrets(
            "dial postgres://alice:hunter2@db1:5432/x then postgres://bob:p@db2:5432/y failed",
        );
        assert!(!redacted.contains("hunter2"));
        assert!(!redacted.contains("alice:"));
        assert!(redacted.contains("<redacted-uri>"));
    }

    #[test]
    fn the_encoded_password_forms_are_the_ones_the_runtime_uri_carries() {
        let password = "pa!ss'w@rd%1 x(y)*+,";
        let forms = encoded_password_forms(password);
        assert!(!forms.is_empty());
        for uri in [
            runtime_uri("postgresql://u@h:5432/d", password).unwrap(),
            runtime_uri("mongodb://u@h1,h2/d", password).unwrap(),
        ] {
            assert!(
                forms.iter().any(|form| uri.contains(form.as_str())),
                "{uri} vs {forms:?}"
            );
        }
        // Not a plain percent-encoding: the characters the user-info set keeps are kept.
        assert!(
            forms
                .iter()
                .any(|form| form.contains('!') && form.contains('\'')),
            "{forms:?}"
        );
        assert!(forms.iter().all(|form| form != password));
        assert!(encoded_password_forms("plainpassword").is_empty());
    }

    #[test]
    fn maps_persisted_types_to_kinds() {
        assert_eq!(
            ConnectionKind::from_persisted(DB_TYPE_POSTGRESQL),
            Some(ConnectionKind::Postgres)
        );
        assert_eq!(
            ConnectionKind::from_persisted(DB_TYPE_SQLITE),
            Some(ConnectionKind::Sqlite)
        );
        assert_eq!(
            ConnectionKind::from_persisted(DB_TYPE_MONGODB),
            Some(ConnectionKind::Mongodb)
        );
        assert_eq!(
            ConnectionKind::from_persisted(DB_TYPE_MYSQL),
            Some(ConnectionKind::Mysql)
        );
        assert_eq!(
            ConnectionKind::from_persisted(DB_TYPE_MARIADB),
            Some(ConnectionKind::Mariadb)
        );
        assert_eq!(
            ConnectionKind::from_persisted(DB_TYPE_REDIS),
            Some(ConnectionKind::Redis)
        );
    }

    #[test]
    fn the_sentinel_password_is_an_option_of_its_own_that_a_saved_uri_never_keeps() {
        let typed = "redis://app:pw@s1.example.com:26379?mode=sentinel&master=main&sentinel_user=watch&sentinel_password=w%26w";
        assert_eq!(sentinel_password_option_of_uri(typed).as_deref(), Some("w&w"));
        assert_eq!(sanitized_uri(typed).unwrap(), "redis://app@s1.example.com:26379?mode=sentinel&master=main&sentinel_user=watch");
        assert_eq!(
            with_sentinel_password("redis://h?mode=sentinel&sentinel_password=old&master=m", "n w"),
            "redis://h?mode=sentinel&master=m&sentinel_password=n+w"
        );
        assert!(uri_has_sentinels(typed) && !uri_has_sentinels("redis://h?mode=cluster") && !uri_has_sentinels("redis://h"));
        assert_eq!(redis_mode_of_uri("redis://h?mode=CLUSTER"), Some("cluster"));
        assert_eq!(redis_mode_of_uri("redis://h?mode=standalone"), None);
        assert_eq!(redis_mode_of_uri("duckdb:///x.db?mode=ro"), None);
        // A shared URL keeps the deployment and the Sentinels' user name, never the password.
        assert_eq!(public_connection_uri(typed).unwrap(), "redis://app@s1.example.com:26379?mode=sentinel&master=main&sentinel_user=watch");
    }

    #[test]
    fn redis_type_loads_enabled() {
        let conn =
            SavedConnection::from_record(&record("c1", "My Redis", "redis", "redis://localhost"));
        assert!(!conn.disabled);
        assert_eq!(conn.kind, ConnectionKind::Redis);
        assert_eq!(conn.name, "My Redis");
    }

    #[test]
    fn supported_types_load_enabled() {
        let conn = SavedConnection::from_record(&record(
            "c2",
            "Local PG",
            DB_TYPE_POSTGRESQL,
            "postgresql://localhost/app",
        ));
        assert!(!conn.disabled);
        assert_eq!(conn.kind, ConnectionKind::Postgres);
    }

    #[test]
    fn sql_family_loads_enabled_and_maps_to_its_driver_id() {
        for (db_type, kind, driver_id) in [
            (DB_TYPE_POSTGRESQL, ConnectionKind::Postgres, "postgresql"),
            (DB_TYPE_SQLITE, ConnectionKind::Sqlite, "sqlite"),
            (DB_TYPE_MYSQL, ConnectionKind::Mysql, "mysql"),
            (DB_TYPE_MARIADB, ConnectionKind::Mariadb, "mariadb"),
        ] {
            let conn = SavedConnection::from_record(&record("c", "n", db_type, "x://h/d"));
            assert!(!conn.disabled, "{db_type} loads enabled");
            assert_eq!(conn.kind, kind);
            assert_eq!(
                kind.driver_id(),
                driver_id,
                "installed driver id of {db_type}"
            );
        }
        // PostgreSQL's URI scheme is not its driver id.
        assert_eq!(ConnectionKind::Postgres.expected_scheme(), "postgres");
    }

    #[test]
    fn mongodb_type_loads_enabled() {
        let conn = SavedConnection::from_record(&record(
            "c3",
            "My Mongo",
            "mongodb",
            "mongodb://localhost",
        ));
        assert!(!conn.disabled);
        assert_eq!(conn.kind, ConnectionKind::Mongodb);
    }

    #[test]
    fn validates_mongodb_scheme() {
        assert!(validate_uri(ConnectionKind::Mongodb, "mongodb://localhost:27017").is_ok());
        assert!(validate_uri(ConnectionKind::Mongodb, "mongodb+srv://cluster.example.com").is_ok());
        assert!(validate_uri(
            ConnectionKind::Mongodb,
            "mongodb://root@192.0.2.11:27017,192.0.2.12:27017,192.0.2.13:27017/"
        )
        .is_ok());
        assert!(validate_uri(ConnectionKind::Mongodb, "postgresql://localhost").is_err());
    }

    #[test]
    fn matches_swift_uuid_text_case_insensitively_by_parsing() {
        let conn = SavedConnection::from_record(&record(
            "11111111-1111-1111-1111-111111111111",
            "Local PG",
            DB_TYPE_POSTGRESQL,
            "postgresql://localhost/app",
        ));
        assert!(conn.matches_id("11111111-1111-1111-1111-111111111111"));
        assert!(conn.matches_id(
            "11111111-1111-1111-1111-111111111111"
                .to_uppercase()
                .as_str()
        ));
        assert!(!conn.matches_id("not-a-uuid"));
    }

    #[test]
    fn a_saved_password_that_is_not_in_the_store_is_a_typed_missing_password() {
        let mut saved = SavedConnection::from_record(&SavedConnectionRecord {
            id: "ABCDEFAB-1234-4ABC-8DEF-0123456789AB".into(),
            name: "n".into(),
            uri: "postgresql://alice@db.example.com:5432/app".into(),
            db_type: DB_TYPE_POSTGRESQL.into(),
            color_hex: String::new(),
            save_password: true,
            save_proxy_password: false,
            network_settings_json: "{}".into(),
            is_pinned: false,
            last_connected: None,
            created_at: 0.0,
            updated_at: 0.0,
            connection_type: String::new(),
            overrides_json: String::new(),
        });
        let missing = resolve_runtime_uri_from(&saved, None).unwrap_err();
        assert_eq!(missing, RuntimeUriError::MissingPassword);
        assert!(is_missing_password_error(&missing.to_string()));
        let uri = resolve_runtime_uri_from(&saved, Some("pw")).unwrap();
        assert!(
            uri.starts_with("postgresql://alice:pw@db.example.com"),
            "{uri}"
        );
        // A connection that does not save its password needs none.
        saved.save_password = false;
        assert!(resolve_runtime_uri_from(&saved, None).is_ok());
        // A URI that cannot carry a password is the other typed case, with the old text.
        saved.save_password = true;
        saved.uri = "not a uri".into();
        let invalid = resolve_runtime_uri_from(&saved, Some("pw")).unwrap_err();
        assert_eq!(
            invalid,
            RuntimeUriError::Invalid("Invalid connection URI".into())
        );
        assert_eq!(invalid.to_string(), "Invalid connection URI");
    }

    #[test]
    fn a_store_that_cannot_be_read_is_not_reported_as_a_missing_password() {
        struct Denied;
        impl CredentialStore for Denied {
            fn load(&self, _: SecretKind, _: &str) -> Result<Option<String>, credentials::CredentialError> {
                Err(credentials::CredentialError::Platform("master key is missing".into()))
            }
            fn write(&self, _: SecretKind, _: &str, _: &str) -> Result<(), credentials::CredentialError> {
                Ok(())
            }
            fn delete(&self, _: SecretKind, _: &str) -> Result<(), credentials::CredentialError> {
                Ok(())
            }
        }
        let saved = SavedConnection::from_record(&SavedConnectionRecord {
            id: "ABCDEFAB-1234-4ABC-8DEF-0123456789AB".into(),
            name: "n".into(),
            uri: "postgresql://alice@db.example.com:5432/app".into(),
            db_type: DB_TYPE_POSTGRESQL.into(),
            color_hex: String::new(),
            save_password: true,
            save_proxy_password: false,
            network_settings_json: "{}".into(),
            is_pinned: false,
            last_connected: None,
            created_at: 0.0,
            updated_at: 0.0,
            connection_type: String::new(),
            overrides_json: String::new(),
        });
        let error = resolve_runtime_uri_with(&saved, &Denied, None).unwrap_err();
        assert_eq!(error, RuntimeUriError::Store("master key is missing".into()));
        assert!(!is_missing_password_error(&error.to_string()));
    }

    #[test]
    fn storage_connection_id_matches_persisted_uuid_case() {
        assert_eq!(
            storage_connection_id("abcdefab-1234-4abc-8def-0123456789ab"),
            "ABCDEFAB-1234-4ABC-8DEF-0123456789AB"
        );
        assert_eq!(storage_connection_id("not-a-uuid"), "not-a-uuid");
    }

    #[test]
    fn sanitizes_and_rehydrates_passwords_with_special_characters() {
        let original = "postgresql://user:p@ss:word@host:5432/app";

        let sanitized = sanitized_uri(original).expect("sanitize");
        assert_eq!(sanitized, "postgresql://user@host:5432/app");
        assert!(!sanitized.contains("p@ss"), "password removed for storage");

        let runtime = runtime_uri(&sanitized, "p@ss:word").expect("runtime uri");
        assert!(
            runtime.contains("user:p%40ss%3Aword@host:5432/app"),
            "password must be percent-encoded into userinfo: {runtime}"
        );
        assert!(
            !runtime.contains("p@ss:word@"),
            "raw special characters must not appear unencoded: {runtime}"
        );
    }

    #[test]
    fn postgres_scheme_aliases_match_for_saved_password_reuse() {
        assert!(persisted_uris_match(
            ConnectionKind::Postgres,
            "postgres://alice@localhost/app",
            "postgresql://alice@localhost/app",
        ));
    }

    #[test]
    fn the_order_of_the_options_does_not_break_saved_password_reuse() {
        let same = |kind, left, right| persisted_uris_match(kind, left, right);
        let search = ConnectionKind::Elasticsearch;
        assert!(same(search, "elasticsearch://h:9200?tls_verify=false&secure=true&api_key=", "elasticsearch://h:9200?api_key=&tls_verify=false&secure=true"));
        assert!(same(search, "opensearch://a@h:9200?secure=true", "elasticsearch://a@h:9200?secure=true"));
        assert!(same(ConnectionKind::Kafka, "kafka://a@b1:9092,b2:9093?tls=true&sasl=PLAIN", "kafka://a@b1:9092,b2:9093?sasl=PLAIN&tls=true"));
        assert!(same(ConnectionKind::Mysql, "mysql://a@h:3306/shop", "mysql://a@h:3306/shop"));
        assert!(same(ConnectionKind::Postgres, "postgres://a@h/shop?sslmode=require&application_name=x", "postgresql://a@h/shop?application_name=x&sslmode=require"));
        assert!(!same(ConnectionKind::Postgres, "postgresql://a@h/shop?sslmode=require", "postgresql://a@h/shop?sslmode=disable"));
        // Another server, user or option is another connection.
        assert!(!same(search, "elasticsearch://h:9200?secure=true&api_key=", "elasticsearch://other:9200?api_key=&secure=true"));
        assert!(!same(search, "elasticsearch://h:9200?secure=true&api_key=", "elasticsearch://h:9200?secure=false&api_key="));
        assert!(!same(ConnectionKind::Kafka, "kafka://a@b1:9092?tls=true", "kafka://b@b1:9092?tls=true"));
        assert!(!same(ConnectionKind::Nats, "nats://a@h:4222?servers=x&servers=y", "nats://a@h:4222?servers=y&servers=x"));
    }

    #[test]
    fn mongodb_query_order_does_not_break_saved_password_reuse() {
        assert!(persisted_uris_match(
            ConnectionKind::Mongodb,
            "mongodb://alice@localhost/app?authSource=admin&retryWrites=true",
            "mongodb://alice@localhost/app?retryWrites=true&authSource=admin",
        ));
        assert!(persisted_uris_match(
            ConnectionKind::Mongodb,
            "mongodb://alice@cluster-a:27017,cluster-b:27017/app?authSource=admin&retryWrites=true",
            "mongodb://alice@cluster-a:27017,cluster-b:27017/app?retryWrites=true&authSource=admin",
        ));
        assert!(!persisted_uris_match(
            ConnectionKind::Mongodb,
            "mongodb://cluster-a:27017,cluster-b:27017/app",
            "mongodb://cluster-c:27017,cluster-d:27017/app",
        ));
        assert!(!persisted_uris_match(
            ConnectionKind::Postgres,
            "not-a-uri",
            "not-a-uri",
        ));
    }

    #[test]
    fn empty_password_runtime_uri_is_the_persisted_uri() {
        let stored = "sqlite:///Users/dev/app.db";
        assert_eq!(runtime_uri(stored, "").unwrap(), stored);
    }

    #[test]
    fn runtime_uri_normalizes_sqlite_scheme_case() {
        assert_eq!(
            runtime_uri("SQLITE:///Users/dev/app.db", "").unwrap(),
            "sqlite:///Users/dev/app.db"
        );
    }

    #[test]
    fn runtime_uri_normalizes_mongodb_scheme_case() {
        assert_eq!(
            runtime_uri("MONGODB://mongo.example.test/app", "").unwrap(),
            "mongodb://mongo.example.test/app"
        );
    }

    #[test]
    fn rehydrates_password_in_mongodb_seed_list() {
        let stored = "mongodb://root@192.0.2.11:27017,192.0.2.12:27017,192.0.2.13:27017/";

        let runtime = runtime_uri(stored, "p@ss:word").expect("runtime uri");

        assert_eq!(
            runtime,
            "mongodb://root:p%40ss%3Aword@192.0.2.11:27017,192.0.2.12:27017,192.0.2.13:27017/"
        );
    }

    #[test]
    fn sanitizes_password_in_mongodb_seed_list() {
        let original = "mongodb://root:p%40ss%3Aword@192.0.2.11:27017,192.0.2.12:27017/";

        assert_eq!(
            sanitized_uri(original).expect("sanitized uri"),
            "mongodb://root@192.0.2.11:27017,192.0.2.12:27017/"
        );
    }

    #[test]
    fn validates_scheme_against_connection_kind() {
        assert!(validate_uri(ConnectionKind::Postgres, "postgres://h/db").is_ok());
        assert!(validate_uri(ConnectionKind::Postgres, "postgresql://h/db").is_ok());
        assert!(validate_uri(ConnectionKind::Postgres, "sqlite://x.db").is_err());
        assert!(validate_uri(ConnectionKind::Sqlite, "sqlite://x.db").is_ok());
        assert!(validate_uri(ConnectionKind::Sqlite, "mysql://h/db").is_err());
        assert!(validate_uri(ConnectionKind::Sqlite, "not-a-uri").is_err());
        assert!(validate_uri(ConnectionKind::Mysql, "mysql://h/db").is_ok());
        assert!(validate_uri(ConnectionKind::Mariadb, "mariadb://h/db").is_ok());
        assert!(validate_uri(ConnectionKind::Redis, "redis://h/0").is_ok());
        assert!(validate_uri(ConnectionKind::Redis, "rediss://h:6380/2").is_ok());
        assert!(validate_uri(ConnectionKind::Redis, "mysql://h/db").is_err());
    }

    #[test]
    fn sanitizes_driver_passwords_for_all_sql_and_redis_schemes() {
        for uri in [
            "mysql://user:secret@host/db",
            "mariadb://user:secret@host/db",
            "redis://user:secret@host/0",
        ] {
            let sanitized = sanitized_uri(uri).expect("sanitize URI");
            assert!(
                !sanitized.contains("secret"),
                "password leaked in {sanitized}"
            );
        }
    }

    #[test]
    fn sanitize_rejects_invalid_uris_without_leaking_them() {
        let error = sanitized_uri("::not a uri::").expect_err("invalid");
        assert_eq!(error, "Invalid connection URI");
        assert!(!error.contains("not a uri"));
    }

    #[test]
    fn public_uri_drops_secret_query_options_but_keeps_routing_options() {
        let uri = "mongodb://alice:secret@localhost/app?authSource=admin&accessToken=topsecret&retryWrites=true#private";
        assert_eq!(
            public_connection_uri(uri).unwrap(),
            "mongodb://alice@localhost/app?authSource=admin&retryWrites=true"
        );
        assert_eq!(
            public_connection_uri("mongodb://host/app?custom=unknown-value&tls=true").unwrap(),
            "mongodb://host/app?tls=true"
        );
    }

    #[test]
    fn a_shared_db2_uri_keeps_how_it_encrypts_but_not_its_password_or_schema() {
        assert_eq!(
            public_connection_uri(
                "db2://db2inst1:secret@h:50443/SAMPLE?tls=true&ca_cert=%2Fca.pem&server_name=db.internal&security=encrypted&currentSchema=APP&connect_timeout=5"
            )
            .unwrap(),
            "db2://db2inst1@h:50443/SAMPLE?tls=true&ca_cert=%2Fca.pem&server_name=db.internal&security=encrypted"
        );
        assert!(validate_uri(ConnectionKind::Db2, "db2://u@h/SAMPLE").is_ok());
        assert!(validate_uri(ConnectionKind::Db2, "oracle://u@h/SAMPLE").is_err());
        assert_eq!(ConnectionKind::from_persisted("db2"), Some(ConnectionKind::Db2));
        assert_eq!((ConnectionKind::Db2.driver_id(), ConnectionKind::Db2.expected_scheme()), ("db2", "db2"));
        assert!(ConnectionKind::Db2.is_supported());
        // The whole URI goes from an error text.
        let redacted = redact_secrets("failed db2://u:hunter2@h:50000/SAMPLE now");
        assert!(redacted.starts_with("failed ") && redacted.ends_with(" now") && !redacted.contains("hunter2") && !redacted.contains("SAMPLE"), "{redacted}");
    }

    #[test]
    fn a_cassandra_uri_with_contact_points_loses_its_password_and_keeps_its_routing() {
        let uri = "cassandra://app:s%2Fcr%40t@c1.internal:9043,c2.internal:9043/shop?datacenter=dc1&consistency=quorum&tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fca.pem&page_size=500";
        assert_eq!(
            sanitized_uri(uri).unwrap(),
            "cassandra://app@c1.internal:9043,c2.internal:9043/shop?datacenter=dc1&consistency=quorum&tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fca.pem&page_size=500"
        );
        assert!(validate_uri(ConnectionKind::Cassandra, uri).is_ok());
        assert!(validate_uri(ConnectionKind::Cassandra, "cassandra://h").is_ok());
        assert!(validate_uri(ConnectionKind::Cassandra, "cassandra://").is_err());
        assert!(validate_uri(ConnectionKind::Cassandra, "trino://h/x").is_err());
        assert!(validate_uri(ConnectionKind::Trino, "cassandra://h").is_err());
        // The password goes back in the way the driver reads it (percent-encoded, after the user).
        let runtime = runtime_uri("cassandra://app@c1:9042,c2:9042/shop?tls=true", "p/w@:#").unwrap();
        assert!(runtime.starts_with("cassandra://app:") && runtime.ends_with("@c1:9042,c2:9042/shop?tls=true"), "{runtime}");
        assert!(!runtime.contains("p/w@"), "{runtime}");
        // A shared copy keeps the routing options and drops what it does not know.
        assert_eq!(
            public_connection_uri("cassandra://app:pw@c1:9042,c2/shop?datacenter=dc1&consistency=one&ca_cert=%2Fca.pem&secret=x").unwrap(),
            "cassandra://app@c1:9042,c2/shop?datacenter=dc1&consistency=one&ca_cert=%2Fca.pem"
        );
        assert_eq!(ConnectionKind::from_persisted("cassandra"), Some(ConnectionKind::Cassandra));
        assert_eq!((ConnectionKind::Cassandra.driver_id(), ConnectionKind::Cassandra.expected_scheme()), ("cassandra", "cassandra"));
        assert!(ConnectionKind::Cassandra.is_supported() && !ConnectionKind::Cassandra.applies_batches_atomically());
        let redacted = redact_secrets("failed cassandra://u:hunter2@h:9042,h2/ks now");
        assert!(!redacted.contains("hunter2"), "{redacted}");
    }

    #[test]
    fn a_nats_uri_is_valid_for_its_kind_loses_its_password_and_keeps_its_routing() {
        let uri = "nats://alice:s%2Fcr%40t@n1.internal:4222?servers=n2.internal:4222&auth=password&tls=true&ca_cert=%2Fetc%2Fca.pem";
        assert_eq!(
            sanitized_uri(uri).unwrap(),
            "nats://alice@n1.internal:4222?servers=n2.internal:4222&auth=password&tls=true&ca_cert=%2Fetc%2Fca.pem"
        );
        assert!(validate_uri(ConnectionKind::Nats, uri).is_ok());
        assert!(validate_uri(ConnectionKind::Nats, "nats://h").is_ok());
        assert!(validate_uri(ConnectionKind::Nats, "redis://h").is_err());
        assert!(validate_uri(ConnectionKind::Redis, "nats://h").is_err());
        // A token and an NKey seed are the connection's password: stored apart from the URI like any other.
        let runtime = runtime_uri("nats://@n1.internal:4222?auth=token", "tok/en").unwrap();
        assert!(runtime.contains("tok%2Fen") && runtime.starts_with("nats://"), "{runtime}");
        assert_eq!(ConnectionKind::from_persisted("nats"), Some(ConnectionKind::Nats));
        assert_eq!((ConnectionKind::Nats.driver_id(), ConnectionKind::Nats.expected_scheme()), ("nats", "nats"));
        assert!(ConnectionKind::Nats.is_supported() && !ConnectionKind::Nats.applies_batches_atomically());
        for text in ["failed nats://u:hunter2@h:4222 now", "failed nats://:hunter2@h:4222?auth=token now"] {
            assert!(!redact_secrets(text).contains("hunter2"), "{text}");
        }
        assert!(is_auth_failure("NATS authentication failed: Authorization Violation"));
        assert!(is_auth_failure("nats: authorization violation"));
        // AWS error codes count for a DynamoDB connect only, and a refused permission is no failed sign-in.
        for code in ["ExpiredTokenException", "UnrecognizedClientException", "SignatureDoesNotMatch", "InvalidSignatureException"] {
            let message = format!("the server says no ({code})");
            assert!(is_auth_failure_of(ConnectionKind::Dynamodb, &message), "{message}");
            assert!(!is_auth_failure_of(ConnectionKind::Postgres, &message), "{message}");
        }
        assert!(!is_auth_failure_of(ConnectionKind::Dynamodb, "not allowed to list the tables (AccessDeniedException)"));
    }

    #[test]
    fn a_nats_copy_signs_in_the_way_the_original_does_and_holds_no_secret() {
        let routing = "tls=true&tls_first=true&tls_verify=false&ca_cert=%2Fca.pem&client_cert=%2Fc.pem&client_key=%2Fc.key&tls_server_name=n.example.com&discover=false&name=tablex&servers=b%3A4222%2Cc%3A4222";
        for (user, auth) in [
            ("", "auth=none"),
            ("alice@", ""),
            ("alice@", "auth=password"),
            ("", "auth=token"),
            ("", "auth=nkey"),
            ("", "auth=creds&creds=%2Fhome%2Fa.creds"),
        ] {
            let options = [auth, routing].iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join("&");
            let uri = format!("nats://{user}n1.internal:4222?{options}");
            // As the form saves it (with no password) and as one with its password still in it.
            let with_password = uri.replacen(&format!("//{user}"), &format!("//{}:hunter2@", user.trim_end_matches('@')), 1);
            for original in [uri.clone(), with_password] {
                let mut record = record(&Uuid::new_v4().to_string(), "n", DB_TYPE_NATS, &original);
                record.save_password = false;
                let copy = duplicate_record(&record, &Uuid::new_v4().to_string(), 1.0).unwrap();
                let exported = export_connection_configs_with(&[record.clone()], &|_| Ok(None)).unwrap();
                let imported = stage_connection_configs_with(&exported, 1.0, &[]).unwrap();
                for shared in [&copy.uri, &imported[0].uri] {
                    assert_eq!(shared, &uri, "{original}");
                }
                assert_eq!(SavedConnection::from_record(&copy).expects_password(), auth == "auth=token" || auth == "auth=nkey" || !user.is_empty(), "{auth}");
            }
        }
        // What can carry a secret never leaves: user information among the servers, a secret where a mode or a user stands.
        for (uri, shared) in [
            ("nats://h?servers=u%3Ahunter2%40h2%3A4222&tls=true", "nats://h?tls=true"),
            ("nats://h?servers=b,u:hunter2@h2&tls=true", "nats://h?tls=true"),
            ("nats://h?auth=hunter2", "nats://h"),
            ("nats://hunter2@h?auth=token", "nats://h?auth=token"),
            ("nats://:hunter2@h?auth=nkey&jwt=hunter2", "nats://h?auth=nkey"),
        ] {
            assert_eq!(public_connection_uri(uri).unwrap(), shared, "{uri}");
            assert!(!sanitized_uri(uri).unwrap().replace("jwt=hunter2", "").contains("hunter2"), "{uri}");
        }
        // The options are a NATS matter: another kind's `auth` or `servers` stays out of its copy.
        assert_eq!(public_connection_uri("redis://h?auth=hunter2&servers=x&name=y").unwrap(), "redis://h");
    }

    /// Every option the NATS driver reads is one a copy keeps: a new one has to be decided on here.
    #[test]
    fn every_option_the_nats_driver_parses_is_shareable() {
        let source = include_str!("../../dbengine-nats/src/config.rs");
        let arms = source.split_once("match key.to_ascii_lowercase().as_str() {").expect("the driver's option match").1;
        let arms = arms.split_once("_ => {}").expect("its last arm").0;
        let parsed: Vec<&str> = arms
            .lines()
            .filter_map(|line| line.trim().split_once("=>").map(|(pattern, _)| pattern))
            .filter(|pattern| pattern.starts_with('"'))
            .flat_map(|pattern| pattern.split('|').map(|name| name.trim().trim_matches('"')))
            .collect();
        assert!(parsed.len() >= 14 && parsed.contains(&"auth") && parsed.contains(&"name"), "{parsed:?}");
        for option in parsed {
            assert!(is_shareable_option("nats://h", option), "the NATS driver reads `{option}`: decide whether a shared URI keeps it");
        }
    }

    #[test]
    fn an_elasticsearch_uri_loses_its_password_or_api_key_and_keeps_its_routing() {
        let uri = "elasticsearch://elastic:s%2Fcr%40t@es.internal:9200/search?secure=true&ca_cert=%2Fetc%2Fca.pem&system_indices=true";
        assert_eq!(
            sanitized_uri(uri).unwrap(),
            "elasticsearch://elastic@es.internal:9200/search?secure=true&ca_cert=%2Fetc%2Fca.pem&system_indices=true"
        );
        assert!(validate_uri(ConnectionKind::Elasticsearch, uri).is_ok());
        assert!(validate_uri(ConnectionKind::Elasticsearch, "opensearch://admin@h?secure=true").is_ok());
        assert!(validate_uri(ConnectionKind::Elasticsearch, "trino://h/x").is_err());
        assert!(validate_uri(ConnectionKind::Trino, "elasticsearch://h").is_err());
        // The password goes back, encoded, after the user.
        let runtime = runtime_uri("elasticsearch://elastic@es.internal:9200?secure=true", "p/w@:#").unwrap();
        assert!(runtime.starts_with("elasticsearch://elastic:") && runtime.contains("@es.internal:9200"), "{runtime}");
        assert!(!runtime.contains("p/w@") && !uri_uses_api_key(&runtime), "{runtime}");
        // An API key is the secret of a connection whose saved URI says so (`api_key=` without a value): it is kept out of the saved
        // URI, in the store, and put back as the option, encoded the way the driver reads it.
        let keyed = "opensearch://es.internal:9200/search?secure=true&api_key=VnVhQ2ZHY0JDZGJrUW0tZTVhT3g6dWkybHAyYXhUTm1zeWFrdzl0dk5udw%3D%3D&ca_cert=%2Fca.pem";
        assert_eq!(password_option_of_uri(keyed).as_deref(), Some("VnVhQ2ZHY0JDZGJrUW0tZTVhT3g6dWkybHAyYXhUTm1zeWFrdzl0dk5udw=="));
        let saved = sanitized_uri(keyed).unwrap();
        assert_eq!(saved, "opensearch://es.internal:9200/search?secure=true&ca_cert=%2Fca.pem&api_key=");
        assert!(uri_uses_api_key(&saved) && password_option_of_uri(&saved).is_none());
        assert_eq!(sanitized_uri(&saved).unwrap(), saved, "saving it again changes nothing");
        let runtime = runtime_uri(&saved, "a+b/c==:d").unwrap();
        assert_eq!(runtime, "opensearch://es.internal:9200/search?secure=true&ca_cert=%2Fca.pem&api_key=a%2Bb%2Fc%3D%3D%3Ad");
        assert_eq!(runtime_uri(&saved, "").unwrap(), saved);
        // A shared copy keeps the routing options and the sign of the key, never its value.
        assert_eq!(
            public_connection_uri("elasticsearch://u:pw@es.internal:9200?secure=true&api_key=abc&system_indices=true&secret=x").unwrap(),
            "elasticsearch://u@es.internal:9200?secure=true&system_indices=true&api_key="
        );
        // The name of the option is read decoded, as the driver reads it: an encoded name keeps no key in the saved URI or the copy.
        let encoded = "elasticsearch://h:9200?secure=true&api%5Fkey=SECRET%3D%3D";
        assert_eq!(password_option_of_uri(encoded).as_deref(), Some("SECRET=="));
        for kept in [sanitized_uri(encoded).unwrap(), public_connection_uri(encoded).unwrap()] {
            assert!(!kept.contains("SECRET") && uri_uses_api_key(&kept), "{kept}");
        }
        // Another kind's `api_key` option is not this one.
        assert_eq!(password_option_of_uri("postgresql://u@h/db?api_key=abc"), None);
        assert!(!public_connection_uri("postgresql://u@h/db?api_key=abc").unwrap().contains("api_key"));
        assert_eq!(ConnectionKind::from_persisted("elasticsearch"), Some(ConnectionKind::Elasticsearch));
        assert_eq!(
            (ConnectionKind::Elasticsearch.driver_id(), ConnectionKind::Elasticsearch.expected_scheme()),
            ("elasticsearch", "elasticsearch")
        );
        assert!(ConnectionKind::Elasticsearch.is_supported() && !ConnectionKind::Elasticsearch.applies_batches_atomically());
        for text in ["failed elasticsearch://u:hunter2@h:9200 now", "failed opensearch://h:9200?api_key=hunter2 now"] {
            let redacted = redact_secrets(text);
            assert!(!redacted.contains("hunter2"), "{redacted}");
        }
    }

    /// A server echoes the request body in some errors (a duplicate key): the JSON members that hold a password keep their name and
    /// lose their value.
    #[test]
    fn the_password_of_a_json_member_in_an_error_text_is_hidden() {
        for (text, expected) in [
            ("duplicate field at [Source: {\"password\":\"hunter2\",\"password\":\"x\"}]", "duplicate field at [Source: {\"password\":\"***\",\"password\":\"***\"}]"),
            ("{\"password_hash\" :\n \"$2a$hunter2\"}", "{\"password_hash\" :\n \"***\"}"),
            ("{\"current_password\":\"hun\\\"ter2\",\"a\":\"b\"}", "{\"current_password\":\"***\",\"a\":\"b\"}"),
            // A value that is null, a number or a boolean: only it is hidden, not what follows.
            ("{\"password\":null,\"user\":\"bob\"}", "{\"password\":***,\"user\":\"bob\"}"),
            ("{\"password\": 12345 , \"user\":\"bob\"}", "{\"password\": *** , \"user\":\"bob\"}"),
            // `password=` pairs and a word that is no member name read as before.
            ("failed password=hunter2 now", "failed password=*** now"),
            ("the password field is empty", "the password field is empty"),
        ] {
            assert_eq!(redact_secrets(text), expected);
        }
    }

    #[test]
    fn a_firebird_uri_keeps_its_database_path_and_wire_crypt_but_not_its_password() {
        // An absolute Unix path (`//`), a Windows path (`%5C` and `/`) and an alias all survive a copy.
        for (uri, shared) in [
            ("firebird://SYSDBA:secret@h:3050//var/lib/firebird/data/app.fdb?charset=UTF8&role=R&wire_crypt=required&connect_timeout=5", "firebird://SYSDBA@h:3050//var/lib/firebird/data/app.fdb?wire_crypt=required"),
            ("firebird://SYSDBA:secret@h/C:%5Cdata%5Capp.fdb", "firebird://SYSDBA@h/C:%5Cdata%5Capp.fdb"),
            ("firebird://SYSDBA:secret@h/C:/data/app.fdb", "firebird://SYSDBA@h/C:/data/app.fdb"),
            ("firebird://SYSDBA:secret@h:3051/employee", "firebird://SYSDBA@h:3051/employee"),
        ] {
            assert_eq!(public_connection_uri(uri).unwrap(), shared);
            assert!(validate_uri(ConnectionKind::Firebird, uri).is_ok(), "{uri}");
        }
        assert!(validate_uri(ConnectionKind::Firebird, "db2://u@h/SAMPLE").is_err());
        assert_eq!(ConnectionKind::from_persisted("firebird"), Some(ConnectionKind::Firebird));
        assert_eq!((ConnectionKind::Firebird.driver_id(), ConnectionKind::Firebird.expected_scheme()), ("firebird", "firebird"));
        assert!(ConnectionKind::Firebird.is_supported());
        let redacted = redact_secrets("failed firebird://u:hunter2@h:3050/employee now");
        assert!(redacted.starts_with("failed ") && redacted.ends_with(" now") && !redacted.contains("hunter2") && !redacted.contains("employee"), "{redacted}");
    }

    #[test]
    fn a_copied_or_exported_mysql_uri_keeps_its_ssl_mode_but_not_its_certificate_paths() {
        // Dropping `ssl-mode` would silently weaken VERIFY_IDENTITY to the PREFERRED default.
        assert_eq!(
            public_connection_uri(
                "mysql://u:secret@h/db?ssl-mode=VERIFY_IDENTITY&ssl-ca=%2Fca.pem&ssl-key=%2Fkey.pem"
            )
            .unwrap(),
            "mysql://u@h/db?ssl-mode=VERIFY_IDENTITY"
        );
    }

    #[test]
    fn sqlite_hash_filename_survives_copy_duplicate_export_and_import_while_query_is_removed() {
        let uri =
            "sqlite:///tmp/accounts#archive.db?sqlite_extension=%2Ftmp%2Fsecret.dylib&token=secret";
        let expected = "sqlite:///tmp/accounts#archive.db";
        assert_eq!(public_connection_uri(uri).unwrap(), expected);
        let source = record(
            "11111111-1111-1111-1111-111111111111",
            "Local",
            DB_TYPE_SQLITE,
            uri,
        );
        let duplicate =
            duplicate_record(&source, "22222222-2222-2222-2222-222222222222", 2.0).unwrap();
        assert_eq!(duplicate.uri, expected);
        let export = export_connection_configs(&[source]).unwrap();
        let text = String::from_utf8(export.clone()).unwrap();
        assert!(text.contains("accounts#archive.db"));
        assert!(!text.contains("secret"));
        let imported = stage_connection_configs(&export, 3.0).unwrap();
        assert_eq!(imported[0].uri, expected);
        assert_eq!(runtime_uri(&imported[0].uri, "").unwrap(), expected);
    }

    #[test]
    fn duckdb_is_a_file_database_whose_path_is_kept_and_read_only_choice_is_shared() {
        assert_eq!(ConnectionKind::from_persisted(DB_TYPE_DUCKDB), Some(ConnectionKind::Duckdb));
        assert_eq!(ConnectionKind::Duckdb.driver_id(), "duckdb");
        assert_eq!(ConnectionKind::Duckdb.expected_scheme(), "duckdb");
        assert!(ConnectionKind::Duckdb.is_supported() && ConnectionKind::Duckdb.is_file_database());
        assert!(!ConnectionKind::Postgres.is_file_database());
        assert!(validate_uri(ConnectionKind::Duckdb, "duckdb:///tmp/a b#c.duckdb").is_ok());
        assert!(validate_uri(ConnectionKind::Duckdb, "DUCKDB://:memory:").is_ok());
        assert!(validate_uri(ConnectionKind::Duckdb, "sqlite:///tmp/a.db").is_err());
        assert!(validate_uri(ConnectionKind::Sqlite, "duckdb:///tmp/a.db").is_err());
        assert_eq!(
            sanitized_uri("DUCKDB:///tmp/my data#1.duckdb?mode=ro").unwrap(),
            "duckdb:///tmp/my data#1.duckdb?mode=ro"
        );
        // Shared: the path and the read-only choice; any other option is dropped.
        assert_eq!(
            public_connection_uri("duckdb:///tmp/a#b.duckdb?mode=ro&token=secret").unwrap(),
            "duckdb:///tmp/a#b.duckdb?mode=ro"
        );
        assert_eq!(
            public_connection_uri("duckdb:///tmp/a.duckdb?token=secret").unwrap(),
            "duckdb:///tmp/a.duckdb"
        );
        assert_eq!(redact_secrets("failed: duckdb:///tmp/a.duckdb done"), "failed: <redacted-uri> done");
        let mut file = SavedConnection::from_record(&record("c", "n", DB_TYPE_DUCKDB, "duckdb:///tmp/a.duckdb"));
        file.save_password = false;
        assert!(!file.expects_password());
    }

    #[test]
    fn duplicate_record_never_copies_keychain_flags_or_embedded_secrets() {
        let mut source = record(
            "11111111-1111-1111-1111-111111111111",
            "Production",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice:secret@host/app?accessToken=topsecret",
        );
        source.save_password = true;
        source.save_proxy_password = true;
        source.network_settings_json =
            r#"{"proxy":{"host":"proxy","password":"proxy-secret","opaque":"unknown-secret"}}"#
                .into();
        let copied =
            duplicate_record(&source, "22222222-2222-2222-2222-222222222222", 42.0).unwrap();
        assert_eq!(copied.name, "Production copy");
        assert!(!copied.save_password && !copied.save_proxy_password);
        assert_eq!(copied.uri, "postgresql://alice@host/app");
        assert!(!copied.network_settings_json.contains("proxy-secret"));
        assert!(!copied.network_settings_json.contains("unknown-secret"));
        assert_eq!(copied.last_connected, None);
        assert!(!copied.is_pinned);
        assert_eq!(source.name, "Production");
    }

    #[test]
    fn duplicating_a_connection_resets_agent_access_to_off() {
        let mut source = record(
            "11111111-1111-1111-1111-111111111111",
            "Warehouse",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice@host/app",
        );
        source.connection_type = "production".into();
        source.overrides_json =
            r#"{"agent.access":"read_write","results.page_size":50,"query.query_timeout_secs":30}"#
                .into();
        let copied =
            duplicate_record(&source, "22222222-2222-2222-2222-222222222222", 42.0).unwrap();
        let profile = crate::profile::ConnectionProfile::from_record(&copied);
        assert_eq!(
            profile.agent_level(),
            None,
            "the copy has no level of its own"
        );
        assert!(
            !copied.overrides_json.contains("agent"),
            "{}",
            copied.overrides_json
        );
        let settings = crate::profile::ProfileSettings::default();
        assert_eq!(
            settings.effective(&profile).agent_access,
            crate::profile::AgentAccess::Off,
            "so agents are off on the copy"
        );
        // Every other override and the type survive; the source is untouched.
        assert_eq!(
            profile.overrides.get("results.page_size"),
            Some(&crate::profile::OverrideValue::Number(50.0))
        );
        assert_eq!(
            profile.overrides.get("query.query_timeout_secs"),
            Some(&crate::profile::OverrideValue::Number(30.0))
        );
        assert_eq!(copied.connection_type, "production");
        assert!(source.overrides_json.contains("agent.access"));
        // Nothing but the level in the overrides: nothing is stored at all.
        source.overrides_json = r#"{"agent.access":"read"}"#.into();
        let bare = duplicate_record(&source, "33333333-3333-3333-3333-333333333333", 1.0).unwrap();
        assert_eq!(bare.overrides_json, "");
    }

    #[test]
    fn export_and_import_staging_never_carry_agent_access_or_any_override() {
        let mut source = record(
            "11111111-1111-1111-1111-111111111111",
            "Warehouse",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice@host/app",
        );
        source.connection_type = "production".into();
        source.overrides_json = r#"{"agent.access":"read_write"}"#.into();
        let exported = export_connection_configs(&[source]).unwrap();
        assert!(!String::from_utf8_lossy(&exported).contains("agent"));
        let staged = stage_connection_configs(&exported, 1.0).unwrap();
        assert_eq!(
            (
                staged[0].connection_type.as_str(),
                staged[0].overrides_json.as_str()
            ),
            ("", "")
        );
        // A file that smuggles the level in as a field is not read for it.
        let smuggled = String::from_utf8(exported.clone()).unwrap().replacen(
            "\"name\"",
            "\"overrides_json\":\"{\\\"agent.access\\\":\\\"read_write\\\"}\",\"name\"",
            1,
        );
        if let Ok(staged) = stage_connection_configs(smuggled.as_bytes(), 1.0) {
            assert_eq!(staged[0].overrides_json, "");
        }
    }

    #[test]
    fn config_export_and_staging_redact_secrets_and_reject_bad_input_before_storage() {
        let mut source = record(
            "11111111-1111-1111-1111-111111111111",
            "Production",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice:secret@host/app?password=secret",
        );
        source.save_password = true;
        source.network_settings_json =
            r#"{"proxy":{"host":"proxy","password":"proxy-secret","opaque":"unknown-secret"}}"#
                .into();
        let export = export_connection_configs(&[source]).unwrap();
        let json = String::from_utf8(export.clone()).unwrap();
        assert!(!json.contains("secret"));
        assert!(!json.contains("save_password"));
        let staged = stage_connection_configs(&export, 1_700_000_001.0).unwrap();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].uri, "postgresql://alice@host/app");
        assert!(!staged[0].save_password);
        assert_ne!(staged[0].id, "11111111-1111-1111-1111-111111111111");
        let with_secret = json.replace("alice@host", "alice:secret@host");
        assert!(stage_connection_configs(with_secret.as_bytes(), 1.0).is_err());
        assert!(stage_connection_configs(br#"{"version":2,"connections":[]}"#, 1.0).is_err());
        assert!(stage_connection_configs(&vec![b' '; 1_100_000], 1.0).is_err());
    }

    const SSH_NETWORK_JSON: &str = r#"{"ssh":{"isEnabled":true,"host":"bastion.example.com","port":2200,"user":"deploy","authMethod":"key","privateKeyPath":"/keys/id_ed25519","configHost":"bastion","remoteHost":"10.0.0.9","remotePort":"5432","allowLegacyAlgorithms":true,"saveSecrets":true,"password":"ssh-secret","passphrase":"key-secret"},"proxy":{"host":"proxy.example.com","isEnabled":true}}"#;

    #[test]
    fn duplicating_keeps_the_tunnel_but_none_of_its_secrets() {
        let mut source = record(
            "11111111-1111-1111-1111-111111111111",
            "Behind a bastion",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice@db.example.com/app",
        );
        source.network_settings_json = SSH_NETWORK_JSON.into();
        let copied =
            duplicate_record(&source, "22222222-2222-2222-2222-222222222222", 1.0).unwrap();
        let json = &copied.network_settings_json;
        assert!(
            !json.contains("ssh-secret") && !json.contains("key-secret"),
            "{json}"
        );
        let ssh = crate::tunnel::ssh::SshSettings::from_network_json(json);
        assert!(ssh.enabled, "a local duplicate keeps working");
        assert_eq!(
            (
                ssh.host.as_str(),
                ssh.port.as_str(),
                ssh.user.as_str(),
                ssh.key_path.as_str()
            ),
            ("bastion.example.com", "2200", "deploy", "/keys/id_ed25519")
        );
        assert_eq!(ssh.auth, crate::tunnel::ssh::SshAuthMethod::KeyFile);
        assert_eq!(
            (ssh.remote_host.as_str(), ssh.config_host.as_str()),
            ("10.0.0.9", "bastion")
        );
        assert!(ssh.allow_legacy_algorithms);
        assert!(
            !ssh.save_secrets,
            "the copy does not claim saved secrets, like save_password"
        );
        // Like the tunnel, the proxy of a local duplicate keeps working but not its secrets.
        assert!(
            json.contains(r#""proxy":{"host":"proxy.example.com","isEnabled":true,"saveSecrets":false}"#),
            "{json}"
        );
    }

    #[test]
    fn an_exported_or_imported_tunnel_is_off_and_carries_no_secret() {
        let mut source = record(
            "11111111-1111-1111-1111-111111111111",
            "Behind a bastion",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice@db.example.com/app",
        );
        source.network_settings_json = SSH_NETWORK_JSON.into();
        let export = export_connection_configs(&[source]).unwrap();
        let text = String::from_utf8(export.clone()).unwrap();
        assert!(
            !text.contains("ssh-secret") && !text.contains("key-secret"),
            "{text}"
        );
        let staged = stage_connection_configs(&export, 5.0).unwrap();
        let ssh =
            crate::tunnel::ssh::SshSettings::from_network_json(&staged[0].network_settings_json);
        assert!(!ssh.enabled, "a file never switches a tunnel on by itself");
        assert_eq!(ssh.host, "bastion.example.com");
        assert_eq!(ssh.user, "deploy");
        // A smuggled secret or key in the file is rejected before anything is stored.
        let tampered = text.replace(
            r#""authMethod": "key""#,
            r#""authMethod": "key", "password": "x""#,
        );
        assert_ne!(tampered, text);
        assert!(stage_connection_configs(tampered.as_bytes(), 1.0).is_err());
    }

    const ROUTE_NETWORK_JSON: &str = r#"{"ssh":{"isEnabled":true,"host":"bastion.example.com","port":"22","user":"deploy","authMethod":"agent","jumps":[{"host":"jump1.example.com","port":"2201","user":"hop1","authMethod":"password","privateKeyPath":"","password":"jump-secret"},{"host":"jump2.example.com","port":2202,"user":"hop2","authMethod":"key","privateKeyPath":"/keys/j2","passphrase":"jump-phrase"}]},"proxy":{"isEnabled":true,"kind":"socks5","host":"proxy.example.com","port":"1080","user":"px","password":"proxy-secret"}}"#;

    #[test]
    fn jumps_and_the_proxy_travel_in_a_file_but_switched_off_and_without_secrets() {
        let mut source = record(
            "22222222-2222-2222-2222-222222222222",
            "Behind a chain",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice@db.example.com/app",
        );
        source.network_settings_json = ROUTE_NETWORK_JSON.into();
        let export = export_connection_configs(&[source.clone()]).unwrap();
        let text = String::from_utf8(export.clone()).unwrap();
        for secret in ["jump-secret", "jump-phrase", "proxy-secret"] {
            assert!(!text.contains(secret), "{text}");
        }
        let staged = stage_connection_configs(&export, 5.0).unwrap();
        let route = crate::tunnel::ssh::SshSettings::parse(&staged[0].network_settings_json).unwrap();
        assert!(!route.enabled && !route.proxy.enabled && !route.routed());
        assert_eq!(route.jumps.len(), 2, "the jumps are kept");
        assert_eq!((route.jumps[0].host.as_str(), route.jumps[0].port.as_str()), ("jump1.example.com", "2201"));
        assert_eq!((route.jumps[1].port.as_str(), route.jumps[1].key_path.as_str()), ("2202", "/keys/j2"));
        assert_eq!((route.proxy.host.as_str(), route.proxy.user.as_str()), ("proxy.example.com", "px"));
        assert!(!route.save_secrets && !route.proxy.save_secrets);
        assert!(!SavedConnection::from_record(&staged[0]).ssh_tunnel);
        // A smuggled secret in a jump or in the proxy is rejected before anything is stored.
        for (from, to) in [
            (r#""host": "jump2.example.com""#, r#""host": "jump2.example.com", "password": "x""#),
            (r#""kind": "socks5""#, r#""kind": "socks5", "password": "x""#),
        ] {
            let tampered = text.replace(from, to);
            assert_ne!(tampered, text, "{from}");
            assert!(stage_connection_configs(tampered.as_bytes(), 1.0).is_err(), "{from}");
        }
        // A file cannot switch the proxy on either.
        let on = text.replace(r#""isEnabled": false"#, r#""isEnabled": true"#);
        assert!(stage_connection_configs(on.as_bytes(), 1.0).is_err());
        // A local duplicate keeps the whole route working, without any secret.
        let copy = duplicate_record(&source, "33333333-3333-3333-3333-333333333333", 9.0).unwrap();
        let kept = crate::tunnel::ssh::SshSettings::parse(&copy.network_settings_json).unwrap();
        assert!(kept.enabled && kept.proxy.enabled && kept.jumps.len() == 2);
        assert!(!copy.network_settings_json.contains("secret") && !copy.network_settings_json.contains("jump-phrase"));
        assert!(SavedConnection::from_record(&copy).ssh_tunnel);
    }

    #[test]
    fn a_proxy_alone_flags_the_connection_as_routed() {
        let mut source = record("3", "n", DB_TYPE_POSTGRESQL, "postgresql://h/d");
        for (json, routed) in [
            (r#"{"proxy":{"isEnabled":true}}"#, true),
            (r#"{"proxy":{"isEnabled":false}}"#, false),
            (r#"{"proxy":{"isEnabled":true,"kind":"ftp"}}"#, true),
            (r#"{"proxy":7}"#, true),
        ] {
            source.network_settings_json = json.into();
            assert_eq!(SavedConnection::from_record(&source).ssh_tunnel, routed, "{json}");
        }
    }

    #[test]
    fn two_records_with_non_uuid_ids_do_not_share_a_tunnel_flag() {
        let mut tunnelled = record("not-a-uuid-1", "a", DB_TYPE_POSTGRESQL, "postgresql://h/d");
        tunnelled.network_settings_json = r#"{"ssh":{"isEnabled":true}}"#.into();
        let plain = record("not-a-uuid-2", "b", DB_TYPE_POSTGRESQL, "postgresql://h2/d");
        let (a, b) = (
            SavedConnection::from_record(&tunnelled),
            SavedConnection::from_record(&plain),
        );
        // The flag belongs to the record it was read from, whatever the ids parse to.
        assert!(a.ssh_tunnel && !b.ssh_tunnel);
        let swapped = [
            SavedConnection::from_record(&plain),
            SavedConnection::from_record(&tunnelled),
        ];
        assert!(!swapped[0].ssh_tunnel && swapped[1].ssh_tunnel);
    }

    #[test]
    fn a_tunnel_switch_that_cannot_be_read_counts_as_a_tunnel() {
        let mut source = record("1", "n", DB_TYPE_POSTGRESQL, "postgresql://h/d");
        for (json, expected) in [
            ("{}", false),
            (r#"{"ssh":{"isEnabled":false}}"#, false),
            (r#"{"ssh":{"isEnabled":true}}"#, true),
            (r#"{"ssh":{"isEnabled":"yes"}}"#, true),
            (r#"{"ssh":5}"#, true),
            ("not json", true),
        ] {
            source.network_settings_json = json.into();
            assert_eq!(
                SavedConnection::from_record(&source).ssh_tunnel,
                expected,
                "{json}"
            );
        }
    }

    #[test]
    fn import_resets_allow_legacy_algorithms() {
        let mut source = record(
            "11111111-1111-1111-1111-111111111111",
            "Old appliance",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice@db.example.com/app",
        );
        source.network_settings_json = SSH_NETWORK_JSON.into();
        // A duplicate is the user's own: it keeps the choice. An export never writes it.
        let copy = duplicate_record(&source, "22222222-2222-2222-2222-222222222222", 1.0).unwrap();
        assert!(
            crate::tunnel::ssh::SshSettings::from_network_json(&copy.network_settings_json)
                .allow_legacy_algorithms
        );
        let export = export_connection_configs(&[source]).unwrap();
        assert!(!String::from_utf8(export.clone())
            .unwrap()
            .contains("allowLegacyAlgorithms"));
        // A file that sets it anyway (hand-made, or from another tool) is staged without it.
        let mut bundle: serde_json::Value = serde_json::from_slice(&export).unwrap();
        bundle["connections"][0]["network_settings"]["ssh"]["allowLegacyAlgorithms"] = true.into();
        let staged = stage_connection_configs(&serde_json::to_vec(&bundle).unwrap(), 2.0).unwrap();
        let ssh =
            crate::tunnel::ssh::SshSettings::from_network_json(&staged[0].network_settings_json);
        assert!(
            !ssh.allow_legacy_algorithms,
            "{}",
            staged[0].network_settings_json
        );
        assert!(!ssh.enabled);
    }

    #[test]
    fn a_remote_endpoint_survives_export_and_import_with_the_tunnel_off() {
        let mut source = record(
            "11111111-1111-1111-1111-111111111111",
            "Behind a bastion",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice@db.example.com/app",
        );
        source.network_settings_json = SSH_NETWORK_JSON.into();
        let staged =
            stage_connection_configs(&export_connection_configs(&[source]).unwrap(), 3.0).unwrap();
        let ssh =
            crate::tunnel::ssh::SshSettings::from_network_json(&staged[0].network_settings_json);
        assert_eq!(
            (ssh.remote_host.as_str(), ssh.remote_port.as_str()),
            ("10.0.0.9", "5432")
        );
        assert!(!ssh.enabled);
    }

    #[test]
    fn a_password_query_option_is_not_saved_and_is_found_for_the_store() {
        for (uri, kept) in [
            ("postgres://u@h/db?password=hunter2", "postgres://u@h/db"),
            ("postgres://u@h/db?sslmode=require&Password=hunter2&x=1", "postgres://u@h/db?sslmode=require&x=1"),
            ("mysql://u@h/db?pwd=hunter2", "mysql://u@h/db"),
            ("mongodb://u@h/db?authSource=admin&password=hunter2", "mongodb://u@h/db?authSource=admin"),
        ] {
            let sanitized = sanitized_uri(uri).unwrap();
            assert_eq!(sanitized, kept, "{uri}");
            assert_eq!(password_option_of_uri(uri).as_deref(), Some("hunter2"), "{uri}");
            assert_eq!(password_option_of_uri(&sanitized), None);
        }
        assert_eq!(password_option_of_uri("postgres://u@h/db?password=p%40ss").as_deref(), Some("p@ss"));
        // The userinfo password goes too, and a URI without the option is unchanged.
        assert_eq!(
            sanitized_uri("postgres://u:a@h/db?password=b").unwrap(),
            "postgres://u@h/db"
        );
        assert_eq!(sanitized_uri("postgres://u@h/db?sslmode=require").unwrap(), "postgres://u@h/db?sslmode=require");
    }

    #[test]
    fn a_mongodb_password_with_an_unencoded_slash_is_refused() {
        let uri = "mongodb://admin:pa/ss@db:27017/app";
        assert!(has_unencoded_mongodb_password(uri));
        assert_eq!(sanitized_uri(uri), Err(MONGODB_PASSWORD_ENCODING.to_string()));
        assert_eq!(validate_uri(ConnectionKind::Mongodb, uri), Err(MONGODB_PASSWORD_ENCODING.to_string()));
        assert!(sanitized_uri("mongodb://admin:pa%2Fss@db:27017/app").is_ok());
        // The `#` and the `/` of a password, also on SRV and with a numeric-looking user.
        for refused in [
            "mongodb://u:p/ss@h/db",
            "mongodb://u:p#ss@h/db",
            "mongodb+srv://u:p/ss@cluster.example.com/db",
            "mongodb://u:p/ss@h1:27017/db?replicaSet=rs",
            // A comma does not make a list of hosts of a user and a password.
            "mongodb://u:p,w/x@h/db",
        ] {
            assert!(has_unencoded_mongodb_password(refused), "{refused}");
            assert_eq!(validate_uri(ConnectionKind::Mongodb, refused), Err(MONGODB_PASSWORD_ENCODING.to_string()), "{refused}");
        }
        for fine in [
            "mongodb://h:27017/my@db",
            "mongodb://h:27017/my@db?authSource=admin",
            "mongodb://h1:27017,h2:27017/my@db",
            "mongodb://h1,h2:27017/my@db",
            "mongodb://[::1]:27017/my@db",
            "mongodb://[::1]/my@db",
            "mongodb://h/my@db",
            "mongodb://u:p@h:27017/my@db",
            "mongodb+srv://cluster.example.com/my@db",
            "mongodb+srv://u:p@cluster.example.com/my@db",
            "mongodb://db:27017/app?appname=a@b",
            "mongodb://u@db/app?appname=a@b",
            "mongodb://db",
            "mongodb+srv://u:p@cluster.example.com/app",
        ] {
            assert!(!has_unencoded_mongodb_password(fine), "{fine}");
            assert!(validate_uri(ConnectionKind::Mongodb, fine).is_ok(), "{fine}");
        }
    }

    #[test]
    fn a_kafka_uri_with_bootstrap_servers_loses_its_password_and_keeps_its_routing() {
        let uri = "kafka://app:s%2Fcr%40t@b1.internal:9092,b2.internal:9093/?sasl=scram-sha-256&tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fca.pem&show_internal=true";
        let kept = "kafka://app@b1.internal:9092,b2.internal:9093/?sasl=scram-sha-256&tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fca.pem&show_internal=true";
        assert_eq!(sanitized_uri(uri).unwrap(), kept);
        assert_eq!(public_connection_uri(uri).unwrap(), kept);
        assert!(validate_uri(ConnectionKind::Kafka, uri).is_ok());
        assert!(validate_uri(ConnectionKind::Kafka, "kafka://b1,b2").is_ok());
        assert!(validate_uri(ConnectionKind::Kafka, "kafka://").is_err());
        assert!(validate_uri(ConnectionKind::Cassandra, "kafka://b1").is_err());
        let runtime = runtime_uri("kafka://app@b1:9092,b2:9092?sasl=plain", "p/w?@:#").unwrap();
        assert!(runtime.starts_with("kafka://app:") && runtime.ends_with("@b1:9092,b2:9092?sasl=plain"), "{runtime}");
        assert!(!runtime.contains("p/w?"), "{runtime}");
        assert!(!redact_secrets("failed kafka://u:hunter2@b1:9092,b2/x now").contains("hunter2"));
        assert!(validate_uri(ConnectionKind::Kafka, "kafka://b1:9092/?client_id=a@b").is_ok());
        for refused in [
            "kafka://app:pa/ss@b1:9092",
            "kafka://app:pa?ss@b1:9092,b2:9092",
            "kafka://app:pa#ss@b1",
            "kafka://app:12/secret@b1:9092",
            "kafka://app:p,w/x@b1:9092",
            "kafka://app:12#secret@b1:9092",
            "kafka://app:12?secret@b1",
            "kafka://app:12?a=1&secret@b1",
        ] {
            assert_eq!(sanitized_uri(refused), Err(KAFKA_PASSWORD_ENCODING.to_string()), "{refused}");
            assert_eq!(validate_uri(ConnectionKind::Kafka, refused), Err(KAFKA_PASSWORD_ENCODING.to_string()), "{refused}");
        }
    }

    #[test]
    fn a_nats_password_that_ended_up_in_the_path_is_refused() {
        for refused in ["nats://app:12/secret@n1:4222", "nats://app:p,w/x@n1:4222", "nats://app:12#secret@n1", "nats://app:12?secret@n1"] {
            assert_eq!(validate_uri(ConnectionKind::Nats, refused), Err(NATS_PASSWORD_ENCODING.to_string()), "{refused}");
            assert_eq!(sanitized_uri(refused), Err(NATS_PASSWORD_ENCODING.to_string()), "{refused}");
        }
        for fine in ["nats://app:pw@n1:4222", "nats://n1:4222?note=a@b", "nats://n1"] {
            assert!(validate_uri(ConnectionKind::Nats, fine).is_ok() && sanitized_uri(fine).is_ok(), "{fine}");
        }
    }

    #[test]
    fn a_cassandra_password_with_an_unencoded_slash_question_mark_or_hash_is_refused() {
        for refused in [
            "cassandra://app:pa/ss@h1:9042/shop",
            "cassandra://app:pa?ss@h1:9042/shop",
            "cassandra://app:pa#ss@h1:9042/shop",
            "cassandra://app:pa/ss@h1:9042,h2:9042/shop?datacenter=dc1",
            "cassandra://app:pa?ss@h1",
            // A keyspace holds no `@`: these read as host and port, or as a list, and are the start of a password.
            "cassandra://app:12/secret@h1:9042/shop",
            "cassandra://app:p,w/x@h1:9042/shop",
            "cassandra://app:12?secret@h1:9042",
            "cassandra://h1:9042,h2:9042/my@ks",
            "cassandra://h1/my@ks",
        ] {
            assert!(has_unencoded_cassandra_password(refused), "{refused}");
            assert_eq!(sanitized_uri(refused), Err(CASSANDRA_PASSWORD_ENCODING.to_string()), "{refused}");
            assert_eq!(validate_uri(ConnectionKind::Cassandra, refused), Err(CASSANDRA_PASSWORD_ENCODING.to_string()), "{refused}");
            assert_eq!(unencoded_password_error(refused), Some(CASSANDRA_PASSWORD_ENCODING));
        }
        for fine in [
            "cassandra://app:pa%2Fss%3F%23@h1:9042/shop",
            "cassandra://app@h1:9042/shop",
            "cassandra://h1:9042/shop",
            "cassandra://h1:9042?note=a@b",
            "cassandra://h1:9042/shop?note=a@b",
            "cassandra://[::1]:9042/shop",
            "cassandra://app:pw@h1:9042/shop?datacenter=dc1&x=a@b",
        ] {
            assert!(!has_unencoded_cassandra_password(fine), "{fine}");
            assert!(validate_uri(ConnectionKind::Cassandra, fine).is_ok(), "{fine}");
            assert!(sanitized_uri(fine).is_ok(), "{fine}");
        }
        // A MongoDB URI keeps its own message.
        assert_eq!(unencoded_password_error("mongodb://admin:pa/ss@db:27017/app"), Some(MONGODB_PASSWORD_ENCODING));
        assert_eq!(unencoded_password_error("postgres://u:p@h/db"), None);
    }

    #[test]
    fn redaction_is_case_insensitive_and_does_not_end_at_a_quote_in_a_password() {
        for (message, secret) in [
            ("failed POSTGRES://u:hunter2@h/d now", "hunter2"),
            ("failed Mongodb+Srv://u:hunter2@h/d now", "hunter2"),
            ("failed postgres://u:hun'ter2@h/d now", "ter2"),
            ("failed postgres://u:hun\"ter2@h:5432/d now", "ter2"),
            ("failed postgres://u:hun ter2@h/d now", "ter2"),
        ] {
            let redacted = redact_secrets(message);
            assert!(!redacted.contains(secret), "{message} -> {redacted}");
            assert!(redacted.starts_with("failed <redacted-uri>") && redacted.ends_with("now"), "{redacted}");
        }
        // A quoted URI keeps its closing quote.
        assert_eq!(redact_secrets("dsn 'postgres://h/d' bad"), "dsn '<redacted-uri>' bad");
    }

    #[test]
    fn redaction_masks_password_pairs_and_saved_secret_values() {
        for (message, secret) in [
            ("host=h user=u password=hunter2 dbname=d", "hunter2"),
            ("Server=h;Database=d;Password=hunter2;User Id=sa", "hunter2"),
            ("Server=h;Pwd='hun;ter2';User=sa", "hun;ter2"),
            ("host=h password = \"hun ter2\" port=1", "hun ter2"),
            ("Password={hun;ter2};x=1", "hun;ter2"),
            ("http://h/?a=1&password=hunter2&b=2", "hunter2"),
        ] {
            let redacted = redact_secrets(message);
            assert!(!redacted.contains(secret), "{message} -> {redacted}");
        }
        assert_eq!(redact_secrets("host=h password=x user=u"), "host=h password=*** user=u");
        assert_eq!(redact_secrets("SET password = '********' WHERE"), "SET password = '********' WHERE");
        assert_eq!(redact_secrets("MASTER_PASSWORD='hunter2'"), "MASTER_PASSWORD='***'");
        assert_eq!(redact_secrets("password authentication failed"), "password authentication failed");
        let masked = redact_secrets_with("auth failed with s3cret and s3%20cret", &["s3 cret", "s3cret"]);
        assert_eq!(masked, "auth failed with *** and ***");
    }

    #[test]
    fn a_password_with_a_percent_sign_survives_the_runtime_uri() {
        for template in ["postgresql://u@h/d", "mongodb://u@h/d"] {
            for password in ["a%41b", "100%", "%", "p%2Fq", "a@b:c%40"] {
                let uri = runtime_uri(template, password).unwrap();
                let (_, rest) = uri.split_once("://").unwrap();
                let userinfo = rest.rsplit_once('@').unwrap().0;
                let written = userinfo.split_once(':').unwrap().1;
                let read = percent_encoding::percent_decode_str(written).decode_utf8_lossy().into_owned();
                assert_eq!(read, password, "{template}: {uri}");
            }
        }
    }

    #[test]
    fn a_mongodb_password_without_a_user_leaves_no_stray_at_sign() {
        for (uri, expected) in [
            ("mongodb+srv://:pw@cluster0.example.com/app", "mongodb+srv://cluster0.example.com/app"),
            ("mongodb://:pw@h:27017/db?x=1", "mongodb://h:27017/db?x=1"),
            ("mongodb://u:pw@h/db", "mongodb://u@h/db"),
            // Saved before: left as it was.
            ("mongodb://@h/db", "mongodb://@h/db"),
        ] {
            assert_eq!(sanitized_uri(uri).unwrap(), expected, "{uri}");
        }
    }

    // --- SSH profiles: duplicate, export and import --------------------------------------------

    fn profile_route() -> crate::tunnel::ssh::SshSettings {
        crate::tunnel::ssh::SshSettings {
            enabled: true,
            host: "bastion.example.com".into(),
            port: "2200".into(),
            user: "deploy".into(),
            auth: crate::tunnel::ssh::SshAuthMethod::Agent,
            jumps: vec![crate::tunnel::route::JumpSettings {
                host: "gate.example.com".into(),
                user: "hop".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn profile(name: &str) -> crate::tunnel::profile::SshProfile {
        crate::tunnel::profile::SshProfile::new("p-1".into(), name.into(), &profile_route(), 1.0)
    }

    fn linked_record() -> SavedConnectionRecord {
        let mut source = record(
            "11111111-1111-1111-1111-111111111111",
            "Behind a profile",
            DB_TYPE_POSTGRESQL,
            "postgresql://alice@db.example.com/app",
        );
        let linked = crate::tunnel::ssh::SshSettings { enabled: true, remote_host: "10.0.0.9".into(), ..Default::default() }
            .linked_to(&profile("Prod"));
        source.network_settings_json = linked.write_into("{}");
        source
    }

    #[test]
    fn duplicating_a_linked_connection_keeps_the_link() {
        let copied = duplicate_record(&linked_record(), "22222222-2222-2222-2222-222222222222", 1.0).unwrap();
        let ssh = crate::tunnel::ssh::SshSettings::parse(&copied.network_settings_json).unwrap();
        assert_eq!((ssh.profile_id.as_deref(), ssh.profile_name.as_str()), (Some("p-1"), "Prod"));
        assert_eq!((ssh.host.as_str(), ssh.remote_host.as_str()), ("bastion.example.com", "10.0.0.9"));
        assert!(ssh.enabled, "a local duplicate keeps working");
    }

    #[test]
    fn an_exported_linked_connection_carries_the_route_and_the_profile_name_but_no_link_or_secret() {
        let profiles = [profile("Prod")];
        let mut stale = linked_record();
        // The snapshot is stale: the file gets the profile's route.
        stale.network_settings_json = stale.network_settings_json.replace("bastion.example.com", "stale.example.com");
        let find = |id: &str| Ok(profiles.iter().find(|profile| profile.id == id).cloned());
        let export = export_connection_configs_with(&[stale], &find).unwrap();
        let text = String::from_utf8(export.clone()).unwrap();
        assert!(!text.contains("profileId") && !text.contains("p-1"), "{text}");
        assert!(!text.contains("stale.example.com"), "the profile's route is inlined: {text}");
        let value: serde_json::Value = serde_json::from_slice(&export).unwrap();
        let ssh = &value["connections"][0]["network_settings"]["ssh"];
        assert_eq!(
            (ssh["host"].as_str(), ssh["profileName"].as_str(), ssh["isEnabled"].as_bool()),
            (Some("bastion.example.com"), Some("Prod"), Some(false))
        );
        assert_eq!(ssh["jumps"][0]["host"], "gate.example.com");
        assert_eq!(value["version"], 1, "the bundle stays version 1");
        // A profile that cannot be read: the snapshot of the connection travels instead.
        let broken = export_connection_configs_with(&[linked_record()], &|_| Err("db".into())).unwrap();
        assert!(String::from_utf8(broken).unwrap().contains("bastion.example.com"));
    }

    #[test]
    fn a_file_cannot_link_a_connection_to_a_profile_by_id() {
        let export = export_connection_configs_with(&[linked_record()], &|_| Ok(Some(profile("Prod")))).unwrap();
        let smuggled = String::from_utf8(export)
            .unwrap()
            .replace("\"profileName\"", "\"profileId\": \"p-1\", \"profileName\"");
        assert!(stage_connection_configs_with(smuggled.as_bytes(), 1.0, &[profile("Prod")]).is_err());
    }

    #[test]
    fn an_import_links_to_a_profile_only_when_the_name_and_the_servers_match() {
        let export = export_connection_configs_with(&[linked_record()], &|_| Ok(Some(profile("Prod")))).unwrap();
        let stage = |profiles: &[crate::tunnel::profile::SshProfile]| {
            let staged = stage_connection_configs_with(&export, 1.0, profiles).unwrap();
            crate::tunnel::ssh::SshSettings::parse(&staged[0].network_settings_json).unwrap()
        };
        let linked = stage(&[profile("Prod")]);
        assert_eq!(linked.profile_id.as_deref(), Some("p-1"));
        assert!(!linked.enabled, "the tunnel is off after an import, as always");
        // Another name, or the same name for other servers: the route stays inline.
        let mut moved = profile("Prod");
        moved.settings.host = "elsewhere.example.com".into();
        for other in [vec![profile("Other")], vec![moved], Vec::new()] {
            let inline = stage(&other);
            assert_eq!(inline.profile_id, None);
            assert_eq!(inline.profile_name, "", "the name means nothing without the link");
            assert_eq!((inline.host.as_str(), inline.jumps.len()), ("bastion.example.com", 1));
        }
        // A profile with a proxy would bring the proxy back on with the link: not linked.
        let mut proxied = profile("Prod");
        proxied.settings.proxy.enabled = true;
        assert_eq!(stage(&[proxied]).profile_id, None);
    }

    #[test]
    fn a_dynamodb_uri_loses_its_secret_and_session_token_and_keeps_its_routing() {
        let uri = "dynamodb://AKIDEXAMPLE:hunter2%2F@eu-west-1?session_token=hunter2token&endpoint=http%3A%2F%2Flocalhost%3A8000&profile=";
        let saved = sanitized_uri(uri).unwrap();
        // `session_token=` without a value says the keys are temporary, and a shared URI says so too: never the token.
        assert_eq!(saved, "dynamodb://AKIDEXAMPLE@eu-west-1?endpoint=http%3A%2F%2Flocalhost%3A8000&profile=&session_token=");
        assert_eq!(sanitized_uri(&saved).unwrap(), saved);
        assert!(uri_has_session_token(&saved) && !uri_has_session_token("dynamodb://AKID@eu-west-1"));
        assert_eq!(public_connection_uri(uri).unwrap(), saved);
        let with_token = with_session_token(&saved, "a+b/c=");
        assert_eq!(session_token_option_of_uri(&with_token).as_deref(), Some("a+b/c="));
        assert!(!with_token.contains("a+b/c="), "{with_token}");
        assert_eq!(public_connection_uri("postgresql://u@h/db?endpoint=x&profile=y").unwrap(), "postgresql://u@h/db");
        assert!(validate_uri(ConnectionKind::Dynamodb, &saved).is_ok());
        assert!(validate_uri(ConnectionKind::Dynamodb, "dynamodb://?profile=work").is_ok());
        let runtime = runtime_uri("dynamodb://AKIDEXAMPLE@eu-west-1", "a/b+c").unwrap();
        assert!(runtime.starts_with("dynamodb://AKIDEXAMPLE:") && !runtime.contains("a/b"), "{runtime}");
        // The rest of a secret with a raw `/` is never saved as an address.
        for broken in [
            "dynamodb://AKID:12/hunter2@eu-west-1",
            "dynamodb://AKID:/hunter2@eu-west-1",
            "dynamodb://AKID:12?hunter2@eu-west-1",
            "dynamodb://AKID@eu-west-1?endpoint=http%3A%2F%2Fu%3Ahunter2%40localhost%3A8000",
        ] {
            assert!(sanitized_uri(broken).is_err() && validate_uri(ConnectionKind::Dynamodb, broken).is_err(), "{broken}");
        }
        assert!(!redact_secrets("failed dynamodb://AKID:hunter2@eu-west-1 now").contains("hunter2"));
        assert!(sign_in_refusal(ConnectionKind::Dynamodb, "dynamodb://eu-west-1?profile=work", true).is_some());
        assert!(sign_in_refusal(ConnectionKind::Dynamodb, "dynamodb://AKID@eu-west-1?session_token=", true).is_some());
        assert!(sign_in_refusal(ConnectionKind::Dynamodb, "dynamodb://AKID@eu-west-1", false).is_none());
        assert_eq!(ConnectionKind::from_persisted("dynamodb"), Some(ConnectionKind::Dynamodb));
        assert!(ConnectionKind::Dynamodb.applies_batches_atomically());
    }
}

#[cfg(test)]
mod wallet_password_tests {
    use super::*;
    use crate::credentials::fake::MemoryStore;
    use engine_storage::connection::SavedConnectionRecord;

    const ID: &str = "ABCDEFAB-1234-4ABC-8DEF-0123456789AB";

    fn oracle(uri: &str) -> SavedConnection {
        SavedConnection::from_record(&SavedConnectionRecord {
            id: ID.into(),
            name: "n".into(),
            uri: uri.into(),
            db_type: DB_TYPE_ORACLE.into(),
            color_hex: String::new(),
            save_password: true,
            save_proxy_password: false,
            network_settings_json: "{}".into(),
            is_pinned: false,
            last_connected: None,
            created_at: 0.0,
            updated_at: 0.0,
            connection_type: String::new(),
            overrides_json: String::new(),
        })
    }

    fn store(wallet: Option<&str>) -> MemoryStore {
        let store = MemoryStore::default();
        store.items.borrow_mut().insert((SecretKind::Database, ID.into()), "db-pw".into());
        if let Some(wallet) = wallet {
            store.items.borrow_mut().insert((SecretKind::WalletPassword, ID.into()), wallet.into());
        }
        store
    }

    /// What the Oracle driver reads out of `uri` (its form decoding of the query).
    fn query_of(uri: &str, name: &str) -> Option<String> {
        url::Url::parse(uri).unwrap().query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned())
    }

    #[test]
    fn a_saved_uri_never_keeps_the_wallet_password() {
        for spelling in ["walletpassword", "wallet_password", "WalletPassword", "WALLET_PASSWORD"] {
            let uri = format!("oracle://scott:tiger@db.example.com:2484/svc?tls=true&wallet=/w&{spelling}=p%40ss+w&role=sysdba");
            assert_eq!(wallet_password_option_of_uri(&uri).as_deref(), Some("p@ss w"), "{spelling}");
            let saved = sanitized_uri(&uri).unwrap();
            assert_eq!(saved, "oracle://scott@db.example.com:2484/svc?tls=true&wallet=/w&role=sysdba", "{spelling}");
            assert_eq!(wallet_password_option_of_uri(&saved), None);
            // Changing only the wallet password is not another server.
            assert!(persisted_uris_match(ConnectionKind::Oracle, &uri, "oracle://scott@db.example.com:2484/svc?tls=true&wallet=/w&role=sysdba"));
        }
        // Only the wallet password goes: an empty one too, and every other option stays as it was.
        assert_eq!(sanitized_uri("oracle://u@h/svc?walletpassword=").unwrap(), "oracle://u@h/svc");
        assert_eq!(sanitized_uri("oracle://u@h/svc?walletpassword=x").unwrap(), "oracle://u@h/svc");
        assert_eq!(sanitized_uri("oracle://u@h/svc?wallet=/w&application=a%20b").unwrap(), "oracle://u@h/svc?wallet=/w&application=a%20b");
        // The shareable copy has none either.
        assert!(!public_connection_uri("oracle://u@h/svc?wallet=/w&walletpassword=x").unwrap().contains("walletpassword"));
    }

    #[test]
    fn a_wallet_password_is_put_into_a_uri_as_the_driver_reads_it() {
        let uri = with_wallet_password("oracle://u:p@h:2484/svc?tls=true&wallet=/w", "a&b=c d%é+");
        assert_eq!(query_of(&uri, "walletpassword").as_deref(), Some("a&b=c d%é+"));
        assert_eq!(query_of(&uri, "wallet").as_deref(), Some("/w"));
        assert_eq!(query_of(&uri, "tls").as_deref(), Some("true"));
        // The one a URI had is replaced, whatever its spelling; the fragment stays last.
        let replaced = with_wallet_password("oracle://u@h/svc?wallet_password=old&wallet=/w#frag", "new");
        assert_eq!(replaced, "oracle://u@h/svc?wallet=/w&walletpassword=new#frag");
        assert_eq!(with_wallet_password("oracle://u@h/svc", "x"), "oracle://u@h/svc?walletpassword=x");
    }

    #[test]
    fn the_saved_wallet_password_goes_into_the_connect_uri_and_nowhere_else() {
        let saved = oracle("oracle://scott@db.example.com:2484/svc?tls=true&wallet=/w");
        let uri = resolve_runtime_uri_with(&saved, &store(Some("w@llet pw")), None).unwrap();
        assert_eq!(query_of(&uri, "walletpassword").as_deref(), Some("w@llet pw"));
        assert_eq!(url::Url::parse(&uri).unwrap().password(), Some("db-pw"));
        // The record itself holds neither.
        assert!(!saved.uri.contains("pw") && !saved.uri.contains("walletpassword"));
        // The id in lowercase is found too (the other spelling secrets were saved under).
        let lower = MemoryStore::default();
        lower.items.borrow_mut().insert((SecretKind::Database, ID.to_lowercase()), "db-pw".into());
        lower.items.borrow_mut().insert((SecretKind::WalletPassword, ID.to_lowercase()), "low".into());
        assert_eq!(query_of(&resolve_runtime_uri_with(&saved, &lower, None).unwrap(), "walletpassword").as_deref(), Some("low"));
        // A wallet that was never given a password connects as it did.
        let none = resolve_runtime_uri_with(&saved, &store(None), None).unwrap();
        assert_eq!(query_of(&none, "walletpassword"), None);
    }

    #[test]
    fn a_connection_saved_by_0_1_16_with_the_password_in_its_uri_still_connects() {
        let old = oracle("oracle://scott@db.example.com:2484/svc?wallet=/w&walletpassword=old%21pw");
        // Nothing in the store: the URI is used as it is.
        let uri = resolve_runtime_uri_with(&old, &store(None), None).unwrap();
        assert_eq!(query_of(&uri, "walletpassword").as_deref(), Some("old!pw"));
        // Once the secret is saved (the next save of the connection moves it), the store wins.
        let uri = resolve_runtime_uri_with(&old, &store(Some("new")), None).unwrap();
        assert_eq!(query_of(&uri, "walletpassword").as_deref(), Some("new"));
        assert_eq!(uri.matches("walletpassword").count(), 1, "{uri}");
    }

    #[test]
    fn a_wallet_password_never_reaches_an_error_text() {
        for text in [
            "connect failed: walletpassword=hunter2 rejected",
            "options: tls=true&wallet_password=hunter2&role=sysdba",
            "oracle://u:pw@h:2484/svc?wallet=/w&walletpassword=hunter2 refused",
        ] {
            assert!(!redact_secrets(text).contains("hunter2"), "{text}");
        }
    }

    #[test]
    fn a_connection_without_a_wallet_never_asks_the_store_for_one() {
        struct Counting(std::cell::Cell<u32>);
        impl CredentialStore for Counting {
            fn load(&self, kind: SecretKind, _: &str) -> Result<Option<String>, credentials::CredentialError> {
                if kind == SecretKind::WalletPassword {
                    self.0.set(self.0.get() + 1);
                    return Err(credentials::CredentialError::Platform("locked".into()));
                }
                Ok(Some("db-pw".into()))
            }
            fn write(&self, _: SecretKind, _: &str, _: &str) -> Result<(), credentials::CredentialError> {
                Ok(())
            }
            fn delete(&self, _: SecretKind, _: &str) -> Result<(), credentials::CredentialError> {
                Ok(())
            }
        }
        let counting = Counting(std::cell::Cell::new(0));
        assert!(resolve_runtime_uri_with(&oracle("oracle://u@h:1521/svc"), &counting, None).is_ok());
        assert_eq!(counting.0.get(), 0);
        // With a wallet a store that cannot be read is said, not taken for "no password".
        let error = resolve_runtime_uri_with(&oracle("oracle://u@h:1521/svc?wallet=/w"), &counting, None).unwrap_err();
        assert!(matches!(error, RuntimeUriError::Store(_)), "{error:?}");
    }
}
