use crate::connection_tls::{TlsFamily, TlsMode, TlsSettings};
use crate::connections::{self, ConnectionKind, SavedConnection};
use crate::settings::connection::{ConnectionProfile, OverridesExt as _};
use crate::ssh_tunnel::{SshSecretInput, SshSettings};
use engine_connect::new_connection;
use engine_connect::preset::Preset;
use engine_storage::connection::SavedConnectionRecord;
use uuid::Uuid;

/// How a Redis connection reaches its servers. Saved as the `mode` option of the URI (nothing for
/// [`Self::Standalone`], which is what every connection saved before it is).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RedisMode {
    #[default]
    Standalone,
    /// The host and the other nodes are Sentinels; the master is named.
    Sentinel,
    /// The host and the other nodes are seed nodes of a cluster.
    Cluster,
}

impl RedisMode {
    pub const ALL: [Self; 3] = [Self::Standalone, Self::Sentinel, Self::Cluster];

    /// The value of the URI's `mode` option.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Sentinel => "sentinel",
            Self::Cluster => "cluster",
        }
    }

    pub fn parse(name: &str) -> Self {
        Self::ALL.into_iter().find(|mode| name.eq_ignore_ascii_case(mode.as_str())).unwrap_or_default()
    }

    pub fn label(self) -> String {
        match self {
            Self::Standalone => t!("connection_form.redis_mode_standalone"),
            Self::Sentinel => t!("connection_form.redis_mode_sentinel"),
            Self::Cluster => t!("connection_form.redis_mode_cluster"),
        }
        .into_owned()
    }
}

/// What a Firebird client asks of wire encryption. Saved as the `wire_crypt` option of the URI (nothing for
/// [`Self::Enabled`], the driver's default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FirebirdWireCrypt {
    /// Encrypt when the server can, else go on in the clear.
    #[default]
    Enabled,
    /// Refuse a server that does not encrypt.
    Required,
    /// Ask for no encryption.
    Disabled,
}

impl FirebirdWireCrypt {
    pub const ALL: [Self; 3] = [Self::Enabled, Self::Required, Self::Disabled];

    /// The value of the URI's `wire_crypt` option.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Required => "required",
            Self::Disabled => "disabled",
        }
    }

    pub fn parse(name: &str) -> Self {
        Self::ALL.into_iter().find(|mode| name.eq_ignore_ascii_case(mode.as_str())).unwrap_or_default()
    }

    pub fn label(self) -> String {
        match self {
            Self::Enabled => t!("connection_form.firebird_wire_crypt_enabled"),
            Self::Required => t!("connection_form.firebird_wire_crypt_required"),
            Self::Disabled => t!("connection_form.firebird_wire_crypt_disabled"),
        }
        .into_owned()
    }
}

/// The consistency level a Cassandra connection runs its statements at. Saved as the `consistency` option of the URI (nothing for
/// [`Self::LocalQuorum`], the driver's default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CassandraConsistency {
    #[default]
    LocalQuorum,
    One,
    Two,
    Three,
    Quorum,
    All,
    EachQuorum,
    LocalOne,
    Any,
}

impl CassandraConsistency {
    pub const ALL: [Self; 9] =
        [Self::LocalQuorum, Self::One, Self::Two, Self::Three, Self::Quorum, Self::All, Self::EachQuorum, Self::LocalOne, Self::Any];

    /// The value of the URI's `consistency` option.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalQuorum => "local_quorum",
            Self::One => "one",
            Self::Two => "two",
            Self::Three => "three",
            Self::Quorum => "quorum",
            Self::All => "all",
            Self::EachQuorum => "each_quorum",
            Self::LocalOne => "local_one",
            Self::Any => "any",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase().replace('-', "_");
        Self::ALL.into_iter().find(|level| level.as_str() == name)
    }

    /// The level as the protocol names it (`LOCAL_QUORUM`): a name, not a sentence.
    pub fn label(self) -> String {
        self.as_str().to_ascii_uppercase()
    }
}

/// How a Kafka connection signs in. Saved as the `sasl` option of the URI (nothing for [`Self::None`]: the brokers take anyone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KafkaSasl {
    #[default]
    None,
    Plain,
    Scram256,
    Scram512,
}

impl KafkaSasl {
    pub const ALL: [Self; 4] = [Self::None, Self::Plain, Self::Scram256, Self::Scram512];

    /// The value of the URI's `sasl` option (empty for [`Self::None`]).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Plain => "plain",
            Self::Scram256 => "scram-sha-256",
            Self::Scram512 => "scram-sha-512",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase().replace('_', "-");
        Self::ALL.into_iter().find(|mode| !mode.as_str().is_empty() && mode.as_str() == name)
    }

    /// The mechanism as the brokers name it: a name, not a sentence (the empty choice says so in the language of the interface).
    pub fn label(self) -> String {
        match self {
            Self::None => t!("connection_form.kafka_sasl_none").into_owned(),
            Self::Plain => "PLAIN".into(),
            Self::Scram256 => "SCRAM-SHA-256".into(),
            Self::Scram512 => "SCRAM-SHA-512".into(),
        }
    }
}

/// How far a Cassandra connection checks the server's certificate. Saved as the `tls_verify` option of the URI (nothing for
/// [`Self::Full`], the driver's default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CassandraVerify {
    /// The chain and the node's IP address.
    #[default]
    Full,
    /// The chain only: any name (a certificate with DNS names only; an SSH tunnel).
    Ca,
    /// Nothing.
    None,
}

impl CassandraVerify {
    pub const ALL: [Self; 3] = [Self::Full, Self::Ca, Self::None];

    /// The value of the URI's `tls_verify` option.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Ca => "ca",
            Self::None => "none",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| name.trim().eq_ignore_ascii_case(mode.as_str()))
    }

    pub fn label(self) -> String {
        match self {
            Self::Full => t!("connection_form.cassandra_verify_full"),
            Self::Ca => t!("connection_form.cassandra_verify_ca"),
            Self::None => t!("connection_form.cassandra_verify_none"),
        }
        .into_owned()
    }
}

/// The port of a Kafka broker.
const KAFKA_PORT: &str = "9092";

/// How a NATS connection logs in. Saved as the `auth` option of the URI (nothing for [`Self::None`], and for [`Self::Password`] too:
/// a user name says it). The secret of a password, a token and an NKey seed is the connection's password, kept in the credential store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NatsAuth {
    #[default]
    None,
    Password,
    Token,
    NKey,
    Credentials,
}

impl NatsAuth {
    pub const ALL: [Self; 5] = [Self::None, Self::Password, Self::Token, Self::NKey, Self::Credentials];

    /// The value of the URI's `auth` option.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Password => "password",
            Self::Token => "token",
            Self::NKey => "nkey",
            Self::Credentials => "creds",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| name.trim().eq_ignore_ascii_case(mode.as_str()))
    }

    pub fn label(self) -> String {
        match self {
            Self::None => t!("connection_form.nats_auth_none"),
            Self::Password => t!("connection_form.nats_auth_password"),
            Self::Token => t!("connection_form.nats_auth_token"),
            Self::NKey => t!("connection_form.nats_auth_nkey"),
            Self::Credentials => t!("connection_form.nats_auth_creds"),
        }
        .into_owned()
    }

    /// The secret field means something: the password of a user, a token or an NKey seed.
    pub fn has_secret(self) -> bool {
        matches!(self, Self::Password | Self::Token | Self::NKey)
    }
}

/// What a name must have escaped in the userinfo, the keyspace or an option value of a `cassandra://` or `kafka://` URI: everything
/// but the unreserved characters (the drivers read them with a percent-decoder and no more).
const CASSANDRA_ESCAPE: &percent_encoding::AsciiSet =
    &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

fn cassandra_escape(text: &str) -> String {
    percent_encoding::utf8_percent_encode(text, CASSANDRA_ESCAPE).to_string()
}

/// The nodes a Redis form lists besides its host: split at commas, spaces and line breaks, without the empty ones.
pub fn redis_node_list(text: &str) -> Vec<&str> {
    text.split(|ch: char| ch == ',' || ch.is_whitespace()).filter(|node| !node.is_empty()).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionFormState {
    pub id: Option<Uuid>,
    pub name: String,
    pub kind: ConnectionKind,
    pub uri: String,
    pub password: String,
    pub save_password: bool,
    pub is_pinned: bool,
    pub host: String,
    pub port: String,
    pub username: String,
    pub database: String,
    pub auth_database: String,
    pub uri_options: String,
    pub file_path: String,
    /// DuckDB: open the file read-only (`?mode=ro`).
    pub read_only: bool,
    pub use_uri: bool,
    /// Sidebar color (`""` = none). `None` keeps the stored/default color.
    pub color_hex: Option<String>,
    /// Connect timeout in seconds (Advanced tab); lives in the URL params
    /// (`connect_timeout` / `connectTimeoutMS`).
    pub connect_timeout: String,
    /// ClickHouse and Trino: HTTPS (`secure=true`). Redis: TLS (`rediss://`).
    pub secure: bool,
    /// ClickHouse and Trino: PEM/DER file of the trusted CA (`ca_cert=`).
    pub ca_cert: String,
    /// PostgreSQL / MySQL / MariaDB / MongoDB: the TLS tab. Lives in the URL params
    /// (`sslmode`, `sslrootcert`, ...: see `connection_tls`); a key passphrase has no field because
    /// no driver supports one.
    pub tls: TlsSettings,
    /// The form of a connection that is being made (not an edit of a saved one, and not the copy
    /// of one for another user): a TLS choice left on "Default" becomes `require` for a host that
    /// is not this machine (PostgreSQL, MySQL, MariaDB) and Secure for ClickHouse on a TLS port, see
    /// [`engine_connect::new_connection::default_tls`]. A saved connection keeps what it has.
    pub tls_secure_default: bool,
    /// Connection type and setting overrides. `None` keeps what the stored
    /// record has (a form built without looking at the record must not wipe
    /// them); the dialog always sets it.
    pub profile: Option<ConnectionProfile>,
    /// The SSH tunnel. `None` keeps what the stored record has (a form built without looking at
    /// the record must not wipe it); the dialog always sets it.
    pub ssh: Option<SshSettings>,
    /// The SSH password / key passphrase typed in the dialog (empty = untouched).
    pub ssh_secrets: SshSecretInput,
    /// The database the connection is for when it is not the driver's own (TiDB on the MySQL
    /// driver): saved in `network_settings_json`, see [`engine_connect::preset`]. The dialog
    /// always sets it.
    pub preset: Option<&'static Preset>,
    /// Redis: Standalone, Sentinels or a cluster. The URI's host and port are the first node of the
    /// other two.
    pub redis_mode: RedisMode,
    /// Sentinel: the name of the master the Sentinels watch.
    pub redis_master: String,
    /// Sentinel / cluster: the other nodes, `host:port` each (see [`redis_node_list`]).
    pub redis_nodes: String,
    /// Sentinel: the login of the Sentinels, apart from the user and password of the servers.
    pub redis_sentinel_user: String,
    pub redis_sentinel_password: String,
    /// Firebird: the connection's character set (`charset=`; empty = the driver's UTF8), the SQL role (`role=`) and
    /// the wire encryption (`wire_crypt=`).
    pub firebird_charset: String,
    pub firebird_role: String,
    pub firebird_wire_crypt: FirebirdWireCrypt,
    /// Cassandra and ScyllaDB: the local datacenter (`datacenter=`), the consistency level, how far a TLS certificate is checked
    /// (`tls_verify=`) and the seconds a statement may take (`request_timeout=`). The host is a list of contact points, `secure` is TLS and
    /// `database` the keyspace.
    pub cassandra_datacenter: String,
    pub cassandra_consistency: CassandraConsistency,
    pub cassandra_verify: CassandraVerify,
    pub cassandra_request_timeout: String,
    /// Elasticsearch and OpenSearch: the secret is an API key (`api_key=`, kept in the credential store like a password) and not a
    /// password, the certificate is not checked (`tls_verify=false`), and the dot indices are listed (`system_indices=true`). The
    /// path prefix the cluster is served under is `database`.
    pub search_api_key: bool,
    pub search_skip_verify: bool,
    pub search_system_indices: bool,
    /// Kafka: how the connection signs in (`sasl=`; the user and password are the SASL credentials), the client certificate and key
    /// of a mutual TLS connection, and whether the internal topics are listed. TLS is `secure`, how far it is checked
    /// `cassandra_verify`, the CA file `ca_cert`, the request timeout `cassandra_request_timeout`.
    pub kafka_sasl: KafkaSasl,
    pub kafka_client_cert: String,
    pub kafka_client_key: String,
    pub kafka_show_internal: bool,
    /// NATS: how the connection logs in, the credentials file of [`NatsAuth::Credentials`], the other servers of the cluster
    /// (`servers=`, `host:port` each), a certificate that is not checked (`tls_verify=false`) and the client certificate and key.
    /// TLS itself is `secure` and `ca_cert`.
    pub nats_auth: NatsAuth,
    pub nats_creds: String,
    pub nats_servers: String,
    pub nats_skip_verify: bool,
    pub nats_client_cert: String,
    pub nats_client_key: String,
    /// DynamoDB: the host is the region, the user the access key id, the password the secret access key. A profile of the AWS
    /// files (`profile=`) signs in instead of them; `endpoint=` is DynamoDB Local or a VPC endpoint; temporary keys also have a
    /// session token (`session_token=`, kept in the credential store).
    pub aws_profile: String,
    pub aws_endpoint: String,
    pub aws_temporary: bool,
    pub aws_session_token: String,
}

impl Default for ConnectionFormState {
    fn default() -> Self {
        Self {
            id: None,
            name: String::new(),
            kind: ConnectionKind::Postgres,
            uri: String::new(),
            password: String::new(),
            save_password: true,
            is_pinned: false,
            host: String::new(),
            port: String::new(),
            username: String::new(),
            database: String::new(),
            auth_database: String::new(),
            uri_options: String::new(),
            file_path: String::new(),
            read_only: false,
            use_uri: true,
            color_hex: None,
            connect_timeout: String::new(),
            secure: false,
            ca_cert: String::new(),
            tls: TlsSettings::default(),
            tls_secure_default: false,
            profile: None,
            ssh: None,
            ssh_secrets: SshSecretInput::default(),
            preset: None,
            redis_mode: RedisMode::default(),
            redis_master: String::new(),
            redis_nodes: String::new(),
            redis_sentinel_user: String::new(),
            redis_sentinel_password: String::new(),
            firebird_charset: String::new(),
            firebird_role: String::new(),
            firebird_wire_crypt: FirebirdWireCrypt::default(),
            cassandra_datacenter: String::new(),
            cassandra_consistency: CassandraConsistency::default(),
            cassandra_verify: CassandraVerify::default(),
            cassandra_request_timeout: String::new(),
            search_api_key: false,
            search_skip_verify: false,
            search_system_indices: false,
            kafka_sasl: KafkaSasl::default(),
            kafka_client_cert: String::new(),
            kafka_client_key: String::new(),
            kafka_show_internal: false,
            nats_auth: NatsAuth::default(),
            nats_creds: String::new(),
            nats_servers: String::new(),
            nats_skip_verify: false,
            nats_client_cert: String::new(),
            nats_client_key: String::new(),
            aws_profile: String::new(),
            aws_endpoint: String::new(),
            aws_temporary: false,
            aws_session_token: String::new(),
        }
    }
}

impl ConnectionFormState {
    pub fn new(kind: ConnectionKind) -> Self {
        Self {
            kind,
            use_uri: false,
            tls_secure_default: true,
            ..Self::default()
        }
    }

    /// The ClickHouse HTTP port field after the Secure toggle flips: a blank
    /// or default port follows the toggle (8123 plain, 8443 TLS); a custom
    /// port is kept (`None`).
    pub fn clickhouse_port_for_secure(port: &str, secure: bool) -> Option<&'static str> {
        const PLAIN: &str = "8123";
        const TLS: &str = "8443";
        let port = port.trim();
        let follows = port.is_empty() || port == PLAIN || port == TLS;
        follows.then_some(if secure { TLS } else { PLAIN })
    }

    /// The Trino HTTP port field after the Secure toggle flips: a blank or default port follows the toggle (8080 plain, 8443 TLS);
    /// a custom port is kept (`None`).
    pub fn trino_port_for_secure(port: &str, secure: bool) -> Option<&'static str> {
        const PLAIN: &str = "8080";
        const TLS: &str = "8443";
        let port = port.trim();
        let follows = port.is_empty() || port == PLAIN || port == TLS;
        follows.then_some(if secure { TLS } else { PLAIN })
    }

    /// Whether the kind speaks HTTP(S) and so has the Secure switch and the CA file on its Connection tab.
    pub(crate) fn has_secure_switch(kind: ConnectionKind) -> bool {
        matches!(kind, ConnectionKind::Clickhouse | ConnectionKind::Trino | ConnectionKind::Elasticsearch | ConnectionKind::Nats)
    }

    pub fn from_saved(saved: &SavedConnection) -> Self {
        let mut form = Self {
            id: Some(saved.id),
            name: saved.name.clone(),
            kind: saved.kind,
            uri: saved.uri.clone(),
            password: String::new(),
            save_password: saved.save_password,
            is_pinned: saved.is_pinned,
            preset: saved.preset,
            ..Self::default()
        };
        form.parse_uri_fields();
        form
    }

    /// The form of a new connection to the server of `saved`, for another user ("Connect as
    /// Another User"): the address, TLS settings and options are the source's, the database is
    /// `database`, and the user and password are empty - the source's are not copied.
    pub fn another_user_of(saved: &SavedConnection, database: &str) -> Self {
        let mut form = Self::from_saved(saved);
        form.id = None;
        form.username.clear();
        form.password.clear();
        form.save_password = true;
        form.is_pinned = false;
        form.use_uri = false;
        form.database = database.to_owned();
        let host = form.host.trim().to_owned();
        form.name = if host.is_empty() { database.to_owned() } else { format!("{database} ({host})") };
        // The URL row shows what the fields say (the source's URI names its user).
        form.uri = if host.is_empty() { String::new() } else { form.effective_uri().unwrap_or_default() };
        form
    }

    /// The name of a connection saved without one: its database, then a short part of its host
    /// (the last two numbers of an IPv4 address, else the first label), then `suffix`, so two
    /// connections to the same place still differ. A file database goes by its file's name.
    pub fn generated_name(&self, suffix: &str) -> String {
        let mut form = self.clone();
        if form.use_uri || form.kind.is_file_database() || form.host.trim().is_empty() {
            form.parse_uri_fields();
            // A seed list or `mongodb+srv` has no fields to fill: its name comes from the URI's own text.
            if form.use_uri && form.kind == ConnectionKind::Mongodb {
                if let Some((host, database)) = uri_host_and_database(&form.uri) {
                    form.host = host;
                    form.database = database;
                }
            }
        }
        let mut parts: Vec<String> = Vec::new();
        if form.kind.is_file_database() {
            let path = form.file_path.trim();
            let stem = std::path::Path::new(path).file_stem().and_then(|stem| stem.to_str()).unwrap_or(path);
            // `:memory:` is `memory`.
            parts.push(stem.trim_matches(':').to_owned());
        } else {
            if form.kind == ConnectionKind::Firebird {
                // A path or an alias: the file's name without its folders and extension.
                let database = form.database.trim();
                let file = database.rsplit(['/', '\\']).next().unwrap_or(database);
                parts.push(file.rsplit_once('.').map_or(file, |(stem, _)| stem).to_owned());
            } else if form.kind != ConnectionKind::Redis {
                parts.push(form.database.trim().to_owned());
            }
            // A list of contact points is named by the first.
            parts.push(short_host(form.host.split(',').next().unwrap_or_default().trim()));
        }
        parts.retain(|part| !part.is_empty());
        if parts.is_empty() {
            parts.push(form.kind.expected_scheme().to_owned());
        }
        parts.push(suffix.to_owned());
        parts.join("-")
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.kind.is_supported() {
            return Err(t!("connection_form.unsupported").into_owned());
        }
        if let Some(profile) = &self.profile {
            profile.overrides.validate()?;
            if let Some(engine_connect::profile::OverrideValue::Text(zone)) =
                profile.overrides.get(engine_connect::profile::SESSION_TIME_ZONE)
            {
                let zone = zone.trim();
                if !engine_connect::records::is_session_time_zone(zone) {
                    return Err(t!("connection_form.session_time_zone_invalid").into_owned());
                }
                if !engine_connect::records::takes_session_time_zone(self.kind, zone) {
                    return Err(t!("connection_form.session_time_zone_name_only").into_owned());
                }
            }
        }
        let uri = self.effective_uri()?;
        if uri.is_empty() {
            return Err(t!("connection_form.uri_required").into_owned());
        }
        self.validate_redis_nodes()?;
        self.validate_firebird()?;
        self.validate_trino(&uri)?;
        self.validate_cassandra()?;
        self.validate_kafka()?;
        self.validate_search(&uri)?;
        self.validate_nats()?;
        self.validate_dynamodb()?;
        if self.kind == ConnectionKind::Mongodb && connections::has_unencoded_mongodb_password(&uri) {
            return Err(t!("connection_form.mongo_password_encoding").into_owned());
        }
        if self.kind == ConnectionKind::Cassandra && connections::has_unencoded_cassandra_password(&uri) {
            return Err(t!("connection_form.cassandra_password_encoding").into_owned());
        }
        if self.kind == ConnectionKind::Kafka && connections::has_unencoded_kafka_password(&uri) {
            return Err(t!("connection_form.kafka_password_encoding").into_owned());
        }
        connections::validate_uri(self.kind, &uri)?;
        TlsSettings::reject_passphrase(&uri).map_err(|error| error.to_string())?;
        if let Some((family, tls, _)) = self.tls_in_fields() {
            tls.check(family)
                .and_then(|()| tls.check_files(family))
                .map_err(|error| error.to_string())?;
        }
        if let Some(ssh) = self.ssh.as_ref().filter(|ssh| ssh.routed()) {
            ssh.validate().map_err(|error| error.to_string())?;
            // A connection that cannot go through a tunnel is refused where it is saved.
            crate::ssh_tunnel::plan_for(self.kind, &uri, ssh)
                .map_err(|error| error.explain(ssh.plan_route()))?;
        }
        Ok(())
    }

    pub fn validate_recovery(&self) -> Result<(), String> {
        self.validate()?;
        let has_password = !self.password.trim().is_empty()
            || self
                .password_from_uri()
                .is_some_and(|password| !password.trim().is_empty());
        // A DynamoDB connection that signs in with a profile or the environment has no secret of its own.
        let signs_in_elsewhere = self.kind == ConnectionKind::Dynamodb && self.username.trim().is_empty();
        if !self.kind.is_file_database() && !signs_in_elsewhere && !has_password {
            return Err(t!("connection_form.password_required").into_owned());
        }
        Ok(())
    }

    /// Whether `uri`, an address this kind of connection would be saved with, is still the one of the saved `original`: the
    /// same address, or what the form writes for `original` when nobody touches it. The form has its own spelling (another
    /// name of a scheme or an option, an option at its default left out, a path not encoded), and a secret must not be lost
    /// over that.
    pub fn is_saved_address(kind: ConnectionKind, original: &str, uri: &str) -> bool {
        connections::persisted_uris_match(kind, original, uri) || {
            let mut untouched = Self { kind, uri: original.to_owned(), ..Self::default() };
            untouched.parse_uri_fields();
            untouched.persisted_uri().is_ok_and(|untouched| connections::persisted_uris_match(kind, &untouched, uri))
        }
    }

    pub fn persisted_uri(&self) -> Result<String, String> {
        self.validate()?;
        connections::sanitized_uri(&self.effective_uri()?)
    }

    pub fn runtime_uri(&self) -> Result<String, String> {
        self.validate()?;
        let uri = self.effective_uri()?;
        // A NATS login with no secret (none, a credentials file) keeps what was typed in the password field to itself, and so
        // does a DynamoDB one with no access key id.
        if self.kind.is_file_database() || self.password.is_empty() || self.nats_hides_secret() || self.dynamodb_hides_secret() {
            return Ok(connections::with_default_postgres_database(uri));
        }
        connections::runtime_uri(&uri, &self.password)
            .map(connections::with_default_postgres_database)
    }

    #[cfg(test)]
    pub fn generated_uri(&self) -> Result<String, String> {
        self.effective_uri()
    }

    /// The URL of the fields carries a TLS choice only because the connection is a new one to a
    /// remote host (`tls_secure_default`): `sslmode=require` for PostgreSQL / MySQL, `secure=true`
    /// for ClickHouse. The user made no such choice.
    pub fn tls_default_applied(&self) -> bool {
        if !self.tls_secure_default {
            return false;
        }
        let without = Self { tls_secure_default: false, ..self.clone() };
        without.fields_uri() != self.fields_uri()
    }

    /// The URL the fields spell, for the URL box of the dialog: `None` while the fields cannot
    /// make one (a file database, a URL used as entered, no host, a port that is not a number).
    pub fn fields_uri(&self) -> Option<String> {
        if self.use_uri || self.kind.is_file_database() || !self.has_address() {
            return None;
        }
        self.effective_uri().ok()
    }

    #[allow(clippy::wrong_self_convention)] // fills the password from the URI while it builds the record
    pub fn to_record(
        &mut self,
        now: f64,
        original: Option<&SavedConnectionRecord>,
    ) -> Result<SavedConnectionRecord, String> {
        self.to_record_saving(now, original, engine_connect::key_home::passwords_saved())
    }

    /// [`Self::to_record`] for a run that saves passwords (`saving`) or, after "Don't save
    /// passwords", not (the process-wide switch, which tests do not flip).
    #[allow(clippy::wrong_self_convention)]
    pub fn to_record_saving(
        &mut self,
        now: f64,
        original: Option<&SavedConnectionRecord>,
        saving: bool,
    ) -> Result<SavedConnectionRecord, String> {
        if self.password.is_empty() {
            if let Some(password) = self.password_from_uri() {
                self.password = password;
            }
        }
        // With a profile or the environment there is no secret to save, whatever the field was left with.
        if self.dynamodb_hides_secret() {
            self.password.clear();
        }
        let id = match self.id {
            Some(id) => id,
            None => {
                let id = Uuid::new_v4();
                self.id = Some(id);
                id
            }
        };
        let mut record = original.cloned().unwrap_or_else(|| SavedConnectionRecord {
            id: id.to_string().to_uppercase(),
            name: String::new(),
            uri: String::new(),
            db_type: String::new(),
            color_hex: "#34C759".to_string(),
            save_password: true,
            save_proxy_password: false,
            network_settings_json: "{}".to_string(),
            is_pinned: false,
            last_connected: None,
            created_at: now,
            updated_at: now,
            connection_type: String::new(),
            overrides_json: String::new(),
        });
        record.id = id.to_string().to_uppercase();
        // A connection saved without a name gets one from what it reaches.
        if self.name.trim().is_empty() {
            self.name = self.generated_name(&id.to_simple().to_string()[..4]);
        }
        record.name = self.name.trim().to_string();
        record.uri = self.persisted_uri()?;
        record.db_type = match self.kind {
            ConnectionKind::Postgres => connections::DB_TYPE_POSTGRESQL.to_string(),
            ConnectionKind::Sqlite => connections::DB_TYPE_SQLITE.to_string(),
            ConnectionKind::Mongodb => connections::DB_TYPE_MONGODB.to_string(),
            ConnectionKind::Mysql => connections::DB_TYPE_MYSQL.to_string(),
            ConnectionKind::Mariadb => connections::DB_TYPE_MARIADB.to_string(),
            ConnectionKind::Redis => connections::DB_TYPE_REDIS.to_string(),
            ConnectionKind::Clickhouse => connections::DB_TYPE_CLICKHOUSE.to_string(),
            ConnectionKind::Duckdb => connections::DB_TYPE_DUCKDB.to_string(),
            ConnectionKind::Mssql => connections::DB_TYPE_MSSQL.to_string(),
            ConnectionKind::Oracle => connections::DB_TYPE_ORACLE.to_string(),
            ConnectionKind::Db2 => connections::DB_TYPE_DB2.to_string(),
            ConnectionKind::Firebird => connections::DB_TYPE_FIREBIRD.to_string(),
            ConnectionKind::Trino => connections::DB_TYPE_TRINO.to_string(),
            ConnectionKind::Cassandra => connections::DB_TYPE_CASSANDRA.to_string(),
            ConnectionKind::Elasticsearch => connections::DB_TYPE_ELASTICSEARCH.to_string(),
            ConnectionKind::Kafka => connections::DB_TYPE_KAFKA.to_string(),
            ConnectionKind::Nats => connections::DB_TYPE_NATS.to_string(),
            ConnectionKind::Dynamodb => connections::DB_TYPE_DYNAMODB.to_string(),
        };
        let reuses_saved_password = self.password.is_empty()
            && original.is_some_and(|original| {
                original.save_password
                    && Self::is_saved_address(self.kind, &original.uri, &record.uri)
            });
        if let Some(color) = &self.color_hex {
            record.color_hex = color.clone();
        }
        // After "Don't save passwords" nothing is written: the connection asks when it connects,
        // and what an earlier run saved stays (the flag with its secret) as long as the server is
        // the same; a new server must not inherit the old one's secret.
        record.save_password = if saving {
            self.save_password && (!self.password.is_empty() || reuses_saved_password)
        } else {
            original.is_some_and(|original| {
                original.save_password
                    && Self::is_saved_address(self.kind, &original.uri, &record.uri)
            })
        };
        record.is_pinned = self.is_pinned;
        if let Some(profile) = &self.profile {
            record.connection_type = profile.type_id.clone();
            record.overrides_json = profile.overrides.to_json();
        }
        if let Some(ssh) = &self.ssh {
            // A connection that never had a tunnel keeps its settings untouched.
            let has_section = record.network_settings_json.contains("\"ssh\"");
            // Settings that cannot be read are rewritten, so a damaged record can be repaired by
            // saving it (the dialog says so).
            let unreadable = SshSettings::parse(&record.network_settings_json).is_err();
            if ssh.routed() || has_section || unreadable || *ssh != SshSettings::default() {
                record.network_settings_json = ssh.write_into(&record.network_settings_json);
            }
        }
        // Only a change is written, so a record that names no preset keeps its exact text.
        if engine_connect::preset::of_network_json(&record.network_settings_json) != self.preset {
            record.network_settings_json = engine_connect::preset::write_into(&record.network_settings_json, self.preset);
        }
        record.updated_at = now;
        Ok(record)
    }

    pub fn parse_uri_fields(&mut self) {
        if self.kind.is_file_database() {
            let uri = self.uri.trim();
            let scheme = format!("{}://", self.kind.expected_scheme());
            if uri
                .get(..scheme.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&scheme))
            {
                let rest = &uri[scheme.len()..];
                // DuckDB's one option: the file is opened read-only. (A SQLite path may hold a `?`.)
                match rest.split_once('?') {
                    Some((path, "mode=ro")) if self.kind == ConnectionKind::Duckdb => {
                        self.file_path = path.to_string();
                        self.read_only = true;
                    }
                    _ => self.file_path = rest.to_string(),
                }
                self.use_uri = false;
            }
            return;
        }

        if self.kind == ConnectionKind::Cassandra {
            self.parse_cassandra_uri();
            return;
        }
        if self.kind == ConnectionKind::Dynamodb {
            self.parse_dynamodb_uri();
            return;
        }
        if self.kind == ConnectionKind::Kafka {
            self.parse_kafka_uri();
            return;
        }
        let Ok(url) = url::Url::parse(&self.uri) else {
            return;
        };
        let Some(host) = url.host_str() else {
            return;
        };
        if self.kind == ConnectionKind::Mongodb
            && (url.scheme() == "mongodb+srv" || host.contains(','))
        {
            return;
        }
        self.host = host.to_string();
        // `https://host` means 443 to the ClickHouse driver, like any URL.
        let port = match self.kind {
            ConnectionKind::Clickhouse => url.port_or_known_default(),
            _ => url.port(),
        };
        self.port = port.map(|port| port.to_string()).unwrap_or_default();
        self.username = decode_uri_component(url.username());
        self.password = url.password().map(decode_uri_component).unwrap_or_default();
        // Firebird: the database is what follows the first `/`, so an absolute path keeps its own (`//var/lib/app.fdb`).
        let path = url.path();
        self.database = decode_uri_component(if self.kind == ConnectionKind::Firebird {
            path.strip_prefix('/').unwrap_or(path)
        } else {
            path.trim_start_matches('/')
        });
        self.uri_options = url.query().unwrap_or_default().to_string();
        self.extract_connect_timeout();
        self.extract_redis_options();
        self.extract_firebird_options();
        self.tls = TlsSettings::default();
        if let Some(family) = TlsFamily::of(self.kind) {
            let (tls, rest) = TlsSettings::extract(family, &self.uri_options);
            self.tls = tls;
            self.uri_options = rest;
        }
        if self.kind == ConnectionKind::Redis {
            self.secure = url.scheme() == "rediss";
        }
        if Self::has_secure_switch(self.kind) {
            self.extract_clickhouse_options(&url);
        }
        self.extract_search_options();
        self.extract_nats_options();
        if self.kind == ConnectionKind::Mongodb {
            if let Some((_, value)) = url.query_pairs().find(|(key, _)| key == "authSource") {
                self.auth_database = value.into_owned();
                self.uri_options = self
                    .uri_options
                    .split('&')
                    .filter(|part| !part.starts_with("authSource="))
                    .collect::<Vec<_>>()
                    .join("&");
            }
        }
        self.use_uri = false;
    }

    /// `connect_timeout=N` (PostgreSQL) / `connectTimeoutMS=N` (MongoDB) for
    /// the Advanced-tab timeout, when set and valid.
    fn connect_timeout_param(&self) -> Option<String> {
        let seconds = self.connect_timeout.trim().parse::<u32>().ok().filter(|s| *s > 0)?;
        match self.kind {
            ConnectionKind::Postgres => Some(format!("connect_timeout={seconds}")),
            ConnectionKind::Mongodb => Some(format!("connectTimeoutMS={}", seconds * 1000)),
            ConnectionKind::Mssql => Some(format!("loginTimeout={seconds}")),
            ConnectionKind::Oracle | ConnectionKind::Db2 | ConnectionKind::Firebird => Some(format!("connect_timeout={seconds}")),
            _ => None,
        }
    }

    /// The connection goes through an SSH tunnel: the host is then named as the bastion sees it
    /// (often `localhost` or a private address), so the remote-host TLS default does not apply.
    fn ssh_tunnel_enabled(&self) -> bool {
        self.ssh.as_ref().is_some_and(|ssh| ssh.enabled)
    }

    /// The TLS settings the fields produce and the free-text options without TLS parameters; `None`
    /// for a kind without a TLS tab or a URL used as entered. A TLS parameter typed into the
    /// options beats the tab (the latest edit wins: the tab may hold what a saved URL said), and the
    /// tab fills what was not typed, so none is ever written twice.
    fn tls_in_fields(&self) -> Option<(TlsFamily, TlsSettings, String)> {
        let family = TlsFamily::of(self.kind).filter(|_| !self.use_uri)?;
        let (typed, rest) = TlsSettings::extract(family, self.uri_options.trim());
        let mut tls = typed.or(self.tls.clone());
        // A socket is no network: nothing to encrypt there (`REQUIRED` would be refused).
        let socket = rest.split('&').any(|part| part.starts_with("socket=") || part.starts_with("host="));
        if self.tls_secure_default
            && tls.mode == TlsMode::Default
            && !socket
            && matches!(family, TlsFamily::Postgres | TlsFamily::MySql)
            && !self.ssh_tunnel_enabled()
            // A server that has TLS only when its operator set it up (or not at all) is not asked for it.
            && !self.preset.is_some_and(|preset| preset.has(engine_connect::preset::Quirk::NoDefaultTls))
            && new_connection::default_tls(self.kind, self.host.trim(), None).is_some()
        {
            tls.mode = TlsMode::Require;
        }
        Some((family, tls, rest))
    }

    /// ClickHouse and Trino: Secure is on, as the toggle says or as a new connection to a remote host on
    /// the TLS port convention (8443, 443) defaults to.
    fn clickhouse_secure(&self) -> bool {
        self.secure
            || (self.tls_secure_default
                && Self::has_secure_switch(self.kind)
                && !self.ssh_tunnel_enabled()
                && new_connection::default_tls(self.kind, self.host.trim(), self.port.trim().parse().ok()).is_some())
    }

    /// Moves `secure` / `ssl` / `ca_cert` out of `uri_options` into their own
    /// fields; the rest stays as the extra settings.
    fn extract_clickhouse_options(&mut self, url: &url::Url) {
        self.secure = url.scheme() == "https";
        self.ca_cert.clear();
        let mut settings = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "secure" | "ssl" => {
                    self.secure = matches!(
                        value.to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes" | "on"
                    );
                }
                "ca_cert" => self.ca_cert = value.into_owned(),
                _ => {
                    settings.append_pair(&key, &value);
                }
            }
        }
        self.uri_options = settings.finish();
    }

    /// Moves the timeout param out of `uri_options` into `connect_timeout`.
    fn extract_connect_timeout(&mut self) {
        let mut kept = Vec::new();
        for part in self.uri_options.split('&').filter(|part| !part.is_empty()) {
            match (self.kind, part.split_once('=')) {
                (ConnectionKind::Postgres, Some(("connect_timeout", value))) => {
                    self.connect_timeout = value.to_string();
                }
                (ConnectionKind::Mssql, Some(("loginTimeout", value))) if value.parse::<u32>().is_ok() => {
                    self.connect_timeout = value.to_string();
                }
                (ConnectionKind::Oracle | ConnectionKind::Db2 | ConnectionKind::Firebird, Some(("connect_timeout", value))) if value.parse::<u32>().is_ok() => {
                    self.connect_timeout = value.to_string();
                }
                (ConnectionKind::Mongodb, Some(("connectTimeoutMS", value))) => {
                    if let Ok(ms) = value.parse::<u32>() {
                        self.connect_timeout = (ms / 1000).max(1).to_string();
                    } else {
                        kept.push(part);
                    }
                }
                _ => kept.push(part),
            }
        }
        self.uri_options = kept.join("&");
    }

    /// The options of the URI that say how a Redis connection reaches its servers, as `key=value` text ready for the
    /// query: none for a standalone connection.
    fn redis_option_pairs(&self) -> Vec<(&'static str, String)> {
        if self.kind != ConnectionKind::Redis || self.redis_mode == RedisMode::Standalone {
            return Vec::new();
        }
        let encode = |text: &str| url::form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>();
        let mut pairs = vec![("mode", self.redis_mode.as_str().to_owned())];
        if self.redis_mode == RedisMode::Sentinel && !self.redis_master.trim().is_empty() {
            pairs.push(("master", encode(self.redis_master.trim())));
        }
        let nodes = redis_node_list(&self.redis_nodes);
        if !nodes.is_empty() {
            // Readable in the URL box: a host name, `:`, a port and `,` need no escape.
            let plain = nodes.iter().all(|node| node.chars().all(|ch| ch.is_ascii_alphanumeric() || "-._:[]".contains(ch)));
            pairs.push(("nodes", if plain { nodes.join(",") } else { encode(&nodes.join(",")) }));
        }
        if self.redis_mode == RedisMode::Sentinel {
            if !self.redis_sentinel_user.trim().is_empty() {
                pairs.push(("sentinel_user", encode(self.redis_sentinel_user.trim())));
            }
            if !self.redis_sentinel_password.is_empty() {
                pairs.push(("sentinel_password", encode(&self.redis_sentinel_password)));
            }
        }
        pairs
    }

    /// Takes the Redis deployment options (see [`Self::redis_option_pairs`]) out of the URL params into their fields.
    fn extract_redis_options(&mut self) {
        if self.kind != ConnectionKind::Redis {
            return;
        }
        self.redis_mode = RedisMode::Standalone;
        self.redis_master.clear();
        self.redis_nodes.clear();
        self.redis_sentinel_user.clear();
        self.redis_sentinel_password.clear();
        let mut kept = Vec::new();
        for part in self.uri_options.split('&').filter(|part| !part.is_empty()) {
            let (key, value) = url::form_urlencoded::parse(part.as_bytes())
                .next()
                .map_or((String::new(), String::new()), |(key, value)| (key.into_owned(), value.into_owned()));
            match key.as_str() {
                "mode" if value.eq_ignore_ascii_case("sentinel") || value.eq_ignore_ascii_case("cluster") => {
                    self.redis_mode = RedisMode::parse(&value);
                }
                "master" => self.redis_master = value,
                "nodes" => self.redis_nodes = redis_node_list(&value).join(", "),
                "sentinel_user" => self.redis_sentinel_user = value,
                "sentinel_password" => self.redis_sentinel_password = value,
                _ => kept.push(part),
            }
        }
        self.uri_options = kept.join("&");
    }

    /// The options of the URI a Firebird form has fields for, as `key=value` text ready for the query: the character set
    /// and the wire encryption only when they are not the driver's defaults (`UTF8`, `enabled`).
    fn firebird_option_pairs(&self) -> Vec<(&'static str, String)> {
        if self.kind != ConnectionKind::Firebird {
            return Vec::new();
        }
        let encode = |text: &str| url::form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>();
        let mut pairs = Vec::new();
        let charset = self.firebird_charset.trim();
        if !charset.is_empty() && !charset.eq_ignore_ascii_case("UTF8") {
            pairs.push(("charset", encode(charset)));
        }
        if !self.firebird_role.trim().is_empty() {
            pairs.push(("role", encode(self.firebird_role.trim())));
        }
        if self.firebird_wire_crypt != FirebirdWireCrypt::Enabled {
            pairs.push(("wire_crypt", self.firebird_wire_crypt.as_str().to_owned()));
        }
        pairs
    }

    /// Takes the Firebird options (see [`Self::firebird_option_pairs`]) out of the URL params into their fields.
    fn extract_firebird_options(&mut self) {
        if self.kind != ConnectionKind::Firebird {
            return;
        }
        self.firebird_charset.clear();
        self.firebird_role.clear();
        self.firebird_wire_crypt = FirebirdWireCrypt::Enabled;
        let mut kept = Vec::new();
        for part in self.uri_options.split('&').filter(|part| !part.is_empty()) {
            let (key, value) = url::form_urlencoded::parse(part.as_bytes())
                .next()
                .map_or((String::new(), String::new()), |(key, value)| (key.to_ascii_lowercase().replace('_', ""), value.into_owned()));
            match key.as_str() {
                "charset" => self.firebird_charset = value,
                "role" => self.firebird_role = value,
                "wirecrypt" => self.firebird_wire_crypt = FirebirdWireCrypt::parse(&value),
                _ => kept.push(part),
            }
        }
        self.uri_options = kept.join("&");
    }

    /// A Firebird connection names its database (a path on the server or an alias) and a known character set.
    fn validate_firebird(&self) -> Result<(), String> {
        if self.kind != ConnectionKind::Firebird || self.use_uri || self.host.trim().is_empty() {
            return Ok(());
        }
        if self.database.trim().is_empty() {
            return Err(t!("connection_form.firebird_database_required").into_owned());
        }
        Ok(())
    }

    /// One contact point of a `cassandra://` URL: the host as the field has it, with `port` when it names none (an IPv6 address
    /// is bracketed).
    fn cassandra_entry(host: &str, port: &str) -> String {
        let (name, own) = match host.strip_prefix('[') {
            Some(rest) => match rest.split_once("]:") {
                Some((name, own)) => (format!("[{name}]"), Some(own)),
                None => (host.to_owned(), None),
            },
            None => match host.matches(':').count() {
                0 => (host.to_owned(), None),
                1 => host.split_once(':').map_or((host.to_owned(), None), |(name, own)| (name.to_owned(), Some(own))),
                _ => (format!("[{host}]"), None),
            },
        };
        match (own, port) {
            (Some(own), _) => format!("{name}:{own}"),
            (None, "") => name,
            (None, port) => format!("{name}:{port}"),
        }
    }

    /// The contact points of the host field, each with its port (the field's, unless it names its own), or what is wrong with one.
    fn cassandra_entries(&self) -> Result<Vec<String>, String> {
        self.cassandra_entries_on("")
    }

    /// [`Self::cassandra_entries`] for a kind whose servers have a port of their own: `default_port` when neither the field nor the
    /// entry names one (`""`: none, the driver's own).
    fn cassandra_entries_on(&self, default_port: &str) -> Result<Vec<String>, String> {
        let port = self.port.trim();
        let port = if port.is_empty() { default_port } else { port };
        if !port.is_empty() && port.parse::<u16>().ok().filter(|port| *port != 0).is_none() {
            return Err(t!("connection_form.port_range").into_owned());
        }
        let entries: Vec<String> = self
            .host
            .split(',')
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(|host| Self::cassandra_entry(host, port))
            .collect();
        for entry in &entries {
            let own = match entry.strip_prefix('[') {
                Some(inner) => inner.split_once("]:").map(|(_, own)| own),
                None => entry.split_once(':').map(|(_, own)| own),
            };
            if own.is_some_and(|own| own.parse::<u16>().ok().filter(|port| *port != 0).is_none()) {
                return Err(t!("connection_form.cassandra_host_invalid", p1 = entry).into_owned());
            }
        }
        Ok(entries)
    }

    /// The URL of a Cassandra form: `cassandra://user:password@host1:9042,host2:9042/keyspace?...`, which the `url` crate cannot read
    /// back (a list of contact points with ports), so it is written and read as text.
    fn cassandra_uri(&self) -> Result<String, String> {
        let entries = self.cassandra_entries()?;
        let mut uri = String::from("cassandra://");
        if !self.username.trim().is_empty() {
            uri.push_str(&cassandra_escape(self.username.trim()));
            if !self.password.is_empty() {
                uri.push(':');
                uri.push_str(&cassandra_escape(&self.password));
            }
            uri.push('@');
        }
        uri.push_str(&entries.join(","));
        if !self.database.trim().is_empty() {
            uri.push('/');
            uri.push_str(&cassandra_escape(self.database.trim()));
        }
        let mut options: Vec<String> = Vec::new();
        if !self.cassandra_datacenter.trim().is_empty() {
            options.push(format!("datacenter={}", cassandra_escape(self.cassandra_datacenter.trim())));
        }
        if self.cassandra_consistency != CassandraConsistency::default() {
            options.push(format!("consistency={}", self.cassandra_consistency.as_str()));
        }
        if let Some(seconds) = self.cassandra_request_timeout.trim().parse::<u32>().ok().filter(|seconds| *seconds > 0) {
            options.push(format!("request_timeout={seconds}"));
        }
        if let Some(seconds) = self.connect_timeout.trim().parse::<u32>().ok().filter(|seconds| *seconds > 0) {
            options.push(format!("connect_timeout={seconds}"));
        }
        if self.secure {
            options.push("tls=true".into());
            if self.cassandra_verify != CassandraVerify::default() {
                options.push(format!("tls_verify={}", self.cassandra_verify.as_str()));
            }
            if !self.ca_cert.trim().is_empty() {
                options.push(format!("ca_cert={}", cassandra_escape(self.ca_cert.trim())));
            }
        }
        let typed = self.uri_options.trim().trim_start_matches('?');
        if !typed.is_empty() {
            options.push(typed.to_owned());
        }
        if !options.is_empty() {
            uri.push('?');
            uri.push_str(&options.join("&"));
        }
        Ok(uri)
    }

    /// Reads a `cassandra://` URL into the fields. A list whose contact points name different ports has no field for them: the URL
    /// stays as it is.
    fn parse_cassandra_uri(&mut self) {
        let text = self.uri.trim().to_owned();
        let Some(rest) = text.get(..12).filter(|scheme| scheme.eq_ignore_ascii_case("cassandra://")).map(|_| &text[12..]) else {
            return;
        };
        let rest = rest.split('#').next().unwrap_or_default();
        let (before_query, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, path) = before_query.split_once('/').unwrap_or((before_query, ""));
        let (userinfo, hosts) = authority.rsplit_once('@').map_or((None, authority), |(userinfo, hosts)| (Some(userinfo), hosts));
        let mut ports: Vec<Option<&str>> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for entry in hosts.split(',').map(str::trim).filter(|entry| !entry.is_empty()) {
            let (name, port) = match entry.strip_prefix('[') {
                Some(inner) => match inner.split_once("]:") {
                    Some((name, port)) => (format!("[{name}]"), Some(port)),
                    None => (entry.to_owned(), None),
                },
                None => match entry.split_once(':') {
                    Some((name, port)) => (name.to_owned(), Some(port)),
                    None => (entry.to_owned(), None),
                },
            };
            names.push(name);
            ports.push(port);
        }
        if names.is_empty() || ports.iter().any(|port| *port != ports[0]) {
            return;
        }
        let (user, password) = match userinfo {
            Some(userinfo) => match userinfo.split_once(':') {
                Some((user, password)) => (decode_uri_component(user), Some(decode_uri_component(password))),
                None => (decode_uri_component(userinfo), None),
            },
            None => (String::new(), None),
        };
        self.host = names.join(",");
        self.port = ports[0].unwrap_or_default().to_owned();
        self.username = user;
        self.password = password.unwrap_or_default();
        self.database = decode_uri_component(path);
        self.cassandra_datacenter.clear();
        self.cassandra_consistency = CassandraConsistency::default();
        self.cassandra_verify = CassandraVerify::default();
        self.cassandra_request_timeout.clear();
        self.connect_timeout.clear();
        self.secure = false;
        self.ca_cert.clear();
        let mut kept: Vec<&str> = Vec::new();
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = decode_uri_component(value);
            match (key.to_ascii_lowercase().as_str(), value.as_str()) {
                ("datacenter", _) => self.cassandra_datacenter = value,
                ("consistency", level) if CassandraConsistency::parse(level).is_some() => {
                    self.cassandra_consistency = CassandraConsistency::parse(level).unwrap_or_default();
                }
                ("tls", flag) => self.secure = matches!(flag.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"),
                ("tls_verify", mode) if CassandraVerify::parse(mode).is_some() => {
                    self.cassandra_verify = CassandraVerify::parse(mode).unwrap_or_default();
                }
                ("ca_cert", _) => self.ca_cert = value,
                ("request_timeout", seconds) if seconds.parse::<u32>().is_ok() => self.cassandra_request_timeout = value,
                ("connect_timeout", seconds) if seconds.parse::<u32>().is_ok() => self.connect_timeout = value,
                _ => kept.push(pair),
            }
        }
        self.uri_options = kept.join("&");
        self.use_uri = false;
    }

    /// A Cassandra form names its contact points rightly and a CA file only with TLS on (the driver refuses one without).
    fn validate_cassandra(&self) -> Result<(), String> {
        if self.kind != ConnectionKind::Cassandra || self.use_uri || self.host.trim().is_empty() {
            return Ok(());
        }
        self.cassandra_entries()?;
        if !self.cassandra_request_timeout.trim().is_empty()
            && self.cassandra_request_timeout.trim().parse::<u32>().ok().filter(|seconds| (1..=3600).contains(seconds)).is_none()
        {
            return Err(t!("connection_form.cassandra_request_timeout_range").into_owned());
        }
        if !self.password.is_empty() && self.username.trim().is_empty() {
            return Err(t!("connection_form.cassandra_password_needs_user").into_owned());
        }
        if !self.secure && !self.ca_cert.trim().is_empty() {
            return Err(t!("connection_form.cassandra_ca_needs_tls").into_owned());
        }
        Ok(())
    }

    /// The URL of a Kafka form: `kafka://user:password@host1:9092,host2:9092/?sasl=...&tls=true&...`, written and read as text like a
    /// Cassandra one (a list of bootstrap servers with ports is no URL to the `url` crate).
    fn kafka_uri(&self) -> Result<String, String> {
        let entries = self.cassandra_entries_on(KAFKA_PORT)?;
        let mut uri = String::from("kafka://");
        if !self.username.trim().is_empty() {
            uri.push_str(&cassandra_escape(self.username.trim()));
            if !self.password.is_empty() {
                uri.push(':');
                uri.push_str(&cassandra_escape(&self.password));
            }
            uri.push('@');
        }
        uri.push_str(&entries.join(","));
        let mut options: Vec<String> = Vec::new();
        if self.kafka_sasl != KafkaSasl::None {
            options.push(format!("sasl={}", self.kafka_sasl.as_str()));
        }
        if self.secure {
            options.push("tls=true".into());
            if self.cassandra_verify != CassandraVerify::default() {
                options.push(format!("tls_verify={}", self.cassandra_verify.as_str()));
            }
            for (key, value) in [("ca_cert", &self.ca_cert), ("client_cert", &self.kafka_client_cert), ("client_key", &self.kafka_client_key)] {
                if !value.trim().is_empty() {
                    options.push(format!("{key}={}", cassandra_escape(value.trim())));
                }
            }
        }
        if self.kafka_show_internal {
            options.push("show_internal=true".into());
        }
        if let Some(seconds) = self.cassandra_request_timeout.trim().parse::<u32>().ok().filter(|seconds| *seconds > 0) {
            options.push(format!("request_timeout={seconds}"));
        }
        if let Some(seconds) = self.connect_timeout.trim().parse::<u32>().ok().filter(|seconds| *seconds > 0) {
            options.push(format!("connect_timeout={seconds}"));
        }
        let typed = self.uri_options.trim().trim_start_matches('?');
        if !typed.is_empty() {
            options.push(typed.to_owned());
        }
        if !options.is_empty() {
            uri.push_str("/?");
            uri.push_str(&options.join("&"));
        }
        Ok(uri)
    }

    /// Reads a `kafka://` URL into the fields. A list whose bootstrap servers name different ports has no field for them: the URL
    /// stays as it is.
    fn parse_kafka_uri(&mut self) {
        let text = self.uri.trim().to_owned();
        let Some(rest) = text.get(..8).filter(|scheme| scheme.eq_ignore_ascii_case("kafka://")).map(|_| &text[8..]) else {
            return;
        };
        let rest = rest.split('#').next().unwrap_or_default();
        let (before_query, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, _path) = before_query.split_once('/').unwrap_or((before_query, ""));
        let (userinfo, hosts) = authority.rsplit_once('@').map_or((None, authority), |(userinfo, hosts)| (Some(userinfo), hosts));
        let mut ports: Vec<Option<&str>> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for entry in hosts.split(',').map(str::trim).filter(|entry| !entry.is_empty()) {
            let (name, port) = match entry.strip_prefix('[') {
                Some(inner) => match inner.split_once("]:") {
                    Some((name, port)) => (format!("[{name}]"), Some(port)),
                    None => (entry.to_owned(), None),
                },
                None => match entry.split_once(':') {
                    Some((name, port)) => (name.to_owned(), Some(port)),
                    None => (entry.to_owned(), None),
                },
            };
            names.push(name);
            ports.push(port);
        }
        if names.is_empty() || ports.iter().any(|port| *port != ports[0]) {
            return;
        }
        let (user, password) = match userinfo {
            Some(userinfo) => match userinfo.split_once(':') {
                Some((user, password)) => (decode_uri_component(user), Some(decode_uri_component(password))),
                None => (decode_uri_component(userinfo), None),
            },
            None => (String::new(), None),
        };
        self.host = names.join(",");
        self.port = ports[0].unwrap_or_default().to_owned();
        self.username = user;
        self.password = password.unwrap_or_default();
        self.database.clear();
        self.kafka_sasl = KafkaSasl::None;
        self.kafka_client_cert.clear();
        self.kafka_client_key.clear();
        self.kafka_show_internal = false;
        self.cassandra_verify = CassandraVerify::default();
        self.cassandra_request_timeout.clear();
        self.connect_timeout.clear();
        self.secure = false;
        self.ca_cert.clear();
        let mut kept: Vec<&str> = Vec::new();
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = decode_uri_component(value);
            match (key.to_ascii_lowercase().as_str(), value.as_str()) {
                ("sasl", mechanism) if KafkaSasl::parse(mechanism).is_some() => self.kafka_sasl = KafkaSasl::parse(mechanism).unwrap_or_default(),
                ("tls", flag) => self.secure = matches!(flag.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"),
                ("tls_verify", mode) if CassandraVerify::parse(mode).is_some() => {
                    self.cassandra_verify = CassandraVerify::parse(mode).unwrap_or_default();
                }
                ("ca_cert", _) => self.ca_cert = value,
                ("client_cert", _) => self.kafka_client_cert = value,
                ("client_key", _) => self.kafka_client_key = value,
                ("show_internal", flag) => self.kafka_show_internal = matches!(flag.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"),
                ("request_timeout", seconds) if seconds.parse::<u32>().is_ok() => self.cassandra_request_timeout = value,
                ("connect_timeout", seconds) if seconds.parse::<u32>().is_ok() => self.connect_timeout = value,
                _ => kept.push(pair),
            }
        }
        self.uri_options = kept.join("&");
        self.use_uri = false;
    }

    /// A Kafka form names its bootstrap servers rightly, names a user when it signs in (the password may be left empty: it is then
    /// asked for when it connects) and no login when it does not, and has TLS on for the files of a certificate (the driver refuses
    /// them without).
    fn validate_kafka(&self) -> Result<(), String> {
        if self.kind != ConnectionKind::Kafka || self.use_uri || self.host.trim().is_empty() {
            return Ok(());
        }
        self.cassandra_entries_on(KAFKA_PORT)?;
        if !self.cassandra_request_timeout.trim().is_empty()
            && self.cassandra_request_timeout.trim().parse::<u32>().ok().filter(|seconds| (1..=3600).contains(seconds)).is_none()
        {
            return Err(t!("connection_form.cassandra_request_timeout_range").into_owned());
        }
        if self.kafka_sasl != KafkaSasl::None && self.username.trim().is_empty() {
            return Err(t!("connection_form.kafka_sasl_needs_login").into_owned());
        }
        if self.kafka_sasl == KafkaSasl::None && (!self.username.trim().is_empty() || !self.password.is_empty()) {
            return Err(t!("connection_form.kafka_login_needs_sasl").into_owned());
        }
        if !self.secure && [&self.ca_cert, &self.kafka_client_cert, &self.kafka_client_key].iter().any(|file| !file.trim().is_empty()) {
            return Err(t!("connection_form.kafka_files_need_tls").into_owned());
        }
        if self.kafka_client_cert.trim().is_empty() != self.kafka_client_key.trim().is_empty() {
            return Err(t!("connection_form.kafka_client_files_together").into_owned());
        }
        Ok(())
    }

    /// A NATS login that has no user name: none at all, a token, a seed, a credentials file.
    fn nats_hides_user(&self) -> bool {
        self.kind == ConnectionKind::Nats && self.nats_auth != NatsAuth::Password
    }

    /// A NATS login with no secret (none, a credentials file: the file holds it).
    fn nats_hides_secret(&self) -> bool {
        self.kind == ConnectionKind::Nats && !self.nats_auth.has_secret()
    }

    /// Elasticsearch and OpenSearch with the secret as an API key.
    fn search_api_key_mode(&self) -> bool {
        self.kind == ConnectionKind::Elasticsearch && self.search_api_key
    }

    /// The options of the URI an Elasticsearch or OpenSearch form has fields for, as `key=value` text ready for the query: the API
    /// key (the option is there without a value when none is typed, which says the connection's secret is a key), a certificate that
    /// is not checked, and the system indices.
    fn search_option_pairs(&self) -> Vec<(&'static str, String)> {
        if self.kind != ConnectionKind::Elasticsearch {
            return Vec::new();
        }
        let mut pairs = Vec::new();
        if self.search_api_key {
            pairs.push(("api_key", url::form_urlencoded::byte_serialize(self.password.as_bytes()).collect::<String>()));
        }
        if self.search_skip_verify && self.clickhouse_secure() {
            pairs.push(("tls_verify", "false".to_owned()));
        }
        if self.search_system_indices {
            pairs.push(("system_indices", "true".to_owned()));
        }
        pairs
    }

    /// Takes the options of `search_option_pairs` out of the URL params into their fields.
    fn extract_search_options(&mut self) {
        if self.kind != ConnectionKind::Elasticsearch {
            return;
        }
        self.search_api_key = false;
        self.search_skip_verify = false;
        self.search_system_indices = false;
        let mut kept = Vec::new();
        for part in self.uri_options.split('&').filter(|part| !part.is_empty()) {
            let (key, value) = url::form_urlencoded::parse(part.as_bytes())
                .next()
                .map_or((String::new(), String::new()), |(key, value)| (key.into_owned(), value.into_owned()));
            match key.as_str() {
                "api_key" => {
                    self.search_api_key = true;
                    // The key typed into a URL is the form's secret.
                    if !value.is_empty() {
                        self.password = value;
                    }
                }
                "tls_verify" => self.search_skip_verify = matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off"),
                "system_indices" => self.search_system_indices = matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"),
                _ => kept.push(part),
            }
        }
        self.uri_options = kept.join("&");
    }

    /// The options of the URI a NATS form has fields for (`key=value`, the value encoded): how it logs in, the credentials file, the other
    /// servers, a certificate that is not checked and the client certificate and key.
    fn nats_option_pairs(&self) -> Vec<(&'static str, String)> {
        if self.kind != ConnectionKind::Nats {
            return Vec::new();
        }
        let encode = |text: &str| url::form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>();
        let mut pairs = Vec::new();
        // Only no login says itself. A user alone is not a password login: it is how a token is written (`nats://TOKEN@host`).
        if self.nats_auth != NatsAuth::None {
            pairs.push(("auth", self.nats_auth.as_str().to_owned()));
        }
        if self.nats_auth == NatsAuth::Credentials && !self.nats_creds.trim().is_empty() {
            pairs.push(("creds", encode(self.nats_creds.trim())));
        }
        let servers: Vec<&str> = redis_node_list(&self.nats_servers);
        if !servers.is_empty() {
            pairs.push(("servers", servers.iter().map(|server| encode(server)).collect::<Vec<_>>().join("%2C")));
        }
        if self.nats_skip_verify && self.clickhouse_secure() {
            pairs.push(("tls_verify", "false".to_owned()));
        }
        if !self.nats_client_cert.trim().is_empty() && !self.nats_client_key.trim().is_empty() && self.clickhouse_secure() {
            pairs.push(("client_cert", encode(self.nats_client_cert.trim())));
            pairs.push(("client_key", encode(self.nats_client_key.trim())));
        }
        pairs
    }

    /// Takes the options of `nats_option_pairs` out of the URL params into their fields.
    fn extract_nats_options(&mut self) {
        if self.kind != ConnectionKind::Nats {
            return;
        }
        let mut named = None;
        self.nats_creds.clear();
        self.nats_servers.clear();
        self.nats_skip_verify = false;
        self.nats_client_cert.clear();
        self.nats_client_key.clear();
        let mut kept = Vec::new();
        for part in self.uri_options.split('&').filter(|part| !part.is_empty()) {
            let (key, value) = url::form_urlencoded::parse(part.as_bytes())
                .next()
                .map_or((String::new(), String::new()), |(key, value)| (key.into_owned(), value.into_owned()));
            match key.as_str() {
                "auth" => named = NatsAuth::parse(&value).or(named),
                "creds" | "credentials" => self.nats_creds = value,
                "servers" => self.nats_servers = redis_node_list(&value).join(", "),
                "tls_verify" => self.nats_skip_verify = matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off"),
                "client_cert" => self.nats_client_cert = value,
                "client_key" => self.nats_client_key = value,
                // The server's own spelling of `secure`.
                "tls" => self.secure = matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"),
                _ => kept.push(part),
            }
        }
        self.uri_options = kept.join("&");
        // With no `auth=`, a user alone is a token, as the driver reads it.
        self.nats_auth = named.unwrap_or(match (self.username.is_empty(), self.password.is_empty()) {
            (true, true) => NatsAuth::None,
            (false, true) => NatsAuth::Token,
            _ => NatsAuth::Password,
        });
        // A token or a seed written where the user goes is the secret: it is kept as one, never as a user name in the saved URI.
        if matches!(self.nats_auth, NatsAuth::Token | NatsAuth::NKey) && self.password.is_empty() {
            self.password = std::mem::take(&mut self.username);
        }
    }

    /// What the driver refuses, said before the connection is saved: a login that lacks what it needs, a credentials file that is not named,
    /// a client certificate without its key, and a CA file together with a certificate that is not checked. An empty password, token or
    /// seed is not refused here: it may be saved already, or is asked for when it connects.
    fn validate_nats(&self) -> Result<(), String> {
        if self.kind != ConnectionKind::Nats || self.use_uri {
            return Ok(());
        }
        match self.nats_auth {
            NatsAuth::Password if self.username.trim().is_empty() => return Err(t!("connection_form.nats_password_needs_user").into_owned()),
            NatsAuth::Credentials if self.nats_creds.trim().is_empty() => return Err(t!("connection_form.nats_creds_missing").into_owned()),
            _ => {}
        }
        if self.nats_auth == NatsAuth::NKey && !self.password.is_empty() && !["SU", "SA", "SO", "SN"].iter().any(|prefix| self.password.starts_with(prefix)) {
            return Err(t!("connection_form.nats_nkey_seed").into_owned());
        }
        if self.nats_client_cert.trim().is_empty() != self.nats_client_key.trim().is_empty() {
            return Err(t!("connection_form.nats_client_cert_needs_key").into_owned());
        }
        let secure = self.clickhouse_secure();
        if !secure && (!self.ca_cert.trim().is_empty() || !self.nats_client_cert.trim().is_empty()) {
            return Err(t!("connection_form.nats_files_need_tls").into_owned());
        }
        if secure && self.nats_skip_verify && !self.ca_cert.trim().is_empty() {
            return Err(t!("connection_form.search_ca_and_unverified").into_owned());
        }
        for server in redis_node_list(&self.nats_servers) {
            let port_ok = server.rsplit_once(':').is_none_or(|(_, port)| port.parse::<u16>().is_ok());
            if server.contains(['/', '@']) || !port_ok {
                return Err(t!("connection_form.nats_server_invalid", server = server).into_owned());
            }
        }
        Ok(())
    }

    /// What the driver refuses, said before the connection is saved: a password or an API key is sent only over TLS (and not through an
    /// SSH tunnel, which TLS with a checked certificate cannot go through), a password needs a user, a CA file needs TLS, and a CA file
    /// and an unchecked certificate contradict each other.
    fn validate_search(&self, uri: &str) -> Result<(), String> {
        if self.kind != ConnectionKind::Elasticsearch {
            return Ok(());
        }
        let Ok(url) = url::Url::parse(uri) else {
            return Ok(());
        };
        let flag = |names: &[&str]| {
            url.query_pairs().find(|(key, _)| names.contains(&key.as_ref())).map(|(_, value)| matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"))
        };
        let secure = flag(&["secure", "ssl"]).unwrap_or(false);
        let unverified = url.query_pairs().any(|(key, value)| key == "tls_verify" && matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off"));
        let has_ca = url.query_pairs().any(|(key, value)| key == "ca_cert" && !value.is_empty());
        let has_key = url.query_pairs().any(|(key, value)| key == "api_key" && !value.is_empty()) || self.search_api_key_mode() && !self.password.is_empty();
        let has_password = url.password().is_some_and(|password| !password.is_empty());
        if (has_key || has_password) && !secure {
            return Err(t!("connection_form.search_secret_needs_tls").into_owned());
        }
        if has_password && url.username().is_empty() {
            return Err(t!("connection_form.search_password_needs_user").into_owned());
        }
        if has_ca && !secure {
            return Err(t!("connection_form.search_ca_needs_tls").into_owned());
        }
        if has_ca && unverified {
            return Err(t!("connection_form.search_ca_and_unverified").into_owned());
        }
        Ok(())
    }

    /// A Trino password is sent only over TLS: the driver refuses a connection with one and no `secure=true`, and the form says
    /// so before it is saved. An SSH tunnel refuses TLS, so a password and a tunnel cannot go together.
    fn validate_trino(&self, uri: &str) -> Result<(), String> {
        if self.kind != ConnectionKind::Trino {
            return Ok(());
        }
        let Ok(url) = url::Url::parse(uri) else {
            return Ok(());
        };
        let secure = url.query_pairs().any(|(key, value)| {
            matches!(key.as_ref(), "secure" | "ssl") && matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
        });
        if url.password().is_some_and(|password| !password.is_empty()) {
            // TLS cannot go through an SSH tunnel (the certificate names the host, the tunnel makes it `127.0.0.1`), so the
            // way the message above asks for is closed: say so, rather than fail when the connection is opened.
            if self.ssh.as_ref().is_some_and(|ssh| ssh.routed()) {
                return Err(t!("connection_form.trino_password_through_tunnel").into_owned());
            }
            if !secure {
                return Err(t!("connection_form.trino_password_needs_tls").into_owned());
            }
        }
        Ok(())
    }

    /// A Sentinel or cluster form must say what it needs, and every node must be `host` or `host:port`.
    fn validate_redis_nodes(&self) -> Result<(), String> {
        if self.kind != ConnectionKind::Redis || self.redis_mode == RedisMode::Standalone {
            return Ok(());
        }
        if self.redis_mode == RedisMode::Sentinel && self.redis_master.trim().is_empty() {
            return Err(t!("connection_form.redis_master_required").into_owned());
        }
        for node in redis_node_list(&self.redis_nodes) {
            let port_ok = |port: &str| port.parse::<u16>().is_ok_and(|port| port != 0);
            let valid = match node.rsplit_once(':') {
                Some((host, port)) if !host.contains(':') || host.ends_with(']') => !host.is_empty() && port_ok(port),
                Some(_) => node.starts_with('[') && node.ends_with(']'),
                None => true,
            };
            if !valid {
                return Err(t!("connection_form.redis_node_invalid", p1 = node).into_owned());
            }
        }
        Ok(())
    }

    /// Redis Sentinels: the Sentinel password the form carries (typed in its field or in the URL params). Like the password it
    /// goes to the credential store when the connection is saved, and stays out of the saved URI.
    pub(crate) fn sentinel_password_from_uri(&self) -> Option<String> {
        if self.kind != ConnectionKind::Redis || self.redis_mode != RedisMode::Sentinel {
            return None;
        }
        connections::sentinel_password_option_of_uri(&self.effective_uri().ok()?)
    }

    /// Whether the fields name somewhere to connect to: the host, and for DynamoDB (whose region a profile, the environment or
    /// an endpoint can stand for) any of its address fields.
    fn has_address(&self) -> bool {
        !self.host.trim().is_empty()
            || (self.kind == ConnectionKind::Dynamodb
                && [&self.username, &self.aws_profile, &self.aws_endpoint].iter().any(|field| !field.trim().is_empty()))
    }

    /// A DynamoDB form with no access key id signs in with a profile or the environment: what is in the password field is not sent.
    fn dynamodb_hides_secret(&self) -> bool {
        self.kind == ConnectionKind::Dynamodb && !self.use_uri && self.username.trim().is_empty()
    }

    /// `dynamodb://[access_key_id[:secret]@]region[?profile=&endpoint=&session_token=]`, each part percent-encoded (the driver
    /// reads the options as a form, where a bare `+` is a space).
    fn dynamodb_uri(&self) -> Result<String, String> {
        let mut uri = String::from("dynamodb://");
        let user = self.username.trim();
        if !user.is_empty() {
            uri.push_str(&cassandra_escape(user));
            if !self.password.is_empty() {
                uri.push(':');
                uri.push_str(&cassandra_escape(&self.password));
            }
            uri.push('@');
        }
        let region = self.host.trim().to_ascii_lowercase();
        if !region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err(t!("connection_form.dynamodb_region_invalid").into_owned());
        }
        uri.push_str(&region);
        let mut options = Vec::new();
        if !self.aws_profile.trim().is_empty() {
            options.push(format!("profile={}", cassandra_escape(self.aws_profile.trim())));
        }
        if !self.aws_endpoint.trim().is_empty() {
            options.push(format!("endpoint={}", cassandra_escape(self.aws_endpoint.trim())));
        }
        if self.aws_temporary {
            options.push(format!("session_token={}", cassandra_escape(self.aws_session_token.trim())));
        }
        if !self.uri_options.trim().is_empty() {
            options.push(self.uri_options.trim().to_owned());
        }
        if !options.is_empty() {
            uri.push('?');
            uri.push_str(&options.join("&"));
        }
        Ok(uri)
    }

    /// Reads a `dynamodb://` URI into the fields. The token of a saved URI is empty (`session_token=`): the store holds it.
    fn parse_dynamodb_uri(&mut self) {
        let Ok(url) = url::Url::parse(self.uri.trim()) else {
            return;
        };
        if url.scheme() != "dynamodb" {
            return;
        }
        self.host = url.host_str().unwrap_or_default().to_owned();
        self.port.clear();
        self.database.clear();
        self.username = decode_uri_component(url.username());
        self.password = url.password().map(decode_uri_component).unwrap_or_default();
        self.aws_profile.clear();
        self.aws_endpoint.clear();
        self.aws_temporary = false;
        self.aws_session_token.clear();
        let mut kept = Vec::new();
        for part in url.query().unwrap_or_default().split('&').filter(|part| !part.is_empty()) {
            let (key, value) = url::form_urlencoded::parse(part.as_bytes())
                .next()
                .map_or((String::new(), String::new()), |(key, value)| (key.into_owned(), value.into_owned()));
            match key.as_str() {
                "profile" => self.aws_profile = value,
                "endpoint" => self.aws_endpoint = value,
                "session_token" => {
                    self.aws_temporary = true;
                    self.aws_session_token = value;
                }
                _ => kept.push(part),
            }
        }
        self.uri_options = kept.join("&");
        self.use_uri = false;
    }

    /// What the driver refuses, said before the connection is saved: an access key needs its region, a secret its access key id,
    /// a profile and an access key exclude each other, and a session token goes with an access key.
    fn validate_dynamodb(&self) -> Result<(), String> {
        if self.kind != ConnectionKind::Dynamodb || self.use_uri || !self.has_address() {
            return Ok(());
        }
        let user = !self.username.trim().is_empty();
        let key = if user && !self.aws_profile.trim().is_empty() {
            Some("connection_form.dynamodb_profile_or_key")
        } else if user && self.host.trim().is_empty() {
            Some("connection_form.dynamodb_region_needed")
        } else if !user && !self.password.is_empty() && self.aws_profile.trim().is_empty() {
            Some("connection_form.dynamodb_secret_needs_key_id")
        } else if !user && self.aws_temporary {
            Some("connection_form.dynamodb_token_needs_key")
        } else if self.aws_endpoint.contains('@') {
            // It is kept in the saved address as it is written: no user or password may be in it.
            Some("connection_form.dynamodb_endpoint_invalid")
        } else {
            None
        };
        match key {
            Some(key) => Err(t!(key).into_owned()),
            None => Ok(()),
        }
    }

    /// DynamoDB: the session token the form carries. Like the password it goes to the credential store when the connection is
    /// saved, and stays out of the saved URI.
    pub(crate) fn session_token_from_uri(&self) -> Option<String> {
        if self.kind != ConnectionKind::Dynamodb {
            return None;
        }
        connections::session_token_option_of_uri(&self.effective_uri().ok()?)
    }

    fn effective_uri(&self) -> Result<String, String> {
        if self.use_uri {
            let uri = self.uri.trim();
            return Ok(connections::normalize_uri_scheme(uri));
        }
        if self.kind == ConnectionKind::Dynamodb {
            return if self.has_address() { self.dynamodb_uri() } else { Ok(connections::normalize_uri_scheme(self.uri.trim())) };
        }
        if self.kind.is_file_database() {
            let uri = self.uri.trim();
            let scheme = format!("{}://", self.kind.expected_scheme());
            let path = if self.file_path.trim().is_empty() {
                uri.get(..scheme.len())
                    .filter(|prefix| prefix.eq_ignore_ascii_case(&scheme))
                    .map(|_| &uri[scheme.len()..])
                    .unwrap_or_default()
            } else {
                self.file_path.trim()
            };
            if path.is_empty() {
                return Ok(String::new());
            }
            let read_only = self.kind == ConnectionKind::Duckdb && self.read_only && path != ":memory:";
            return Ok(format!("{scheme}{path}{}", if read_only { "?mode=ro" } else { "" }));
        }
        let host = self.host.trim();
        if host.is_empty() {
            return Ok(connections::normalize_uri_scheme(self.uri.trim()));
        }
        if self.kind == ConnectionKind::Cassandra {
            return self.cassandra_uri();
        }
        if self.kind == ConnectionKind::Kafka {
            return self.kafka_uri();
        }
        let scheme = match self.kind {
            ConnectionKind::Postgres => "postgresql",
            ConnectionKind::Redis if self.secure => "rediss",
            ConnectionKind::Elasticsearch if self.preset.is_some_and(|preset| preset.id == "opensearch") => "opensearch",
            _ => self.kind.expected_scheme(),
        };
        let mut url = url::Url::parse(&format!("{scheme}://{host}"))
            .map_err(|_| t!("connection_form.invalid_uri").into_owned())?;
        // An API key is the whole login: the User field is hidden then, so a name left in it (the OpenSearch tile fills `admin`) is not sent.
        // A token, a seed and a credentials file name no user either.
        if !self.username.trim().is_empty() && !self.search_api_key_mode() && !self.nats_hides_user() {
            url.set_username(&connections::url_userinfo(self.username.trim()))
                .map_err(|_| t!("connection_form.invalid_uri").into_owned())?;
        }
        // An API key is not a password: it is the `api_key` option below.
        if !self.password.is_empty() && !self.search_api_key_mode() && !self.nats_hides_secret() {
            url.set_password(Some(&connections::url_userinfo(&self.password)))
                .map_err(|_| t!("connection_form.invalid_uri").into_owned())?;
        }
        if !self.port.trim().is_empty() {
            let port = self
                .port
                .trim()
                .parse::<u16>()
                .map_err(|_| t!("connection_form.port_range").into_owned())?;
            if port == 0 {
                return Err(t!("connection_form.port_range").into_owned());
            }
            url.set_port(Some(port))
                .map_err(|_| t!("connection_form.invalid_uri").into_owned())?;
        }
        if !self.database.trim().is_empty() {
            // A Windows path's `\` is written `%5C` (a URL with a backslash is read differently by each parser).
            let database = connections::url_userinfo(self.database.trim());
            let database = if self.kind == ConnectionKind::Firebird { database.replace('\\', "%5C") } else { database.into_owned() };
            url.set_path(&format!("/{database}"));
        }
        let tls = self.tls_in_fields();
        let mut options = match &tls {
            Some((_, _, rest)) => rest.clone(),
            None => self.uri_options.trim().to_string(),
        };
        // ClickHouse: `secure` / `ca_cert` typed into the options beat the Connection tab's.
        let (typed_secure, typed_ca, rest) = take_clickhouse_tls(self.kind, &options);
        options = rest;
        if let Some(param) = self.connect_timeout_param() {
            if !options.is_empty() {
                options.push('&');
            }
            options.push_str(&param);
        }
        if let Some((family, tls, _)) = &tls {
            tls.append_to(*family, &mut options);
        }
        for (key, value) in self.redis_option_pairs().into_iter().chain(self.firebird_option_pairs()).chain(self.search_option_pairs()).chain(self.nats_option_pairs()) {
            if !options.is_empty() {
                options.push('&');
            }
            options.push_str(key);
            options.push('=');
            options.push_str(&value);
        }
        if !options.is_empty() {
            url.set_query(Some(&options));
        }
        if self.kind == ConnectionKind::Mongodb && !self.auth_database.trim().is_empty() {
            url.query_pairs_mut()
                .append_pair("authSource", self.auth_database.trim());
        }
        let ca_cert = typed_ca.as_deref().unwrap_or(self.ca_cert.trim());
        let secure = typed_secure.unwrap_or_else(|| self.clickhouse_secure());
        // The CA file field is hidden without TLS and with the certificate check off: what is left in it is not sent (the driver refuses
        // a CA file there).
        let ca_cert = if (self.kind == ConnectionKind::Elasticsearch && (!secure || self.search_skip_verify)) || (self.kind == ConnectionKind::Nats && (!secure || self.nats_skip_verify)) { "" } else { ca_cert };
        if Self::has_secure_switch(self.kind) && (secure || !ca_cert.is_empty()) {
            let mut pairs = url.query_pairs_mut();
            if secure {
                pairs.append_pair("secure", "true");
            }
            if !ca_cert.is_empty() {
                pairs.append_pair("ca_cert", ca_cert);
            }
        }
        Ok(url.to_string())
    }

    pub(crate) fn userinfo_password(&self) -> Option<String> {
        let uri = self.effective_uri().ok()?;
        // A list of contact points with ports is no URL to the `url` crate: the authority is read as text.
        if matches!(self.kind, ConnectionKind::Mongodb | ConnectionKind::Cassandra | ConnectionKind::Kafka) {
            let authority_start = uri.find("://")? + 3;
            let authority_end = uri[authority_start..]
                .find(['/', '?', '#'])
                .map(|offset| authority_start + offset)
                .unwrap_or(uri.len());
            let authority = &uri[authority_start..authority_end];
            let userinfo = authority.rsplit_once('@')?.0;
            let password = userinfo.split_once(':')?.1;
            return Some(decode_uri_component(password));
        }
        url::Url::parse(&uri)
            .ok()?
            .password()
            .map(decode_uri_component)
    }

    /// The password the URI carries: the userinfo one, else a `?password=` option. Either goes to
    /// the credential store when the connection is saved, and neither stays in the saved URI.
    pub(crate) fn password_from_uri(&self) -> Option<String> {
        self.userinfo_password().or_else(|| {
            let uri = self.effective_uri().ok()?;
            connections::password_option_of_uri(&uri)
        })
    }

    /// Oracle: the wallet password the URI carries (`walletpassword=` in the URL options). Like the
    /// password it goes to the credential store when the connection is saved, and stays out of the
    /// saved URI.
    pub(crate) fn wallet_password_from_uri(&self) -> Option<String> {
        if self.kind != ConnectionKind::Oracle {
            return None;
        }
        connections::wallet_password_option_of_uri(&self.effective_uri().ok()?)
    }
}

/// ClickHouse and Trino: the `secure` / `ssl` and `ca_cert` typed into the URL options (what the Connection
/// tab holds as the Secure switch and the CA file), and the options without them. Any other kind
/// keeps its options.
pub(crate) fn take_clickhouse_tls(kind: ConnectionKind, options: &str) -> (Option<bool>, Option<String>, String) {
    if !ConnectionFormState::has_secure_switch(kind) {
        return (None, None, options.to_string());
    }
    let (mut secure, mut ca_cert) = (None, None);
    let mut kept = Vec::new();
    for part in options.split('&').filter(|part| !part.is_empty()) {
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        let value = decode_uri_component(value);
        match name {
            "secure" | "ssl" => secure = Some(matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")),
            "ca_cert" => ca_cert = Some(value.trim().to_string()).filter(|path| !path.is_empty()),
            _ => kept.push(part),
        }
    }
    (secure, ca_cert, kept.join("&"))
}

/// The database a saved address names in its path (`None` when it names none).
pub(crate) fn database_of_uri(uri: &str) -> Option<String> {
    let url = url::Url::parse(uri).ok()?;
    let database = decode_uri_component(url.path().trim_matches('/'));
    (!database.is_empty()).then_some(database)
}

pub(crate) fn decode_uri_component(value: &str) -> String {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                decoded.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(decoded).unwrap_or_else(|_| value.to_string())
}

/// The first host and the database of a URI, from its text (a seed list does not parse as a URL).
fn uri_host_and_database(uri: &str) -> Option<(String, String)> {
    let rest = uri.trim().split_once("://")?.1;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let hosts = authority.rsplit_once('@').map_or(authority, |(_, hosts)| hosts);
    let host = hosts.split(',').next().unwrap_or_default().to_owned();
    let database = rest[end..].strip_prefix('/').and_then(|path| path.split(['?', '#']).next()).unwrap_or_default();
    Some((host, decode_uri_component(database)))
}

/// `10.0.12.5` → `12.5`, `10.0.12.5:5432` → `12.5`, `db1.example.com` → `db1`, `[::1]` and `[::1]:5432` → `::1`.
fn short_host(host: &str) -> String {
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        // One colon is `host:port`; more are an IPv6 address.
        None if host.matches(':').count() == 1 => host.split(':').next().unwrap_or(host),
        None => host,
    };
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return host.rsplitn(3, '.').take(2).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(".");
    }
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        return host.to_owned();
    }
    host.split('.').next().unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(kind: ConnectionKind, uri: &str) -> ConnectionFormState {
        ConnectionFormState {
            name: "Local database".to_string(),
            kind,
            uri: uri.to_string(),
            password: "p@ss:word".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn postgres_form_sanitizes_persisted_uri_and_rehydrates_runtime_uri() {
        let form = form(
            ConnectionKind::Postgres,
            "postgresql://alice:old-secret@localhost:5432/app",
        );

        assert_eq!(
            form.persisted_uri().unwrap(),
            "postgresql://alice@localhost:5432/app"
        );
        assert_eq!(
            form.runtime_uri().unwrap(),
            "postgresql://alice:p%40ss%3Aword@localhost:5432/app"
        );
    }

    #[test]
    fn sqlite_form_accepts_sqlite_uri_without_password() {
        let form = form(ConnectionKind::Sqlite, "sqlite:///tmp/tablex.db");

        assert_eq!(form.persisted_uri().unwrap(), "sqlite:///tmp/tablex.db");
        assert_eq!(form.runtime_uri().unwrap(), "sqlite:///tmp/tablex.db");
    }

    #[test]
    fn duckdb_form_builds_its_uri_from_a_file_a_memory_database_and_the_read_only_choice() {
        let mut form = ConnectionFormState::new(ConnectionKind::Duckdb);
        form.name = "Analytics".into();
        form.file_path = "/tmp/my data/a#b.duckdb".into();
        assert_eq!(form.persisted_uri().unwrap(), "duckdb:///tmp/my data/a#b.duckdb");
        assert_eq!(form.runtime_uri().unwrap(), "duckdb:///tmp/my data/a#b.duckdb");
        form.read_only = true;
        assert_eq!(form.persisted_uri().unwrap(), "duckdb:///tmp/my data/a#b.duckdb?mode=ro");
        // A database in memory is never read-only (it would be empty for good), and has no file.
        form.file_path = ":memory:".into();
        assert_eq!(form.persisted_uri().unwrap(), "duckdb://:memory:");
        form.validate().unwrap();
        // No password is asked for, saved or required to recover.
        assert!(form.validate_recovery().is_ok());
        let record = form.to_record_saving(1.0, None, true).unwrap();
        assert_eq!((record.db_type.as_str(), record.uri.as_str(), record.save_password), ("duckdb", "duckdb://:memory:", false));
    }

    #[test]
    fn duckdb_uri_fills_the_file_and_the_read_only_fields_back() {
        let mut form = form(ConnectionKind::Duckdb, "DUCKDB:///data/sales.duckdb?mode=ro");
        form.parse_uri_fields();
        assert_eq!((form.file_path.as_str(), form.read_only, form.use_uri), ("/data/sales.duckdb", true, false));
        assert_eq!(form.persisted_uri().unwrap(), "duckdb:///data/sales.duckdb?mode=ro");
        let mut plain = super::ConnectionFormState { uri: "duckdb:///data/other.ddb".into(), kind: ConnectionKind::Duckdb, ..super::ConnectionFormState::default() };
        plain.parse_uri_fields();
        assert_eq!((plain.file_path.as_str(), plain.read_only), ("/data/other.ddb", false));
        // A SQLite path is a path: `?mode=ro` is not DuckDB's option there.
        let mut sqlite = form_of_sqlite_with_query();
        sqlite.parse_uri_fields();
        assert_eq!((sqlite.file_path.as_str(), sqlite.read_only), ("/data/x.db?mode=ro", false));
        assert!(ConnectionFormState::new(ConnectionKind::Postgres).validate().is_err());
    }

    fn form_of_sqlite_with_query() -> ConnectionFormState {
        ConnectionFormState { uri: "sqlite:///data/x.db?mode=ro".into(), kind: ConnectionKind::Sqlite, ..ConnectionFormState::default() }
    }

    #[test]
    fn sqlite_uri_scheme_is_parsed_case_insensitively() {
        let mut form = form(ConnectionKind::Sqlite, "SQLITE:///tmp/tablex.db");

        form.parse_uri_fields();

        assert_eq!(form.file_path, "/tmp/tablex.db");
        assert!(!form.use_uri);
    }

    #[test]
    fn sqlite_url_mode_normalizes_the_scheme_for_runtime() {
        let form = form(ConnectionKind::Sqlite, "SQLITE:///tmp/tablex.db");

        assert_eq!(form.runtime_uri().unwrap(), "sqlite:///tmp/tablex.db");
    }

    #[test]
    fn sqlite_fields_fallback_normalizes_an_uppercase_uri_scheme() {
        let form = ConnectionFormState {
            name: "SQLite fallback".to_string(),
            kind: ConnectionKind::Sqlite,
            uri: "SQLITE:///tmp/tablex.db".to_string(),
            use_uri: false,
            ..Default::default()
        };

        assert_eq!(form.runtime_uri().unwrap(), "sqlite:///tmp/tablex.db");
    }

    #[test]
    fn mongodb_url_mode_normalizes_an_uppercase_uri_scheme() {
        let form = ConnectionFormState {
            name: "Mongo uppercase".to_string(),
            kind: ConnectionKind::Mongodb,
            uri: "MONGODB://mongo.example.test/app".to_string(),
            use_uri: true,
            ..Default::default()
        };

        assert_eq!(
            form.runtime_uri().unwrap(),
            "mongodb://mongo.example.test/app"
        );
    }

    #[test]
    fn url_mode_password_is_available_for_record_persistence() {
        let mut form = ConnectionFormState {
            name: "Mongo cluster".to_string(),
            kind: ConnectionKind::Mongodb,
            uri: "mongodb+srv://alice:p%40ss%3Aword@cluster.example.com/app".to_string(),
            save_password: true,
            use_uri: true,
            ..Default::default()
        };

        let record = form.to_record(42.0, None).unwrap();

        assert_eq!(form.password, "p@ss:word");
        assert!(record.save_password);
        assert_eq!(record.uri, "mongodb+srv://alice@cluster.example.com/app");
    }

    #[test]
    fn fields_mode_uri_fallback_persists_embedded_password() {
        let mut form = ConnectionFormState {
            name: "Postgres fallback".to_string(),
            kind: ConnectionKind::Postgres,
            uri: "postgresql://alice:p%40ss%3Aword@localhost/app".to_string(),
            use_uri: false,
            save_password: true,
            ..Default::default()
        };

        let record = form.to_record(42.0, None).unwrap();

        assert_eq!(form.password, "p@ss:word");
        assert!(record.save_password);
        assert_eq!(record.uri, "postgresql://alice@localhost/app");
    }

    #[test]
    fn recovery_validation_accepts_password_embedded_in_uri() {
        let form = ConnectionFormState {
            name: "Postgres recovery".to_string(),
            kind: ConnectionKind::Postgres,
            uri: "postgresql://alice:p%40ss@localhost/app".to_string(),
            use_uri: true,
            ..Default::default()
        };

        assert!(form.validate_recovery().is_ok());
    }

    #[test]
    fn mongodb_auth_source_is_encoded_when_fields_build_a_uri() {
        let mut form = ConnectionFormState::new(ConnectionKind::Mongodb);
        form.name = "Mongo auth source".to_string();
        form.host = "mongo.example.test".to_string();
        form.auth_database = "admin&ops".to_string();

        assert_eq!(
            form.persisted_uri().unwrap(),
            "mongodb://mongo.example.test?authSource=admin%26ops"
        );
    }

    #[test]
    fn mongodb_auth_source_round_trips_reserved_characters() {
        let mut form = ConnectionFormState {
            name: "Mongo auth source".to_string(),
            kind: ConnectionKind::Mongodb,
            uri: "mongodb://alice@mongo.example.test/app?authSource=admin%26ops%2B%3D".to_string(),
            use_uri: true,
            ..Default::default()
        };

        form.parse_uri_fields();

        assert_eq!(form.auth_database, "admin&ops+=");
        assert_eq!(
            form.persisted_uri().unwrap(),
            "mongodb://alice@mongo.example.test/app?authSource=admin%26ops%2B%3D"
        );
    }

    #[test]
    fn form_rejects_wrong_scheme_and_names_a_connection_saved_without_a_name() {
        let mut form = form(ConnectionKind::Sqlite, "postgresql://localhost/app");
        assert!(form.validate().is_err());

        form.kind = ConnectionKind::Postgres;
        form.uri = "postgresql://localhost/app".to_string();
        form.name = "  ".into();
        assert_eq!(form.validate(), Ok(()));
        let record = form.to_record(1.0, None).unwrap();
        let (base, suffix) = record.name.rsplit_once('-').unwrap();
        assert_eq!(base, "app-localhost");
        assert_eq!(suffix.len(), 4);
        assert_eq!(form.name, record.name, "the form shows the name it was saved under");
        // A name typed in is kept as it is.
        form.name = " Orders ".into();
        assert_eq!(form.to_record(1.0, None).unwrap().name, "Orders");
    }

    #[test]
    fn a_generated_name_reads_the_database_and_a_short_host() {
        let named = |kind, uri: &str| {
            let mut form = form(kind, uri);
            form.name.clear();
            form.generated_name("k3f9")
        };
        assert_eq!(named(ConnectionKind::Postgres, "postgresql://u@10.0.12.5:5432/shop"), "shop-12.5-k3f9");
        assert_eq!(named(ConnectionKind::Mysql, "mysql://u@db1.example.com/orders"), "orders-db1-k3f9");
        assert_eq!(named(ConnectionKind::Mongodb, "mongodb://u@mongo.example.test"), "mongo-k3f9");
        assert_eq!(named(ConnectionKind::Redis, "redis://cache.example.test:6379/3"), "cache-k3f9");
        assert_eq!(named(ConnectionKind::Sqlite, "sqlite:///data/sales.db"), "sales-k3f9");
        assert_eq!(named(ConnectionKind::Postgres, "postgresql://[::1]/app"), "app-::1-k3f9");
        let mut fields = form(ConnectionKind::Postgres, "");
        fields.use_uri = false;
        fields.host = "192.168.1.20".into();
        fields.database = "billing".into();
        assert_eq!(fields.generated_name("k3f9"), "billing-1.20-k3f9");
        // A port typed with the host is not part of the name, and an IPv6 address stays whole.
        fields.host = "10.0.0.5:5432".into();
        assert_eq!(fields.generated_name("k3f9"), "billing-0.5-k3f9");
        fields.host = "db1.example.com:5432".into();
        assert_eq!(fields.generated_name("k3f9"), "billing-db1-k3f9");
        fields.host = "[::1]:5432".into();
        assert_eq!(fields.generated_name("k3f9"), "billing-::1-k3f9");
        fields.host = "::1".into();
        assert_eq!(fields.generated_name("k3f9"), "billing-::1-k3f9");
        // An in-memory database has no colons left in its name.
        assert_eq!(named(ConnectionKind::Sqlite, "sqlite://:memory:"), "memory-k3f9");
        // A seed list and a `+srv` URI name themselves from the URI, not from a stale host field.
        let mut seeds = form(ConnectionKind::Mongodb, "mongodb://u@alpha.example.test:27017,beta.example.test:27017/orders?replicaSet=rs0");
        seeds.name.clear();
        seeds.host = "stale.example.test".into();
        seeds.database = "stale".into();
        assert_eq!(seeds.generated_name("k3f9"), "orders-alpha-k3f9");
        seeds.uri = "mongodb+srv://cluster0.example.test/sales".into();
        assert_eq!(seeds.generated_name("k3f9"), "sales-cluster0-k3f9");
        seeds.uri = "mongodb+srv://u:p@cluster0.example.test/?retryWrites=true".into();
        assert_eq!(seeds.generated_name("k3f9"), "cluster0-k3f9");
    }

    #[test]
    fn record_uses_swift_compatible_uppercase_uuid_and_no_password() {
        let mut form = form(ConnectionKind::Postgres, "postgresql://localhost/app");
        form.id = Some(Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap());
        let record = form.to_record(42.0, None).unwrap();

        assert_eq!(record.id, "11111111-1111-1111-1111-111111111111");
        assert!(!record.uri.contains("p@ss"));
        assert_eq!(record.created_at, 42.0);
    }

    #[test]
    fn passwordless_new_record_does_not_claim_a_keychain_secret() {
        let mut form = form(ConnectionKind::Postgres, "postgresql://localhost/app");
        form.password.clear();

        let record = form.to_record(42.0, None).unwrap();

        assert!(!record.save_password);
    }

    #[test]
    fn new_record_assigns_generated_uuid_back_to_form() {
        let mut form = form(ConnectionKind::Postgres, "postgresql://localhost/app");
        assert!(form.id.is_none());
        let record = form.to_record(42.0, None).unwrap();

        assert_eq!(
            form.id.map(|id| id.to_string()),
            Some(record.id.to_lowercase())
        );
    }

    #[test]
    fn recovery_validation_requires_a_new_password() {
        let mut form = form(ConnectionKind::Postgres, "postgresql://localhost/app");
        form.password.clear();

        assert_eq!(
            form.validate_recovery().unwrap_err(),
            "Connection password is required"
        );
    }

    #[test]
    fn redis_form_builds_redis_and_rediss_uris_with_acl_user_and_db_index() {
        let mut form = ConnectionFormState::new(ConnectionKind::Redis);
        form.name = "cache".into();
        form.host = "cache.example.com".into();
        form.port = "6380".into();
        form.username = "app".into();
        form.password = "s3cret".into();
        form.database = "3".into();
        assert_eq!(
            form.generated_uri().unwrap(),
            "redis://app:s3cret@cache.example.com:6380/3"
        );
        // The persisted URI never carries the password.
        assert_eq!(form.persisted_uri().unwrap(), "redis://app@cache.example.com:6380/3");
        form.secure = true;
        assert_eq!(
            form.runtime_uri().unwrap(),
            "rediss://app:s3cret@cache.example.com:6380/3"
        );
        // And the same URI parses back into the fields, TLS included.
        let mut parsed = ConnectionFormState::new(ConnectionKind::Redis);
        parsed.uri = "rediss://app@cache.example.com:6380/3".into();
        parsed.parse_uri_fields();
        assert!(parsed.secure && !parsed.use_uri);
        assert_eq!(
            (parsed.host.as_str(), parsed.port.as_str(), parsed.username.as_str(), parsed.database.as_str()),
            ("cache.example.com", "6380", "app", "3")
        );
        parsed.secure = false;
        assert_eq!(parsed.generated_uri().unwrap(), "redis://app@cache.example.com:6380/3");
        // A password-only (no ACL user) server.
        let mut legacy = ConnectionFormState::new(ConnectionKind::Redis);
        legacy.name = "legacy".into();
        legacy.host = "localhost".into();
        legacy.password = "pw".into();
        assert_eq!(legacy.runtime_uri().unwrap(), "redis://:pw@localhost");
        assert!(legacy.validate().is_ok());
    }

    #[test]
    fn connect_timeout_round_trips_through_url_params() {
        let mut form = form(ConnectionKind::Postgres, "postgresql://u@h:5432/db?sslmode=prefer&connect_timeout=7");
        form.parse_uri_fields();
        assert_eq!(form.connect_timeout, "7");
        // `sslmode` is the TLS tab's, not free text.
        assert_eq!(form.uri_options, "");
        assert_eq!(form.tls.mode, TlsMode::Prefer);
        form.connect_timeout = "12".into();
        let uri = form.generated_uri().unwrap();
        assert!(uri.contains("sslmode=prefer") && uri.contains("connect_timeout=12"), "{uri}");
        form.connect_timeout.clear();
        assert!(!form.generated_uri().unwrap().contains("connect_timeout"));
        let mut mongo = form_for_mongo();
        mongo.parse_uri_fields();
        assert_eq!(mongo.connect_timeout, "3");
        assert!(mongo.generated_uri().unwrap().contains("connectTimeoutMS=3000"));
    }

    fn form_for_mongo() -> ConnectionFormState {
        form(ConnectionKind::Mongodb, "mongodb://h:27017/db?connectTimeoutMS=3000")
    }

    #[test]
    fn color_is_written_only_when_chosen() {
        let mut chosen = form(ConnectionKind::Postgres, "postgresql://u@h/db");
        chosen.name = "x".into();
        chosen.color_hex = Some("#ef4444".into());
        assert_eq!(chosen.to_record(1.0, None).unwrap().color_hex, "#ef4444");
        chosen.color_hex = Some(String::new());
        assert_eq!(chosen.to_record(1.0, None).unwrap().color_hex, "", "none swatch");
        chosen.color_hex = None;
        assert_eq!(chosen.to_record(1.0, None).unwrap().color_hex, "#34C759");
    }

    #[test]
    fn postgres_fields_build_a_connection_uri() {
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.name = "Local database".to_string();
        form.host = "db.example.test".to_string();
        form.port = "5433".to_string();
        form.username = "alice".to_string();
        form.database = "app".to_string();
        form.uri_options = "sslmode=disable".to_string();

        assert_eq!(
            form.persisted_uri().unwrap(),
            "postgresql://alice@db.example.test:5433/app?sslmode=disable"
        );
    }

    #[test]
    fn postgres_without_a_database_connects_to_the_postgres_maintenance_db() {
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.name = "No database".to_string();
        form.host = "10.0.0.5".to_string();
        form.port = "5000".to_string();
        form.username = "app-read-only-user".to_string();

        // Stored URI keeps the database optional; only the runtime URI defaults it.
        assert_eq!(
            form.persisted_uri().unwrap(),
            "postgresql://app-read-only-user@10.0.0.5:5000?sslmode=require",
            "a new connection to a remote host requires TLS"
        );
        form.password = "s3cret".to_string();
        assert_eq!(
            form.runtime_uri().unwrap(),
            "postgresql://app-read-only-user:s3cret@10.0.0.5:5000/postgres?sslmode=require"
        );
        assert_eq!(
            connections::with_default_postgres_database(
                "postgresql://u@h:5432/app".to_string()
            ),
            "postgresql://u@h:5432/app"
        );
        assert_eq!(
            connections::with_default_postgres_database(
                "postgres://u@h:5432?dbname=app".to_string()
            ),
            "postgres://u@h:5432?dbname=app"
        );
        assert_eq!(
            connections::with_default_postgres_database("mongodb://h/".to_string()),
            "mongodb://h/"
        );
    }

    #[test]
    fn uri_fields_decode_credentials_and_database_path() {
        let mut form = ConnectionFormState {
            name: "Encoded database".to_string(),
            kind: ConnectionKind::Postgres,
            uri: "postgresql://alice%40example:p%40ss%3Aword@localhost/app%20db".to_string(),
            ..Default::default()
        };

        form.parse_uri_fields();

        assert_eq!(form.username, "alice@example");
        assert_eq!(form.password, "p@ss:word");
        assert_eq!(form.database, "app db");
        assert_eq!(
            form.persisted_uri().unwrap(),
            "postgresql://alice%40example@localhost/app%20db"
        );
    }

    #[test]
    fn editing_a_uri_without_an_explicit_port_keeps_it_unchanged() {
        let saved = SavedConnection {
            id: Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap(),
            name: "Local database".to_string(),
            uri: "postgresql://alice@localhost/app".to_string(),
            kind: ConnectionKind::Postgres,
            save_password: true,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        };

        let form = ConnectionFormState::from_saved(&saved);

        assert!(form.port.is_empty());
        assert_eq!(form.persisted_uri().unwrap(), saved.uri);
    }

    /// The password field can be empty when a connection is saved (the saved password could not be read, or is still being read).
    /// The password then stays, however the address orders its options: a record that lost its flag has its secret deleted.
    #[test]
    fn saving_an_edit_without_its_password_read_keeps_the_saved_one_for_every_kind() {
        let cases = [
            (ConnectionKind::Postgres, "postgresql://a@h:5432/shop?sslmode=require&application_name=x"),
            (ConnectionKind::Mysql, "mysql://a@h:3306/shop?ssl-mode=REQUIRED&ssl-ca=%2Fca.pem"),
            (ConnectionKind::Mariadb, "mariadb://a@h:3306/shop?ssl-ca=%2Fca.pem&ssl-mode=REQUIRED"),
            (ConnectionKind::Mongodb, "mongodb://a@h:27017/shop?tls=true&authSource=admin"),
            (ConnectionKind::Redis, "redis://a@h:6379/0"),
            (ConnectionKind::Clickhouse, "clickhouse://a@h:8443/db?ca_cert=%2Fca.pem&secure=true"),
            (ConnectionKind::Mssql, "mssql://a@h:1433/shop?trust_cert=true&encrypt=true"),
            (ConnectionKind::Oracle, "oracle://a@h:2484/svc?tls=true&connect_timeout=5"),
            (ConnectionKind::Db2, "db2://a@h:50443/SAMPLE?security=encrypted&tls=true&ca_cert=%2Fca.pem"),
            (ConnectionKind::Firebird, "firebird://A@h:3050/employee?wire_crypt=required&charset=UTF8"),
            (ConnectionKind::Trino, "trino://a@h:8443/hive?ca_cert=%2Fca.pem&secure=true"),
            (ConnectionKind::Cassandra, "cassandra://a@h1:9042,h2:9042/shop?tls=true&consistency=one&datacenter=dc1"),
            (ConnectionKind::Elasticsearch, "elasticsearch://a@h:9200?tls_verify=false&secure=true"),
            (ConnectionKind::Elasticsearch, "elasticsearch://h:9200?tls_verify=false&secure=true&api_key="),
            (ConnectionKind::Elasticsearch, "opensearch://a@h:9200?tls_verify=false&secure=true"),
            (ConnectionKind::Kafka, "kafka://a@b1:9092,b2:9093?tls=true&sasl=SCRAM-SHA-512"),
            (ConnectionKind::Nats, "nats://a@h:4222?tls=true&auth=password&servers=h2:4222"),
            (ConnectionKind::Nats, "nats://h:4222?tls=true&auth=token"),
            (ConnectionKind::Nats, "nats://h:4222?tls=true&auth=nkey"),
        ];
        // The form checks that a certificate file is there.
        let ca = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let ca: String = url::form_urlencoded::byte_serialize(ca.to_string_lossy().as_bytes()).collect();
        let mut lost = Vec::new();
        for (kind, uri) in cases {
            let uri = uri.replace("%2Fca.pem", &ca);
            let id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
            let original = SavedConnectionRecord {
                id: id.to_string(),
                name: "Saved".into(),
                uri: uri.clone(),
                db_type: kind.driver_id().into(),
                color_hex: "#34C759".into(),
                save_password: true,
                save_proxy_password: false,
                network_settings_json: "{}".into(),
                is_pinned: false,
                last_connected: None,
                created_at: 1.0,
                updated_at: 1.0,
                connection_type: String::new(),
                overrides_json: String::new(),
            };
            let mut form = ConnectionFormState::from_saved(&SavedConnection::from_record(&original));
            form.name = "Renamed".into();
            match form.to_record_saving(2.0, Some(&original), true) {
                Ok(record) if record.save_password => {}
                Ok(record) => lost.push(format!("{uri} was saved as {}", record.uri)),
                Err(error) => lost.push(format!("{uri}: {error}")),
            }
            // Another server, port or user does not get it.
            for (from, to) in [("@h", "@evil"), ("//h", "//evil"), ("@b1", "@evil"), (":", ":1"), ("a@", "b@"), ("A@", "B@")] {
                let at = if from == ":" { uri.rfind(':').filter(|at| *at > 12) } else { uri.find(from) };
                let Some(at) = at else { continue };
                let moved = format!("{}{to}{}", &uri[..at], &uri[at + from.len()..]);
                assert!(!ConnectionFormState::is_saved_address(kind, &uri, &moved), "{uri} and {moved}");
            }
        }
        assert!(lost.is_empty(), "{lost:#?}");
    }

    #[test]
    fn editing_postgres_scheme_alias_reuses_saved_password() {
        let saved = SavedConnection {
            id: Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap(),
            name: "Local database".to_string(),
            uri: "postgres://alice@localhost/app".to_string(),
            kind: ConnectionKind::Postgres,
            save_password: true,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        };
        let mut form = ConnectionFormState::from_saved(&saved);
        let original = SavedConnectionRecord {
            id: saved.id.to_string(),
            name: saved.name.clone(),
            uri: saved.uri.clone(),
            db_type: connections::DB_TYPE_POSTGRESQL.to_string(),
            color_hex: "#34C759".to_string(),
            save_password: true,
            save_proxy_password: false,
            network_settings_json: "{}".to_string(),
            is_pinned: false,
            last_connected: None,
            created_at: 1.0,
            updated_at: 1.0,
            connection_type: String::new(),
            overrides_json: String::new(),
        };

        let record = form.to_record(2.0, Some(&original)).unwrap();

        assert_eq!(record.uri, "postgresql://alice@localhost/app");
        assert!(record.save_password);
    }

    #[test]
    fn mongodb_fields_preserve_auth_source_and_runtime_password() {
        let mut form = ConnectionFormState::new(ConnectionKind::Mongodb);
        form.name = "Local MongoDB".to_string();
        form.host = "mongo.example.test".to_string();
        form.port = "27018".to_string();
        form.username = "alice".to_string();
        form.password = "p@ss:word".to_string();
        form.database = "app".to_string();
        form.auth_database = "admin".to_string();

        assert_eq!(
            form.persisted_uri().unwrap(),
            "mongodb://alice@mongo.example.test:27018/app?authSource=admin"
        );
        assert_eq!(
            form.runtime_uri().unwrap(),
            "mongodb://alice:p%40ss%3Aword@mongo.example.test:27018/app?authSource=admin"
        );
    }

    #[test]
    fn edit_record_preserves_storage_metadata() {
        let mut form = form(ConnectionKind::Postgres, "postgresql://localhost/app");
        form.id = Some(Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap());
        form.name = "Renamed".to_string();
        let original = SavedConnectionRecord {
            id: "11111111-1111-1111-1111-111111111111".to_string(),
            name: "Original".to_string(),
            uri: "postgresql://localhost/old".to_string(),
            db_type: connections::DB_TYPE_POSTGRESQL.to_string(),
            color_hex: "#123456".to_string(),
            save_password: true,
            save_proxy_password: true,
            network_settings_json: "{\"ssh\":{}}".to_string(),
            is_pinned: true,
            last_connected: Some(99.0),
            created_at: 12.0,
            updated_at: 88.0,
            connection_type: String::new(),
            overrides_json: String::new(),
        };

        let record = form.to_record(100.0, Some(&original)).unwrap();

        assert_eq!(record.name, "Renamed");
        assert_eq!(record.color_hex, original.color_hex);
        assert_eq!(record.save_proxy_password, original.save_proxy_password);
        assert_eq!(record.network_settings_json, original.network_settings_json);
        assert_eq!(record.last_connected, original.last_connected);
        assert_eq!(record.created_at, original.created_at);
        assert_eq!(record.updated_at, 100.0);
    }

    #[test]
    fn the_connection_type_and_overrides_are_saved_in_the_record() {
        use crate::settings::connection::{ConnectionProfile, OverrideValue};
        let mut form = form(ConnectionKind::Postgres, "postgresql://localhost/app");
        let record = form.to_record(1.0, None).unwrap();
        assert_eq!((record.connection_type.as_str(), record.overrides_json.as_str()), ("", ""));

        let mut profile = ConnectionProfile { type_id: "production".into(), ..Default::default() };
        profile.overrides.set("query.query_timeout_secs", OverrideValue::Number(30.0));
        form.profile = Some(profile.clone());
        let saved = form.to_record(2.0, Some(&record)).unwrap();
        assert_eq!(saved.connection_type, "production");
        assert_eq!(ConnectionProfile::from_record(&saved), profile, "the record reads back as saved");

        // A form that never looked at the profile keeps what the record has.
        form.profile = None;
        let kept = form.to_record(3.0, Some(&saved)).unwrap();
        assert_eq!(ConnectionProfile::from_record(&kept), profile);
        // "Use global" and "no type" clear them.
        form.profile = Some(ConnectionProfile::default());
        let cleared = form.to_record(4.0, Some(&saved)).unwrap();
        assert_eq!((cleared.connection_type.as_str(), cleared.overrides_json.as_str()), ("", ""));
    }

    #[test]
    fn clickhouse_takes_a_zone_name_as_the_session_time_zone_not_an_offset() {
        use crate::settings::connection::{ConnectionProfile, OverrideValue};
        for (kind, uri, zone, ok) in [
            (ConnectionKind::Clickhouse, "clickhouse://localhost/app", "Asia/Tokyo", true),
            (ConnectionKind::Clickhouse, "clickhouse://localhost/app", "+07:00", false),
            (ConnectionKind::Clickhouse, "clickhouse://localhost/app", "-03:30", false),
            (ConnectionKind::Postgres, "postgresql://localhost/app", "+07:00", true),
            (ConnectionKind::Mysql, "mysql://localhost/app", "-03:30", true),
        ] {
            let mut form = form(kind, uri);
            let mut profile = ConnectionProfile::default();
            profile.overrides.set(engine_connect::profile::SESSION_TIME_ZONE, OverrideValue::Text(zone.into()));
            form.profile = Some(profile);
            assert_eq!(form.validate().is_ok(), ok, "{kind:?} {zone}");
        }
    }

    #[test]
    fn an_invalid_override_blocks_saving() {
        use crate::settings::connection::{ConnectionProfile, OverrideValue};
        let mut form = form(ConnectionKind::Postgres, "postgresql://localhost/app");
        for (id, value) in [
            ("results.page_size", OverrideValue::Number(0.0)),
            ("query.query_timeout_secs", OverrideValue::Number(f64::NAN)),
            ("editor.confirm_dangerous", OverrideValue::Number(1.0)),
        ] {
            let mut profile = ConnectionProfile::default();
            profile.overrides.set(id, value);
            form.profile = Some(profile);
            assert!(form.validate().is_err(), "{id}");
            assert!(form.to_record(1.0, None).is_err(), "{id}");
        }
        let mut profile = ConnectionProfile::default();
        profile.overrides.set("results.page_size", OverrideValue::Number(25.0));
        form.profile = Some(profile);
        assert!(form.validate().is_ok());
    }

    fn clickhouse_form() -> ConnectionFormState {
        ConnectionFormState {
            name: "Analytics".to_string(),
            kind: ConnectionKind::Clickhouse,
            use_uri: false,
            host: "db.example.com".to_string(),
            port: "8123".to_string(),
            username: "al ice".to_string(),
            password: "p@ss:w/rd#".to_string(),
            database: "web".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn clickhouse_fields_build_an_encoded_uri_without_the_password_in_storage() {
        let form = clickhouse_form();

        assert_eq!(
            form.persisted_uri().unwrap(),
            "clickhouse://al%20ice@db.example.com:8123/web"
        );
        assert_eq!(
            form.runtime_uri().unwrap(),
            "clickhouse://al%20ice:p%40ss%3Aw%2Frd%23@db.example.com:8123/web"
        );
    }

    #[test]
    fn clickhouse_secure_ca_cert_and_settings_become_query_pairs() {
        let mut form = clickhouse_form();
        form.port = "8443".to_string();
        form.secure = true;
        form.ca_cert = " /etc/my ca.pem ".to_string();
        form.uri_options = "max_execution_time=30&log_comment=a%20b".to_string();

        let uri = form.persisted_uri().unwrap();
        let url = url::Url::parse(&uri).unwrap();
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("max_execution_time".to_string(), "30".to_string()),
                ("log_comment".to_string(), "a b".to_string()),
                ("secure".to_string(), "true".to_string()),
                ("ca_cert".to_string(), "/etc/my ca.pem".to_string()),
            ]
        );
        assert_eq!(url.port(), Some(8443));
        // Plain HTTP adds neither.
        let mut plain = clickhouse_form();
        plain.uri_options = "async_insert=1".to_string();
        assert!(plain.persisted_uri().unwrap().ends_with("/web?async_insert=1"));
    }

    #[test]
    fn clickhouse_uri_round_trips_through_the_fields() {
        let mut form = clickhouse_form();
        form.port = "8443".to_string();
        form.secure = true;
        form.ca_cert = "~/certs/ca.pem".to_string();
        form.uri_options = "max_execution_time=30".to_string();
        let uri = form.runtime_uri().unwrap();

        let mut parsed = ConnectionFormState::new(ConnectionKind::Clickhouse);
        parsed.uri = uri;
        parsed.parse_uri_fields();

        assert!(!parsed.use_uri);
        assert_eq!(
            (parsed.host.as_str(), parsed.port.as_str(), parsed.username.as_str()),
            ("db.example.com", "8443", "al ice")
        );
        assert_eq!(parsed.password, "p@ss:w/rd#");
        assert_eq!(parsed.database, "web");
        assert!(parsed.secure);
        assert_eq!(parsed.ca_cert, "~/certs/ca.pem");
        assert_eq!(parsed.uri_options, "max_execution_time=30");
    }

    #[test]
    fn clickhouse_accepts_http_urls_and_reads_their_own_default_ports() {
        let mut https = ConnectionFormState::new(ConnectionKind::Clickhouse);
        https.uri = "https://ch.example.com/db".to_string();
        https.parse_uri_fields();
        assert!(https.secure);
        assert_eq!(https.port, "443", "https://host means port 443 to the driver");
        assert!(connections::validate_uri(ConnectionKind::Clickhouse, "https://ch.example.com/db").is_ok());
        assert!(connections::validate_uri(ConnectionKind::Clickhouse, "http://ch.example.com").is_ok());
        assert!(connections::validate_uri(ConnectionKind::Clickhouse, "postgres://h/db").is_err());

        let mut legacy = ConnectionFormState::new(ConnectionKind::Clickhouse);
        legacy.uri = "clickhouse://h/db?ssl=1".to_string();
        legacy.parse_uri_fields();
        assert!(legacy.secure && legacy.port.is_empty() && legacy.uri_options.is_empty());
    }

    #[test]
    fn a_trino_form_writes_its_catalog_and_schema_its_tls_and_session_properties_and_reads_them_back() {
        let mut form = ConnectionFormState::new(ConnectionKind::Trino);
        form.host = "trino.example.com".into();
        form.port = "8443".into();
        form.username = "alice".into();
        form.password = "p@ss".into();
        form.database = "iceberg/sales".into();
        form.uri_options = "query_max_run_time=5m".into();
        form.secure = true;
        form.ca_cert = "~/certs/ca.pem".into();
        let uri = form.runtime_uri().unwrap();
        assert_eq!(uri, "trino://alice:p%40ss@trino.example.com:8443/iceberg/sales?query_max_run_time=5m&secure=true&ca_cert=%7E%2Fcerts%2Fca.pem");
        assert!(connections::validate_uri(ConnectionKind::Trino, &uri).is_ok());
        assert!(form.validate().is_ok());

        let mut parsed = ConnectionFormState::new(ConnectionKind::Trino);
        parsed.uri = uri;
        parsed.parse_uri_fields();
        assert!(!parsed.use_uri && parsed.secure);
        assert_eq!((parsed.host.as_str(), parsed.port.as_str(), parsed.username.as_str(), parsed.database.as_str()), ("trino.example.com", "8443", "alice", "iceberg/sales"));
        assert_eq!((parsed.ca_cert.as_str(), parsed.uri_options.as_str()), ("~/certs/ca.pem", "query_max_run_time=5m"));

        // A password is sent only over TLS: the form refuses one with no Secure, in the fields and in a URL.
        form.secure = false;
        form.ca_cert.clear();
        form.port = "8080".into();
        assert!(form.validate().is_err_and(|error| error.contains("TLS")));
        // (A new connection to a remote host on the TLS port convention is Secure by itself, as ClickHouse's is.)
        form.port = "8443".into();
        assert!(form.validate().is_ok() && form.runtime_uri().unwrap().contains("secure=true"));
        form.port = "8080".into();
        form.password.clear();
        assert!(form.validate().is_ok());
        let mut typed = ConnectionFormState::new(ConnectionKind::Trino);
        typed.use_uri = true;
        typed.uri = "trino://alice:pw@trino.example.com/tpch".into();
        assert!(typed.validate().is_err());
        typed.uri = "trino://alice:pw@trino.example.com/tpch?secure=true".into();
        assert!(typed.validate().is_ok());
        assert!(connections::validate_uri(ConnectionKind::Trino, "clickhouse://h/x").is_err());
        assert_eq!(ConnectionKind::from_persisted("trino"), Some(ConnectionKind::Trino));
        assert!(crate::connection_tls::TlsFamily::of(ConnectionKind::Trino).is_none());
        // Without a user the driver's own (`tablex`) is used: the form leaves it out.
        let mut anonymous = ConnectionFormState::new(ConnectionKind::Trino);
        anonymous.host = "localhost".into();
        assert_eq!(anonymous.runtime_uri().unwrap(), "trino://localhost");
        assert_eq!(anonymous.generated_name("ab12"), "localhost-ab12");
        // A Trino batch is not atomic.
        assert!(!ConnectionKind::Trino.applies_batches_atomically());
    }

    #[test]
    fn a_cassandra_form_writes_its_contact_points_keyspace_and_options_and_reads_them_back() {
        let mut form = ConnectionFormState::new(ConnectionKind::Cassandra);
        form.host = "c1.example.com, c2.example.com:9043 ,[::1]".into();
        form.port = "9142".into();
        form.username = "app user".into();
        form.password = "p@ss:w/rd#".into();
        form.database = "My Space".into();
        form.cassandra_datacenter = "dc1".into();
        form.cassandra_consistency = CassandraConsistency::Quorum;
        form.cassandra_request_timeout = "20".into();
        form.connect_timeout = "5".into();
        form.secure = true;
        form.cassandra_verify = CassandraVerify::Ca;
        form.ca_cert = "/etc/ca bundle.pem".into();
        form.uri_options = "page_size=500".into();
        let uri = form.runtime_uri().unwrap();
        assert_eq!(
            uri,
            "cassandra://app%20user:p%40ss%3Aw%2Frd%23@c1.example.com:9142,c2.example.com:9043,[::1]:9142/My%20Space\
             ?datacenter=dc1&consistency=quorum&request_timeout=20&connect_timeout=5&tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fca%20bundle.pem&page_size=500"
        );
        assert!(connections::validate_uri(ConnectionKind::Cassandra, &uri).is_ok());
        assert!(form.validate().is_ok());
        // The password stays out of what is saved, and the contact points with their ports go through it untouched.
        let saved = form.persisted_uri().unwrap();
        assert!(!saved.contains("p%40ss") && saved.starts_with("cassandra://app%20user@c1.example.com:9142,"), "{saved}");
        assert_eq!(form.password_from_uri().as_deref(), Some("p@ss:w/rd#"));

        // Contact points that name different ports have no field for them: the URL stays as it is.
        let mut mixed = ConnectionFormState::new(ConnectionKind::Cassandra);
        mixed.uri = uri.clone();
        mixed.use_uri = true;
        mixed.parse_uri_fields();
        assert!(mixed.use_uri && mixed.host.is_empty());

        // The same contact points on one port fill the fields.
        let mut same = ConnectionFormState::new(ConnectionKind::Cassandra);
        same.uri = "cassandra://app%20user:p%40ss@c1.example.com:9142,c2.example.com:9142/My%20Space?datacenter=dc1&consistency=QUORUM&request_timeout=20&connect_timeout=5&tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fca.pem&page_size=500&discovery=false".into();
        same.parse_uri_fields();
        assert!(!same.use_uri);
        assert_eq!((same.host.as_str(), same.port.as_str(), same.username.as_str(), same.password.as_str()), ("c1.example.com,c2.example.com", "9142", "app user", "p@ss"));
        assert_eq!((same.database.as_str(), same.cassandra_datacenter.as_str(), same.cassandra_consistency), ("My Space", "dc1", CassandraConsistency::Quorum));
        assert_eq!((same.cassandra_request_timeout.as_str(), same.connect_timeout.as_str(), same.secure, same.cassandra_verify, same.ca_cert.as_str()), ("20", "5", true, CassandraVerify::Ca, "/etc/ca.pem"));
        // What has no field stays in the free options, and the URL is written again the same.
        assert_eq!(same.uri_options, "page_size=500&discovery=false");
        assert_eq!(same.generated_uri().unwrap(), "cassandra://app%20user:p%40ss@c1.example.com:9142,c2.example.com:9142/My%20Space?datacenter=dc1&consistency=quorum&request_timeout=20&connect_timeout=5&tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fca.pem&page_size=500&discovery=false");

        // The driver's defaults write nothing: a bare host, no port, no options.
        let mut plain = ConnectionFormState::new(ConnectionKind::Cassandra);
        plain.host = "cass.example.com".into();
        assert_eq!(plain.runtime_uri().unwrap(), "cassandra://cass.example.com");
        let mut one = ConnectionFormState::new(ConnectionKind::Cassandra);
        one.uri = "cassandra://127.0.0.1:19042".into();
        one.parse_uri_fields();
        assert_eq!((one.host.as_str(), one.port.as_str(), one.username.as_str(), one.database.as_str()), ("127.0.0.1", "19042", "", ""));
        assert_eq!(ConnectionKind::from_persisted("cassandra"), Some(ConnectionKind::Cassandra));
        assert!(!ConnectionKind::Cassandra.applies_batches_atomically());
        assert!(crate::connection_tls::TlsFamily::of(ConnectionKind::Cassandra).is_none());
        let mut named = ConnectionFormState::new(ConnectionKind::Cassandra);
        named.host = "10.0.12.5,10.0.12.6".into();
        named.database = "shop".into();
        assert_eq!(named.generated_name("k3f9"), "shop-12.5-k3f9");
    }

    #[test]
    fn a_cassandra_form_refuses_a_bad_contact_point_a_lone_password_a_ca_file_without_tls_and_a_timeout_out_of_range() {
        let mut form = ConnectionFormState::new(ConnectionKind::Cassandra);
        form.host = "c1.example.com".into();
        assert!(form.validate().is_ok());
        let refused = |change: &dyn Fn(&mut ConnectionFormState)| {
            let mut bad = form.clone();
            change(&mut bad);
            bad.validate().unwrap_err()
        };
        assert!(refused(&|bad| bad.host = "c1.example.com,c2:notaport".into()).contains("c2:notaport"));
        assert!(refused(&|bad| bad.host = "c1.example.com:0".into()).contains("c1.example.com:0"));
        assert!(!refused(&|bad| bad.port = "70000".into()).is_empty());
        assert!(refused(&|bad| bad.password = "x".into()).contains("user"));
        assert!(refused(&|bad| bad.ca_cert = "/etc/ca.pem".into()).contains("TLS"));
        assert!(refused(&|bad| bad.cassandra_request_timeout = "0".into()).contains("1 to 3600"));
        assert!(refused(&|bad| bad.cassandra_request_timeout = "x".into()).contains("1 to 3600"));
        // A single contact point goes through an SSH tunnel; a list does not, and TLS with the name check does not either.
        let tunnel = crate::ssh_tunnel::SshSettings { enabled: true, host: "bastion.example.com".into(), user: "me".into(), ..Default::default() };
        let mut tunnelled = form.clone();
        tunnelled.ssh = Some(tunnel.clone());
        assert!(tunnelled.validate().is_ok(), "{:?}", tunnelled.validate());
        tunnelled.host = "c1.example.com,c2.example.com".into();
        assert!(tunnelled.validate().is_err());
        tunnelled.host = "c1.example.com".into();
        tunnelled.secure = true;
        assert!(tunnelled.validate().is_err());
        tunnelled.cassandra_verify = CassandraVerify::Ca;
        assert!(tunnelled.validate().is_ok(), "{:?}", tunnelled.validate());
    }

    #[test]
    fn a_trino_password_and_an_ssh_tunnel_are_refused_in_the_form_with_their_own_message() {
        let tunnel = || SshSettings { enabled: true, host: "bastion.example.com".into(), user: "ops".into(), ..SshSettings::default() };
        let mut form = ConnectionFormState::new(ConnectionKind::Trino);
        form.host = "trino.internal.example.com".into();
        form.username = "alice".into();
        form.password = "pw".into();
        form.ssh = Some(tunnel());
        let message = form.validate().unwrap_err();
        assert_eq!(message, t!("connection_form.trino_password_through_tunnel"));
        assert!(message.contains("tunnel") && !message.contains("secure=true"), "{message}");
        // With TLS on it is the same reason (the tunnel refuses it); without a password the tunnel is fine.
        form.secure = true;
        assert_eq!(form.validate().unwrap_err(), message);
        form.secure = false;
        form.password.clear();
        assert_eq!(form.validate(), Ok(()));
        // A tunnel that is off asks for TLS, as before.
        form.password = "pw".into();
        form.ssh = Some(SshSettings::default());
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.trino_password_needs_tls"));
        // A password typed into the URL counts too.
        let mut typed = ConnectionFormState::new(ConnectionKind::Trino);
        typed.use_uri = true;
        typed.uri = "trino://alice:pw@trino.internal.example.com/tpch".into();
        typed.ssh = Some(tunnel());
        assert_eq!(typed.validate().unwrap_err(), message);
        let texts: Vec<_> = ["en", "vi", "zh-CN"].map(|locale| rust_i18n::t!("connection_form.trino_password_through_tunnel", locale = locale).into_owned()).into();
        assert!(texts.iter().all(|text| text.contains("Trino")) && texts[0] != texts[1] && texts[0] != texts[2], "{texts:?}");
    }

    #[test]
    fn the_trino_secure_toggle_moves_only_a_default_or_blank_port() {
        let port = ConnectionFormState::trino_port_for_secure;
        assert_eq!(port("8080", true), Some("8443"));
        assert_eq!(port("8443", false), Some("8080"));
        assert_eq!(port("", true), Some("8443"));
        assert_eq!(port("9090", true), None);
    }

    #[test]
    fn the_secure_toggle_moves_only_a_default_or_blank_port() {
        let port = ConnectionFormState::clickhouse_port_for_secure;
        assert_eq!(port("8123", true), Some("8443"));
        assert_eq!(port("8443", false), Some("8123"));
        assert_eq!(port("", true), Some("8443"));
        assert_eq!(port(" ", false), Some("8123"));
        assert_eq!(port("9440", true), None);
        assert_eq!(port("9440", false), None);
    }

    #[test]
    fn clickhouse_connection_round_trips_through_storage() {
        let mut form = clickhouse_form();
        form.secure = true;
        let record = form.to_record(10.0, None).unwrap();
        assert_eq!(record.db_type, "clickhouse");
        assert!(!record.uri.contains("p%40ss"), "no password in storage: {}", record.uri);

        let saved = SavedConnection::from_record(&record);
        assert_eq!(saved.kind, ConnectionKind::Clickhouse);
        assert!(!saved.disabled);
        assert_eq!(ConnectionKind::from_persisted("clickhouse"), Some(ConnectionKind::Clickhouse));
        assert_eq!(saved.kind.driver_id(), "clickhouse");
        assert_eq!(saved.kind.expected_scheme(), "clickhouse");
        assert!(saved.kind.is_supported());

        let reopened = ConnectionFormState::from_saved(&saved);
        assert_eq!(reopened.kind, ConnectionKind::Clickhouse);
        assert!(reopened.secure);
        assert_eq!(reopened.host, "db.example.com");
        assert_eq!(reopened.username, "al ice");
        // Re-saving the reopened form keeps the same persisted URI.
        assert_eq!(reopened.persisted_uri().unwrap(), record.uri);
    }

    #[test]
    fn sql_server_form_writes_and_reads_its_uri_with_encrypt_and_trust() {
        use crate::connection_tls::{TlsMode, TlsSettings};
        let mut form = ConnectionFormState::new(ConnectionKind::Mssql);
        form.name = "Sales".into();
        form.host = "db.example.com".into();
        form.port = "1433".into();
        form.username = "sa".into();
        form.password = "p@ss".into();
        form.database = "sales".into();
        form.connect_timeout = "9".into();
        form.tls = TlsSettings { mode: TlsMode::Require, ..TlsSettings::default() };
        let uri = form.persisted_uri().unwrap();
        assert!(uri.starts_with("sqlserver://sa@db.example.com:1433/sales?"), "{uri}");
        assert!(uri.contains("loginTimeout=9") && uri.contains("encrypt=true") && uri.contains("trustServerCertificate=true"), "{uri}");
        assert!(!uri.contains("p%40ss") && !uri.contains("p@ss"), "the password never reaches the stored URI: {uri}");
        assert_eq!(ConnectionKind::from_persisted("mssql"), Some(ConnectionKind::Mssql));
        assert!(connections::validate_uri(ConnectionKind::Mssql, "sqlserver://h/db").is_ok());
        assert!(connections::validate_uri(ConnectionKind::Mssql, "mssql://h/db").is_ok());
        assert!(connections::validate_uri(ConnectionKind::Mssql, "postgres://h/db").is_err());

        let saved = connections::SavedConnection { id: uuid::Uuid::nil(), name: "Sales".into(), uri, kind: ConnectionKind::Mssql, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None };
        let reopened = ConnectionFormState::from_saved(&saved);
        assert_eq!((reopened.host.as_str(), reopened.port.as_str(), reopened.database.as_str()), ("db.example.com", "1433", "sales"));
        assert_eq!((reopened.tls.mode, reopened.connect_timeout.as_str()), (TlsMode::Require, "9"));
        assert_eq!(reopened.uri_options, "");
    }

    /// A Firebird form of `database`, with the options it has fields for.
    fn firebird_form(database: &str) -> ConnectionFormState {
        let mut form = ConnectionFormState::new(ConnectionKind::Firebird);
        form.name = "Ledger".into();
        form.host = "db.example.com".into();
        form.username = "SYSDBA".into();
        form.password = "p@ss".into();
        form.database = database.into();
        form
    }

    fn reopened(uri: &str) -> ConnectionFormState {
        let saved = SavedConnection { id: uuid::Uuid::nil(), name: "n".into(), uri: uri.into(), kind: ConnectionKind::Firebird, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None };
        ConnectionFormState::from_saved(&saved)
    }

    #[test]
    fn firebird_form_writes_and_reads_an_absolute_path_a_windows_path_and_an_alias() {
        // An absolute path keeps its own slash (`//`), a Windows path writes its backslashes `%5C`, an alias is as it is.
        for (database, uri) in [
            ("/var/lib/firebird/data/app.fdb", "firebird://SYSDBA@db.example.com//var/lib/firebird/data/app.fdb"),
            ("C:\\data\\app.fdb", "firebird://SYSDBA@db.example.com/C:%5Cdata%5Capp.fdb"),
            ("C:/data/app.fdb", "firebird://SYSDBA@db.example.com/C:/data/app.fdb"),
            ("employee", "firebird://SYSDBA@db.example.com/employee"),
            ("my db#1", "firebird://SYSDBA@db.example.com/my%20db%231"),
            ("100%", "firebird://SYSDBA@db.example.com/100%25"),
        ] {
            let form = firebird_form(database);
            let written = form.persisted_uri().unwrap();
            assert_eq!(written, uri, "{database}");
            assert!(!written.contains("p@ss") && !written.contains("p%40ss"), "the password never reaches the stored URI: {written}");
            // Reading it back gives the same text, and writing that again the same URI.
            let back = reopened(&written);
            assert_eq!(back.database, database, "{uri}");
            assert_eq!((back.host.as_str(), back.username.as_str()), ("db.example.com", "SYSDBA"));
            assert_eq!(back.persisted_uri().unwrap(), written);
        }
        // The password is the form's (and the URL box's) until the record is made.
        assert_eq!(firebird_form("employee").runtime_uri().unwrap(), "firebird://SYSDBA:p%40ss@db.example.com/employee");
        assert_eq!(firebird_form("/data/a.fdb").runtime_uri().unwrap(), "firebird://SYSDBA:p%40ss@db.example.com//data/a.fdb");
    }

    #[test]
    fn firebird_form_writes_and_reads_its_charset_role_wire_crypt_and_timeout() {
        let mut form = firebird_form("/data/app.fdb");
        form.port = "3051".into();
        form.connect_timeout = "9".into();
        form.firebird_charset = "WIN1252".into();
        form.firebird_role = "REPORT ER".into();
        form.firebird_wire_crypt = FirebirdWireCrypt::Required;
        let uri = form.persisted_uri().unwrap();
        assert_eq!(uri, "firebird://SYSDBA@db.example.com:3051//data/app.fdb?connect_timeout=9&charset=WIN1252&role=REPORT+ER&wire_crypt=required");
        let record = form.to_record(10.0, None).unwrap();
        assert_eq!(record.db_type, "firebird");
        let saved = SavedConnection::from_record(&record);
        assert_eq!((saved.kind, saved.disabled), (ConnectionKind::Firebird, false));
        let back = ConnectionFormState::from_saved(&saved);
        assert_eq!((back.port.as_str(), back.connect_timeout.as_str(), back.firebird_charset.as_str()), ("3051", "9", "WIN1252"));
        assert_eq!((back.firebird_role.as_str(), back.firebird_wire_crypt, back.uri_options.as_str()), ("REPORT ER", FirebirdWireCrypt::Required, ""));
        assert_eq!(back.persisted_uri().unwrap(), uri);
        // The defaults write nothing: UTF8, wire encryption enabled, no role.
        let mut plain = firebird_form("employee");
        plain.firebird_charset = "utf8".into();
        assert_eq!(plain.persisted_uri().unwrap(), "firebird://SYSDBA@db.example.com/employee");
        plain.firebird_wire_crypt = FirebirdWireCrypt::Disabled;
        assert_eq!(plain.persisted_uri().unwrap(), "firebird://SYSDBA@db.example.com/employee?wire_crypt=disabled");
        // A URL typed with the names of the options in another case and with the `_` left out reads the same way.
        let typed = reopened("firebird://SYSDBA@h/employee?CharSet=ISO8859_1&WireCrypt=Disabled&Role=R&extra=1");
        assert_eq!((typed.firebird_charset.as_str(), typed.firebird_wire_crypt, typed.firebird_role.as_str(), typed.uri_options.as_str()), ("ISO8859_1", FirebirdWireCrypt::Disabled, "R", "extra=1"));
        assert_eq!(typed.persisted_uri().unwrap(), "firebird://SYSDBA@h/employee?extra=1&charset=ISO8859_1&role=R&wire_crypt=disabled");
    }

    #[test]
    fn a_firebird_form_names_its_database_and_a_saved_connection_without_a_name_is_named_after_its_file() {
        let mut form = firebird_form("");
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.firebird_database_required"));
        // A URL used as entered is the driver's to read.
        form.use_uri = true;
        form.uri = "firebird://SYSDBA@db.example.com/employee".into();
        assert!(form.validate().is_ok());
        assert!(connections::validate_uri(ConnectionKind::Firebird, "firebird://h/x").is_ok());
        assert!(connections::validate_uri(ConnectionKind::Firebird, "db2://h/x").is_err());
        assert_eq!(firebird_form("/var/lib/firebird/data/ledger.fdb").generated_name("ab12"), "ledger-db-ab12");
        assert_eq!(firebird_form("C:\\data\\sales.fdb").generated_name("ab12"), "sales-db-ab12");
        assert_eq!(firebird_form("employee").generated_name("ab12"), "employee-db-ab12");
        // No TLS tab for it: the options are written as typed.
        assert!(crate::connection_tls::TlsFamily::of(ConnectionKind::Firebird).is_none());
    }

    #[test]
    fn db2_form_writes_and_reads_its_uri_with_tls_security_and_timeout() {
        let mut form = ConnectionFormState::new(ConnectionKind::Db2);
        form.name = "Ledger".into();
        form.host = "db.example.com".into();
        form.port = "50443".into();
        form.username = "db2inst1".into();
        form.password = "p@ss".into();
        form.database = "SAMPLE".into();
        form.connect_timeout = "9".into();
        form.uri_options = "tls=true&ca_cert=%2Fca.pem&server_name=db.internal&security=encrypted&currentSchema=APP".into();
        let uri = form.persisted_uri().unwrap();
        assert_eq!(
            uri,
            "db2://db2inst1@db.example.com:50443/SAMPLE?tls=true&ca_cert=%2Fca.pem&server_name=db.internal&security=encrypted&currentSchema=APP&connect_timeout=9"
        );
        assert!(!uri.contains("p%40ss") && !uri.contains("p@ss"), "the password never reaches the stored URI: {uri}");
        let record = form.to_record(10.0, None).unwrap();
        assert_eq!(record.db_type, "db2");
        let saved = SavedConnection::from_record(&record);
        assert_eq!((saved.kind, saved.disabled), (ConnectionKind::Db2, false));

        // Reading it back: the fields, the timeout out of the options, the rest of the options as they were.
        let reopened = ConnectionFormState::from_saved(&saved);
        assert_eq!(reopened.kind, ConnectionKind::Db2);
        assert_eq!((reopened.host.as_str(), reopened.port.as_str(), reopened.database.as_str()), ("db.example.com", "50443", "SAMPLE"));
        assert_eq!((reopened.username.as_str(), reopened.connect_timeout.as_str()), ("db2inst1", "9"));
        assert_eq!(reopened.uri_options, "tls=true&ca_cert=%2Fca.pem&server_name=db.internal&security=encrypted&currentSchema=APP");
        assert_eq!(reopened.persisted_uri().unwrap(), uri);

        // A pasted URL: the scheme names the kind, the default port is the driver's.
        let mut pasted = ConnectionFormState::new(ConnectionKind::Db2);
        pasted.name = "n".into();
        pasted.uri = "db2://u:pw@h/SAMPLE?security=plain".into();
        pasted.use_uri = true;
        pasted.parse_uri_fields();
        assert_eq!((pasted.host.as_str(), pasted.port.as_str(), pasted.database.as_str(), pasted.uri_options.as_str()), ("h", "", "SAMPLE", "security=plain"));
        assert!(pasted.validate().is_ok(), "{:?}", pasted.validate());
        assert!(connections::validate_uri(ConnectionKind::Db2, "db2://h/SAMPLE").is_ok());
        assert!(connections::validate_uri(ConnectionKind::Db2, "oracle://h/SAMPLE").is_err());
        assert!(crate::connection_tls::TlsFamily::of(ConnectionKind::Db2).is_none(), "the options are written as typed");
    }

    #[test]
    fn a_shared_clickhouse_url_keeps_tls_routing_but_drops_settings() {
        let uri = "clickhouse://alice:secret@h:8443/db?secure=true&ca_cert=%2Fetc%2Fca.pem&log_comment=token";
        assert_eq!(
            connections::public_connection_uri(uri).unwrap(),
            "clickhouse://alice@h:8443/db?secure=true&ca_cert=%2Fetc%2Fca.pem"
        );
        assert!(!ConnectionKind::Clickhouse.applies_batches_atomically());
        assert!(ConnectionKind::Postgres.applies_batches_atomically());
    }

    /// A real file the TLS checks can find; removed with the guard.
    struct TempPem(std::path::PathBuf);

    impl TempPem {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("tablex-tls-{}-{name}", std::process::id()));
            std::fs::write(&path, "-----BEGIN CERTIFICATE-----\n").unwrap();
            Self(path)
        }

        fn path(&self) -> String {
            self.0.display().to_string()
        }
    }

    impl Drop for TempPem {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn encoded(path: &str) -> String {
        percent_encoding::utf8_percent_encode(path, crate::connection_tls::VALUE).to_string()
    }

    #[test]
    fn postgres_tls_round_trips_through_the_saved_uri_and_the_runtime_uri() {
        let (ca, cert, key) = (TempPem::new("pg-ca.pem"), TempPem::new("pg-cert.pem"), TempPem::new("pg-key.pem"));
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.name = "tls".into();
        form.host = "db.example.test".into();
        form.username = "alice".into();
        form.password = "s3cret".into();
        form.tls = TlsSettings {
            mode: TlsMode::VerifyFull,
            ca_file: ca.path(),
            client_cert: cert.path(),
            client_key: key.path(),
            ..Default::default()
        };
        let record = form.to_record(1.0, None).unwrap();
        let query = format!(
            "?sslmode=verify-full&sslrootcert={}&sslcert={}&sslkey={}",
            encoded(&ca.path()),
            encoded(&cert.path()),
            encoded(&key.path())
        );
        assert_eq!(record.uri, format!("postgresql://alice@db.example.test{query}"));
        assert!(!record.uri.contains("s3cret"));
        // The driver gets the same parameters, with the password from the credential store.
        assert_eq!(
            form.runtime_uri().unwrap(),
            format!("postgresql://alice:s3cret@db.example.test/postgres{query}")
        );
        // Editing keeps them: the reopened form shows them and writes the same URI back.
        let reopened = ConnectionFormState::from_saved(&SavedConnection::from_record(&record));
        assert_eq!(reopened.tls, form.tls);
        assert_eq!(reopened.uri_options, "");
        assert_eq!(reopened.persisted_uri().unwrap(), record.uri);
    }

    #[test]
    fn mysql_and_mariadb_tls_use_the_mysql_parameter_names() {
        let (ca, cert, key) = (TempPem::new("my-ca.pem"), TempPem::new("my-cert.pem"), TempPem::new("my-key.pem"));
        for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
            let mut form = ConnectionFormState::new(kind);
            form.name = "tls".into();
            form.host = "db.example.test".into();
            form.tls = TlsSettings {
                mode: TlsMode::VerifyFull,
                ca_file: ca.path(),
                client_cert: cert.path(),
                client_key: key.path(),
                server_name: "db.internal".into(),
            };
            let uri = form.persisted_uri().unwrap();
            let query = uri.split_once('?').unwrap().1;
            assert!(query.starts_with("ssl-mode=VERIFY_IDENTITY&ssl-ca="), "{query}");
            assert!(query.ends_with("&tls-server-name=db.internal"), "{query}");
            let mut reopened = ConnectionFormState::new(kind);
            reopened.uri = uri;
            reopened.parse_uri_fields();
            assert_eq!(reopened.tls, form.tls);
        }
    }

    #[test]
    fn mongodb_tls_writes_tls_and_the_certificate_files() {
        let (ca, pem) = (TempPem::new("mongo-ca.pem"), TempPem::new("mongo-client.pem"));
        let mut form = ConnectionFormState::new(ConnectionKind::Mongodb);
        form.name = "tls".into();
        form.host = "mongo.example.test".into();
        form.tls = TlsSettings {
            mode: TlsMode::Require,
            ca_file: ca.path(),
            client_cert: pem.path(),
            // Ignored: MongoDB takes the key from the certificate file.
            client_key: "/ignored.pem".into(),
            ..Default::default()
        };
        let uri = form.persisted_uri().unwrap();
        assert!(uri.contains("tls=true&tlsAllowInvalidCertificates=true&tlsCAFile="), "{uri}");
        assert!(uri.contains("&tlsCertificateKeyFile="), "{uri}");
        assert!(!uri.contains("ignored"));
        let mut reopened = ConnectionFormState::new(ConnectionKind::Mongodb);
        reopened.uri = uri;
        reopened.parse_uri_fields();
        assert_eq!(reopened.tls.mode, TlsMode::Require);
        assert_eq!((reopened.tls.ca_file, reopened.tls.client_cert), (ca.path(), pem.path()));
    }

    #[test]
    fn a_tls_option_typed_into_the_url_params_is_not_written_twice() {
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.name = "tls".into();
        form.host = "h".into();
        form.uri_options = "sslmode=require&application_name=x".into();
        // The tab is blank: the typed value is used, once.
        assert_eq!(form.persisted_uri().unwrap(), "postgresql://h?application_name=x&sslmode=require");
        // A mode on the tab and none typed: the tab's is written.
        form.uri_options = "application_name=x".into();
        form.tls.mode = TlsMode::Disable;
        assert_eq!(form.persisted_uri().unwrap(), "postgresql://h?application_name=x&sslmode=disable");
        // Both: the typed one is the later edit (the tab held what a saved URL said), so it wins.
        form.uri_options = "sslmode=require&application_name=x".into();
        assert_eq!(form.persisted_uri().unwrap(), "postgresql://h?application_name=x&sslmode=require");
    }

    /// A saved connection of `kind` whose URL says `saved_tls`, reopened (the TLS tab holds what
    /// the URL said), then `typed` goes into the URL params.
    fn reopened_with_typed(kind: ConnectionKind, saved: &str, typed: &str) -> ConnectionFormState {
        let saved = connections::SavedConnection {
            id: uuid::Uuid::nil(),
            name: "Orders".into(),
            uri: saved.into(),
            kind,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        };
        let mut form = ConnectionFormState::from_saved(&saved);
        form.uri_options = typed.into();
        form
    }

    #[test]
    fn a_tls_mode_typed_into_the_url_params_beats_the_one_a_saved_url_put_on_the_tab() {
        // (kind, saved URL, typed params, the tab before, the TLS part of the URL after)
        let cases = [
            (ConnectionKind::Postgres, "postgresql://app_user@db.example.test:5432/app?sslmode=require", "sslmode=disable", TlsMode::Require, "sslmode=disable"),
            (ConnectionKind::Mysql, "mysql://app_user@db.example.test:3306/app?ssl-mode=REQUIRED", "ssl-mode=DISABLED", TlsMode::Require, "ssl-mode=DISABLED"),
            (ConnectionKind::Mariadb, "mariadb://app_user@db.example.test:3306/app?ssl-mode=REQUIRED", "ssl-mode=DISABLED", TlsMode::Require, "ssl-mode=DISABLED"),
            (ConnectionKind::Mongodb, "mongodb://app_user@db.example.test:27017/app?tls=true", "tls=false", TlsMode::VerifyFull, "tls=false"),
            (ConnectionKind::Mssql, "sqlserver://app_user@db.example.test:1433/app?encrypt=true", "encrypt=false", TlsMode::VerifyFull, "encrypt=false"),
        ];
        for (kind, saved, typed, before, after) in cases {
            let mut form = reopened_with_typed(kind, saved, typed);
            assert_eq!(form.tls.mode, before, "{kind:?}: reopening puts the saved mode on the tab");
            form.name = "Orders".into();
            let family = TlsFamily::of(kind).unwrap();
            for uri in [form.persisted_uri().unwrap(), form.runtime_uri().unwrap(), form.fields_uri().unwrap()] {
                let query = uri.split_once('?').map_or("", |(_, query)| query);
                assert_eq!(query, after, "{kind:?}: only the typed mode is in {uri}");
            }
            // The tab is then what the typed text says: moving it over changes nothing in the URL.
            let (typed_tls, rest) = TlsSettings::extract(family, &form.uri_options);
            assert_eq!(rest, "");
            let persisted = form.persisted_uri().unwrap();
            form.tls = typed_tls;
            form.uri_options = rest;
            assert_eq!(form.persisted_uri().unwrap(), persisted, "{kind:?}");
            // Saving and reopening shows the typed mode on the tab.
            let record = form.to_record(1.0, None).unwrap();
            let reopened = ConnectionFormState::from_saved(&connections::SavedConnection::from_record(&record));
            assert_ne!(reopened.tls.mode, before, "{kind:?}");
            assert_eq!(reopened.uri_options, "");
        }
    }

    #[test]
    fn the_remote_default_never_overrides_a_tls_mode_the_user_typed() {
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.name = "Orders".into();
        form.host = "db.example.test".into();
        form.uri_options = "sslmode=disable".into();
        assert_eq!(form.persisted_uri().unwrap(), "postgresql://db.example.test?sslmode=disable");
        form.uri_options.clear();
        assert_eq!(form.persisted_uri().unwrap(), "postgresql://db.example.test?sslmode=require");
    }

    #[test]
    fn clickhouse_secure_typed_into_the_url_params_beats_the_switch_and_is_not_written_twice() {
        let mut form = reopened_with_typed(
            ConnectionKind::Clickhouse,
            "clickhouse://app_user@db.example.test:8443/app?secure=true",
            "secure=false&log_comment=x",
        );
        form.name = "Orders".into();
        assert!(form.secure, "reopening puts the saved switch on the tab");
        assert_eq!(form.persisted_uri().unwrap(), "clickhouse://app_user@db.example.test:8443/app?log_comment=x");
        // The reverse: typed on, switch off.
        form.secure = false;
        form.uri_options = "secure=true&ca_cert=%2Fetc%2Fca.pem".into();
        assert_eq!(form.persisted_uri().unwrap(), "clickhouse://app_user@db.example.test:8443/app?secure=true&ca_cert=%2Fetc%2Fca.pem");
        // The new-connection default for a TLS port does not override a typed choice either.
        let mut fresh = ConnectionFormState::new(ConnectionKind::Clickhouse);
        fresh.name = "Orders".into();
        fresh.host = "db.example.test".into();
        fresh.port = "8443".into();
        fresh.uri_options = "secure=false".into();
        assert!(!fresh.persisted_uri().unwrap().contains("secure"));
    }

    #[test]
    fn a_ca_file_typed_into_the_url_params_beats_the_one_on_the_tab() {
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.tls_secure_default = false;
        form.name = "Orders".into();
        form.host = "db.example.test".into();
        form.tls = TlsSettings { mode: TlsMode::Require, ca_file: "system".into(), ..TlsSettings::default() };
        form.uri_options = "sslmode=verify-full&sslrootcert=system".into();
        assert_eq!(form.persisted_uri().unwrap(), "postgresql://db.example.test?sslmode=verify-full&sslrootcert=system");
    }

    #[test]
    fn invalid_tls_combinations_are_refused_with_the_reason() {
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.name = "tls".into();
        form.host = "h".into();
        form.tls.mode = TlsMode::VerifyCa;
        assert!(form.validate().unwrap_err().contains("verify-ca needs a CA certificate file"));
        assert!(form.to_record(1.0, None).is_err());
        form.tls.mode = TlsMode::VerifyFull;
        form.tls.client_cert = "/c.pem".into();
        assert!(form.validate().unwrap_err().contains("together"));
        form.tls.client_cert.clear();
        form.tls.ca_file = std::env::temp_dir().join("tablex-no-such-ca.pem").display().to_string();
        let error = form.validate().unwrap_err();
        assert!(error.contains("does not exist") && error.contains("CA certificate"), "{error}");
        form.tls.ca_file = "system".into();
        assert!(form.validate().is_ok());
        form.kind = ConnectionKind::Mysql;
        form.tls.mode = TlsMode::VerifyCa;
        form.tls.ca_file.clear();
        assert!(form.validate().unwrap_err().contains("VERIFY_CA needs a CA certificate file"));
    }

    #[test]
    fn a_key_passphrase_never_reaches_the_stored_uri() {
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.name = "tls".into();
        form.host = "h".into();
        form.uri_options = "sslpassword=hunter2".into();
        let error = form.to_record(1.0, None).unwrap_err();
        assert!(error.contains("sslpassword") && !error.contains("hunter2"), "{error}");
        let mut mongo = ConnectionFormState {
            name: "m".into(),
            kind: ConnectionKind::Mongodb,
            uri: "mongodb+srv://u@c.example.com/db?tlsCertificateKeyFilePassword=x".into(),
            use_uri: true,
            ..Default::default()
        };
        assert!(mongo.to_record(1.0, None).is_err());
    }

    #[test]
    fn a_password_query_option_goes_to_the_store_and_not_to_the_saved_uri() {
        let mut form = form(
            ConnectionKind::Postgres,
            "postgres://u@h/db?sslmode=require&password=hunter2",
        );
        form.password.clear();
        form.save_password = true;
        assert_eq!(form.password_from_uri().as_deref(), Some("hunter2"));
        let record = form.to_record_saving(1.0, None, true).unwrap();
        assert_eq!(record.uri, "postgres://u@h/db?sslmode=require");
        assert_eq!(form.password, "hunter2", "the value is what the credential store gets");
        assert!(record.save_password);
        // A saved row that still holds the option keeps connecting, and migrates when it is saved.
        let mut saved = SavedConnection::from_record(&record);
        saved.uri = "postgres://u@h/db?password=hunter2".into();
        let reopened = ConnectionFormState::from_saved(&saved);
        assert_eq!(reopened.password_from_uri().as_deref(), Some("hunter2"));
    }

    #[test]
    fn a_mongodb_password_with_an_unencoded_slash_is_refused_with_a_translated_message() {
        let mut form = form(ConnectionKind::Mongodb, "mongodb://admin:pa/ss@db:27017/app");
        form.use_uri = true;
        let error = form.validate().unwrap_err();
        assert_eq!(error, t!("connection_form.mongo_password_encoding"));
        assert!(!error.contains("pa/ss"));
    }

    #[test]
    fn a_cassandra_password_with_an_unencoded_slash_question_mark_or_hash_is_refused_with_a_translated_message() {
        for password in ["pa/ss", "pa?ss", "pa#ss"] {
            let mut form = form(ConnectionKind::Cassandra, &format!("cassandra://app:{password}@h1:9042/shop"));
            form.use_uri = true;
            let error = form.validate().unwrap_err();
            assert_eq!(error, t!("connection_form.cassandra_password_encoding"), "{password}");
            assert!(!error.contains(password));
            // The same password typed in the field is encoded into the URI, and saved without it.
            let mut fields = ConnectionFormState::new(ConnectionKind::Cassandra);
            fields.name = "c".into();
            fields.host = "h1".into();
            fields.username = "app".into();
            fields.password = password.into();
            assert!(fields.validate().is_ok(), "{password}");
            let runtime = fields.runtime_uri().unwrap();
            assert!(!runtime.contains(password) && runtime.contains("%"), "{runtime}");
            assert_eq!(fields.persisted_uri().unwrap(), "cassandra://app@h1");
        }
    }

    #[test]
    fn clickhouse_and_redis_keep_their_own_tls_switches() {
        for kind in [ConnectionKind::Clickhouse, ConnectionKind::Redis, ConnectionKind::Sqlite] {
            assert_eq!(TlsFamily::of(kind), None);
        }
        let mut form = ConnectionFormState::new(ConnectionKind::Clickhouse);
        form.name = "ch".into();
        form.host = "h".into();
        form.uri_options = "sslmode=require".into();
        // Free text of a kind without a TLS tab is untouched.
        assert_eq!(form.persisted_uri().unwrap(), "clickhouse://h?sslmode=require");
    }

    fn remote(kind: ConnectionKind, host: &str) -> ConnectionFormState {
        let mut form = ConnectionFormState::new(kind);
        form.name = "db".into();
        form.host = host.into();
        form.username = "app".into();
        form.database = "shop".into();
        form
    }

    /// The DynamoDB form: the region, access key, secret and (for temporary keys) session token, or a profile, and an endpoint.
    /// Neither secret stays in the saved address, and what the driver refuses is said before the connection is saved.
    #[test]
    fn a_dynamodb_form_writes_region_keys_profile_and_endpoint_and_keeps_secrets_out() {
        let mut form = ConnectionFormState::new(ConnectionKind::Dynamodb);
        form.name = "shop".into();
        form.host = "EU-West-1".into();
        form.username = "ASIAEXAMPLE".into();
        form.password = "a/b+c?#".into();
        form.aws_temporary = true;
        form.aws_session_token = "to/k+en=".into();
        form.aws_endpoint = "http://localhost:8000".into();
        let uri = form.generated_uri().unwrap();
        assert_eq!(uri, "dynamodb://ASIAEXAMPLE:a%2Fb%2Bc%3F%23@eu-west-1?endpoint=http%3A%2F%2Flocalhost%3A8000&session_token=to%2Fk%2Ben%3D");
        assert_eq!(form.password_from_uri().as_deref(), Some("a/b+c?#"));
        assert_eq!(form.session_token_from_uri().as_deref(), Some("to/k+en="));
        let saved = form.persisted_uri().unwrap();
        assert_eq!(saved, "dynamodb://ASIAEXAMPLE@eu-west-1?endpoint=http%3A%2F%2Flocalhost%3A8000&session_token=");
        let record = form.to_record_saving(1.0, None, true).unwrap();
        assert_eq!((record.db_type.as_str(), record.uri.as_str(), record.save_password), ("dynamodb", saved.as_str(), true));

        // Reopened: the saved address says the keys are temporary, without the token.
        let reopened = ConnectionFormState::from_saved(&SavedConnection::from_record(&record));
        assert_eq!((reopened.host.as_str(), reopened.username.as_str(), reopened.aws_temporary, reopened.aws_session_token.as_str()), ("eu-west-1", "ASIAEXAMPLE", true, ""));
        assert_eq!(reopened.aws_endpoint, "http://localhost:8000");
        assert!(!reopened.use_uri);
        assert_eq!(reopened.persisted_uri().unwrap(), saved);
        assert!(ConnectionFormState::is_saved_address(ConnectionKind::Dynamodb, &saved, &saved));

        // A profile: no key, no secret, whatever was left in the password field, and no region is needed.
        let mut profile = ConnectionFormState::new(ConnectionKind::Dynamodb);
        profile.aws_profile = "work".into();
        profile.password = "left over".into();
        assert_eq!(profile.runtime_uri().unwrap(), "dynamodb://?profile=work");
        assert!(profile.validate_recovery().is_ok(), "there is no secret to enter again");
        let record = profile.to_record_saving(1.0, None, true).unwrap();
        assert_eq!((record.uri.as_str(), record.save_password), ("dynamodb://?profile=work", false));
        assert!(record.name.starts_with("dynamodb-"), "{}", record.name);
        let reopened = ConnectionFormState::from_saved(&SavedConnection::from_record(&record));
        assert_eq!((reopened.aws_profile.as_str(), reopened.host.as_str()), ("work", ""));

        let refused = |change: fn(&mut ConnectionFormState), key: &str| {
            let mut form = ConnectionFormState::new(ConnectionKind::Dynamodb);
            form.host = "eu-west-1".into();
            form.username = "AKID".into();
            change(&mut form);
            assert_eq!(form.validate().unwrap_err(), t!(key), "{key}");
        };
        refused(|bad| bad.aws_profile = "work".into(), "connection_form.dynamodb_profile_or_key");
        refused(|bad| bad.host.clear(), "connection_form.dynamodb_region_needed");
        refused(|bad| bad.host = "eu west".into(), "connection_form.dynamodb_region_invalid");
        refused(|bad| { bad.username.clear(); bad.password = "s".into(); }, "connection_form.dynamodb_secret_needs_key_id");
        refused(|bad| { bad.username.clear(); bad.aws_temporary = true; }, "connection_form.dynamodb_token_needs_key");
        refused(|bad| bad.aws_endpoint = "http://u:p@localhost:8000".into(), "connection_form.dynamodb_endpoint_invalid");
        assert_eq!(ConnectionFormState::new(ConnectionKind::Dynamodb).validate().unwrap_err(), t!("connection_form.uri_required"));

        // A pasted URL fills the fields, temporary keys included.
        let mut pasted = ConnectionFormState::new(ConnectionKind::Dynamodb);
        pasted.uri = "dynamodb://AKID:s%2B1@cn-north-1?session_token=abc&profile=".into();
        pasted.parse_uri_fields();
        assert_eq!((pasted.host.as_str(), pasted.username.as_str(), pasted.password.as_str(), pasted.aws_temporary, pasted.aws_session_token.as_str()), ("cn-north-1", "AKID", "s+1", true, "abc"));
        assert!(crate::connection_tls::TlsFamily::of(ConnectionKind::Dynamodb).is_none());
        assert!(ConnectionKind::Dynamodb.applies_batches_atomically());
    }

    /// The NATS form: the login (none, user and password, token, NKey seed, credentials file) decides what the URL names, the extra servers and
    /// the TLS files are options, and what the driver refuses is said before the connection is saved.
    #[test]
    fn a_nats_form_writes_each_login_its_options_and_says_what_the_driver_refuses() {
        let pairs = |form: &ConnectionFormState| -> Vec<(String, String)> {
            url::Url::parse(&form.generated_uri().unwrap()).unwrap().query_pairs().map(|(key, value)| (key.into_owned(), value.into_owned())).collect()
        };
        let mut form = remote(ConnectionKind::Nats, "nats.example.com");
        form.database.clear();
        // No authentication: the user and the password typed before are not sent.
        form.password = "pw".into();
        let uri = form.runtime_uri().unwrap();
        assert_eq!(uri, "nats://nats.example.com", "{uri}");
        assert!(form.validate().is_ok());
        // A user and a password.
        form.nats_auth = NatsAuth::Password;
        let url = url::Url::parse(&form.runtime_uri().unwrap()).unwrap();
        assert_eq!((url.username(), url.password()), ("app", Some("pw")));
        assert_eq!(pairs(&form), [("auth".to_owned(), "password".to_owned())], "a user alone would be read as a token");
        // Saved without its password, it still reads back as a password login.
        let mut saved = ConnectionFormState::new(ConnectionKind::Nats);
        saved.uri = form.persisted_uri().unwrap();
        saved.parse_uri_fields();
        assert_eq!((saved.nats_auth, saved.username.as_str(), saved.password.as_str()), (NatsAuth::Password, "app", ""));
        // A user that has no password: `auth=password` says so, and it reads back that way.
        form.password.clear();
        let empty = form.persisted_uri().unwrap();
        assert!(empty.contains("auth=password") && form.runtime_uri().unwrap() == empty, "{empty}");
        saved.uri = empty;
        saved.parse_uri_fields();
        assert_eq!((saved.nats_auth, saved.username.as_str(), saved.password.as_str()), (NatsAuth::Password, "app", ""));
        // Without `auth=`: a user and a password are a password login, and neither is no login, as before.
        for (uri, auth) in [("nats://app:pw@nats.example.com", NatsAuth::Password), ("nats://nats.example.com", NatsAuth::None)] {
            let mut old = ConnectionFormState::new(ConnectionKind::Nats);
            old.uri = uri.into();
            old.parse_uri_fields();
            assert_eq!(old.nats_auth, auth, "{uri}");
        }
        // A user alone, with no `auth=`, is a token (and so is one named `auth=token`): it moves to the secret field.
        for uri in ["nats://s3cr3t-t%40ken@nats.example.com", "nats://s3cr3t-t%40ken@nats.example.com?auth=token"] {
            let mut typed = ConnectionFormState::new(ConnectionKind::Nats);
            typed.uri = uri.into();
            typed.parse_uri_fields();
            assert_eq!((typed.nats_auth, typed.username.as_str(), typed.password.as_str()), (NatsAuth::Token, "", "s3cr3t-t@ken"), "{uri}");
            assert!(!typed.persisted_uri().unwrap().contains("s3cr3t"), "{}", typed.persisted_uri().unwrap());
        }
        form.username.clear();
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.nats_password_needs_user"));
        // A token and a seed are the password, with no user; the option names them.
        form.nats_auth = NatsAuth::Token;
        form.password = "tok/en".into();
        form.username = "left over".into();
        let uri = form.runtime_uri().unwrap();
        let url = url::Url::parse(&uri).unwrap();
        assert_eq!((url.username(), url.password()), ("", Some("tok%2Fen")), "{uri}");
        assert!(pairs(&form).contains(&("auth".into(), "token".into())));
        assert!(form.validate().is_ok(), "{:?}", form.validate());
        let mut reopened = ConnectionFormState::new(ConnectionKind::Nats);
        reopened.uri = uri;
        reopened.parse_uri_fields();
        assert_eq!((reopened.nats_auth, reopened.password.as_str(), reopened.username.as_str()), (NatsAuth::Token, "tok/en", ""));
        // Left empty (saved already, or asked for at connect): the connection can be saved.
        form.password.clear();
        assert!(form.validate().is_ok(), "{:?}", form.validate());
        form.nats_auth = NatsAuth::NKey;
        assert!(form.validate().is_ok(), "{:?}", form.validate());
        for seed in ["notaseed", "Secret", "SXAAAA"] {
            form.password = seed.into();
            assert_eq!(form.validate().unwrap_err(), t!("connection_form.nats_nkey_seed"), "{seed}");
        }
        for seed in ["SUAAAA", "SAAAAA", "SOAAAA", "SNAAAA"] {
            form.password = seed.into();
            assert!(form.validate().is_ok(), "{seed}");
        }
        form.password = "SUAABC".into();
        assert!(form.validate().is_ok());
        assert!(pairs(&form).contains(&("auth".into(), "nkey".into())));
        // A credentials file: the path, no secret in the URL.
        form.nats_auth = NatsAuth::Credentials;
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.nats_creds_missing"));
        form.nats_creds = "/home/me/a.creds".into();
        let uri = form.runtime_uri().unwrap();
        assert!(!uri.contains("SUAABC") && !uri.contains('@'), "{uri}");
        assert!(pairs(&form).contains(&("creds".into(), "/home/me/a.creds".into())));
        let mut reopened = ConnectionFormState::new(ConnectionKind::Nats);
        reopened.uri = uri;
        reopened.parse_uri_fields();
        assert_eq!((reopened.nats_auth, reopened.nats_creds.as_str()), (NatsAuth::Credentials, "/home/me/a.creds"));
        assert!(engine_connect::records::validate_uri(ConnectionKind::Nats, &form.runtime_uri().unwrap()).is_ok());

        // The other servers, TLS with a CA file, a certificate that is not checked, and a client certificate.
        let mut form = remote(ConnectionKind::Nats, "n1.example.com");
        form.database.clear();
        form.username.clear();
        form.nats_servers = "n2.example.com:4223, n3.example.com".into();
        form.secure = true;
        form.ca_cert = "/etc/ca.pem".into();
        form.nats_client_cert = "/etc/c.pem".into();
        form.nats_client_key = "/etc/c.key".into();
        let written = pairs(&form);
        for expected in [("servers", "n2.example.com:4223,n3.example.com"), ("secure", "true"), ("ca_cert", "/etc/ca.pem"), ("client_cert", "/etc/c.pem"), ("client_key", "/etc/c.key")] {
            assert!(written.contains(&(expected.0.into(), expected.1.into())), "{expected:?} in {written:?}");
        }
        assert!(form.validate().is_ok(), "{:?}", form.validate());
        let mut reopened = ConnectionFormState::new(ConnectionKind::Nats);
        reopened.uri = form.runtime_uri().unwrap();
        reopened.parse_uri_fields();
        assert_eq!(reopened.nats_servers, "n2.example.com:4223, n3.example.com");
        assert!(reopened.secure && reopened.ca_cert == "/etc/ca.pem" && reopened.nats_client_cert == "/etc/c.pem" && reopened.nats_client_key == "/etc/c.key");
        form.nats_skip_verify = true;
        let written = pairs(&form);
        assert!(written.contains(&("tls_verify".into(), "false".into())) && !written.iter().any(|(key, _)| key == "ca_cert"), "a hidden CA file is not sent: {written:?}");
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.search_ca_and_unverified"));
        form.ca_cert.clear();
        assert!(form.validate().is_ok(), "{:?}", form.validate());
        let mut reopened = ConnectionFormState::new(ConnectionKind::Nats);
        reopened.uri = form.runtime_uri().unwrap();
        reopened.parse_uri_fields();
        assert!(reopened.nats_skip_verify);
        // Refused: files without TLS, half a client certificate, a bad server.
        form.secure = false;
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.nats_files_need_tls"));
        form.secure = true;
        form.nats_client_key.clear();
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.nats_client_cert_needs_key"));
        form.nats_client_cert.clear();
        form.nats_servers = "bad/host".into();
        assert!(form.validate().unwrap_err().contains("bad/host"));
        form.nats_servers = "n2:notaport".into();
        assert!(form.validate().is_err());
        // The saved URL names no secret: a token goes to the credential store like a password.
        let mut tok = remote(ConnectionKind::Nats, "n1.example.com");
        tok.nats_auth = NatsAuth::Token;
        tok.password = "tok3n".into();
        assert_eq!(tok.userinfo_password().as_deref(), Some("tok3n"));
    }

    /// The Elasticsearch and OpenSearch form: an API key is the whole login (the hidden User field, which the OpenSearch tile fills, is
    /// not sent), the CA file field is hidden without TLS and with the certificate check off (what is left in it is not sent), and
    /// what the driver refuses is said before the connection is saved.
    #[test]
    fn a_search_form_writes_an_api_key_login_and_its_options_and_says_what_the_driver_refuses() {
        let mut form = remote(ConnectionKind::Elasticsearch, "es.example.com");
        form.database.clear();
        form.secure = true;
        form.password = "pw".into();
        let uri = form.runtime_uri().unwrap();
        let url = url::Url::parse(&uri).unwrap();
        assert_eq!((url.username(), url.password()), ("app", Some("pw")), "{uri}");
        assert!(form.validate().is_ok());

        // An API key: no user, no password, the key is the `api_key` option; the driver takes it.
        form.search_api_key = true;
        form.password = "KEY123".into();
        let uri = form.runtime_uri().unwrap();
        let url = url::Url::parse(&uri).unwrap();
        assert_eq!((url.username(), url.password()), ("", None), "{uri}");
        assert!(url.query_pairs().any(|(key, value)| key == "api_key" && value == "KEY123"), "{uri}");
        assert!(form.validate().is_ok(), "{:?}", form.validate());
        let mut reopened = ConnectionFormState::new(ConnectionKind::Elasticsearch);
        reopened.uri = uri;
        reopened.parse_uri_fields();
        assert!(reopened.search_api_key && reopened.password == "KEY123" && reopened.username.is_empty(), "{:?}", (&reopened.username, &reopened.password));
        // The same over plain HTTP is refused, and so is a password.
        form.secure = false;
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.search_secret_needs_tls"));
        form.search_api_key = false;
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.search_secret_needs_tls"));

        // A certificate that is not checked, the CA file, and the system indices.
        let mut form = remote(ConnectionKind::Elasticsearch, "es.example.com");
        form.database.clear();
        form.secure = true;
        form.ca_cert = "/etc/ca.pem".into();
        let pairs = |form: &ConnectionFormState| -> Vec<(String, String)> {
            url::Url::parse(&form.runtime_uri().unwrap()).unwrap().query_pairs().map(|(key, value)| (key.into_owned(), value.into_owned())).collect()
        };
        assert!(pairs(&form).contains(&("ca_cert".into(), "/etc/ca.pem".into())));
        assert!(form.validate().is_ok());
        form.search_skip_verify = true;
        form.search_system_indices = true;
        let written = pairs(&form);
        assert!(written.contains(&("tls_verify".into(), "false".into())) && written.contains(&("system_indices".into(), "true".into())), "{written:?}");
        assert!(!written.iter().any(|(key, _)| key == "ca_cert"), "a hidden CA file is not sent: {written:?}");
        assert!(form.validate().is_ok(), "{:?}", form.validate());
        let mut reopened = ConnectionFormState::new(ConnectionKind::Elasticsearch);
        reopened.uri = form.runtime_uri().unwrap();
        reopened.parse_uri_fields();
        assert!(reopened.search_skip_verify && reopened.search_system_indices && !reopened.search_api_key);
        form.search_skip_verify = false;
        form.secure = false;
        assert!(!pairs(&form).iter().any(|(key, _)| key == "ca_cert"));
        assert!(form.validate().is_ok(), "{:?}", form.validate());

        // The URL as typed is checked too.
        let mut typed = ConnectionFormState::new(ConnectionKind::Elasticsearch);
        for (uri, error) in [
            ("elasticsearch://app:pw@h:9200", Some("connection_form.search_secret_needs_tls")),
            ("elasticsearch://h:9200?api_key=k", Some("connection_form.search_secret_needs_tls")),
            ("elasticsearch://:pw@h:9200?secure=true", Some("connection_form.search_password_needs_user")),
            ("elasticsearch://h:9200?ca_cert=%2Fx", Some("connection_form.search_ca_needs_tls")),
            ("elasticsearch://h:9200?secure=true&tls_verify=false&ca_cert=%2Fx", Some("connection_form.search_ca_and_unverified")),
            ("elasticsearch://app:pw@h:9200?secure=true", None),
            ("elasticsearch://h:9200?secure=true&api_key=k", None),
            ("elasticsearch://h:9200", None),
        ] {
            typed.uri = uri.into();
            typed.use_uri = true;
            let result = typed.validate_search(uri);
            match error {
                Some(key) => assert_eq!(result.unwrap_err(), t!(key), "{uri}"),
                None => assert!(result.is_ok(), "{uri}: {result:?}"),
            }
        }
    }

    /// The Kafka form: a list of bootstrap servers with the form's port for the ones that name none, the SASL mechanism and its
    /// credentials, TLS with its files, and what the driver refuses is said before the connection is saved.
    #[test]
    fn a_kafka_form_writes_and_reads_its_bootstrap_url_and_says_what_the_driver_refuses() {
        let mut form = ConnectionFormState::new(ConnectionKind::Kafka);
        form.host = "b1.example.com, b2.example.com:9093".into();
        assert_eq!(form.generated_uri().unwrap(), "kafka://b1.example.com:9092,b2.example.com:9093");
        assert!(form.validate().is_ok());
        form.port = "19092".into();
        form.username = "ops@x".into();
        form.password = "p/w?".into();
        assert_eq!(form.validate().unwrap_err(), t!("connection_form.kafka_login_needs_sasl"));
        form.kafka_sasl = KafkaSasl::Scram256;
        form.secure = true;
        form.cassandra_verify = CassandraVerify::Ca;
        form.ca_cert = "/etc/ca.pem".into();
        form.kafka_client_cert = "/c.pem".into();
        form.kafka_client_key = "/c.key".into();
        form.kafka_show_internal = true;
        form.cassandra_request_timeout = "20".into();
        form.connect_timeout = "5".into();
        let uri = form.generated_uri().unwrap();
        assert_eq!(
            uri,
            "kafka://ops%40x:p%2Fw%3F@b1.example.com:19092,b2.example.com:9093/?sasl=scram-sha-256&tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fca.pem&client_cert=%2Fc.pem&client_key=%2Fc.key&show_internal=true&request_timeout=20&connect_timeout=5"
        );
        assert!(form.validate().is_ok(), "{:?}", form.validate());
        assert_eq!(form.persisted_uri().unwrap(), connections::sanitized_uri(&uri).unwrap());
        assert!(!form.persisted_uri().unwrap().contains("p%2Fw"));
        assert!(connections::validate_uri(ConnectionKind::Kafka, &uri).is_ok());
        let runtime = form.runtime_uri().unwrap();
        assert!(runtime.contains("p%2Fw%3F@"), "{runtime}");
        assert_eq!(ConnectionKind::from_persisted("kafka"), Some(ConnectionKind::Kafka));
        // Read back.
        let mut same = ConnectionFormState::new(ConnectionKind::Kafka);
        // Bootstrap servers on different ports have no single port field: that URL stays as it is.
        same.uri = uri.clone();
        same.parse_uri_fields();
        assert!(same.host.is_empty(), "{}", same.host);
        same.uri = uri.replace("b2.example.com:9093", "b2.example.com:19092");
        same.parse_uri_fields();
        assert_eq!((same.host.as_str(), same.port.as_str(), same.username.as_str(), same.password.as_str()), ("b1.example.com,b2.example.com", "19092", "ops@x", "p/w?"));
        assert_eq!((same.kafka_sasl, same.secure, same.cassandra_verify, same.kafka_show_internal), (KafkaSasl::Scram256, true, CassandraVerify::Ca, true));
        assert_eq!((same.ca_cert.as_str(), same.kafka_client_cert.as_str(), same.kafka_client_key.as_str(), same.cassandra_request_timeout.as_str()), ("/etc/ca.pem", "/c.pem", "/c.key", "20"));
        // What is refused.
        let mut bad = ConnectionFormState::new(ConnectionKind::Kafka);
        bad.host = "b1".into();
        bad.kafka_sasl = KafkaSasl::Plain;
        assert_eq!(bad.validate().unwrap_err(), t!("connection_form.kafka_sasl_needs_login"));
        // The password may be left for the connect to ask.
        bad.username = "ops".into();
        assert!(bad.validate().is_ok(), "{:?}", bad.validate());
        bad.username.clear();
        bad.kafka_sasl = KafkaSasl::None;
        bad.ca_cert = "/ca.pem".into();
        assert_eq!(bad.validate().unwrap_err(), t!("connection_form.kafka_files_need_tls"));
        bad.ca_cert.clear();
        bad.port = "x".into();
        assert!(bad.validate().is_err());
        bad.port.clear();
        bad.cassandra_request_timeout = "0".into();
        assert!(bad.validate().is_err());
        // A URL as typed is checked too: a password that ended the authority early.
        let mut typed = ConnectionFormState::new(ConnectionKind::Kafka);
        typed.uri = "kafka://u:pa/ss@b1:9092?sasl=plain".into();
        typed.use_uri = true;
        assert!(typed.validate().is_err());
    }

    /// A service that takes only TLS (or has it on by default): a new connection to its host is made with TLS, by the form's default
    /// for PostgreSQL and MySQL, by the driver's for SQL Server (encrypted and verified), and by the Secure switch the dialog sets
    /// when the tile is picked for Redis.
    #[test]
    fn a_service_preset_that_takes_only_tls_connects_with_it_to_a_remote_host() {
        use engine_connect::preset::PRESETS;
        assert!(PRESETS.iter().filter(|preset| preset.tls).count() >= 7);
        for preset in PRESETS.iter().filter(|preset| preset.tls) {
            let mut form = remote(preset.kind, "db.example.com");
            form.preset = Some(preset);
            form.secure = matches!(preset.kind, ConnectionKind::Redis | ConnectionKind::Elasticsearch);
            let uri = form.persisted_uri().unwrap();
            match preset.kind {
                ConnectionKind::Postgres => assert!(uri.ends_with("sslmode=require"), "{}: {uri}", preset.id),
                ConnectionKind::Mysql => assert!(uri.ends_with("ssl-mode=REQUIRED"), "{}: {uri}", preset.id),
                ConnectionKind::Redis => assert!(uri.starts_with("rediss://"), "{}: {uri}", preset.id),
                ConnectionKind::Mssql => assert!(!uri.contains("encrypt=false") && !uri.contains("trustServerCertificate"), "{}: {uri}", preset.id),
                ConnectionKind::Elasticsearch => assert!(uri.starts_with("opensearch://") && uri.contains("secure=true"), "{}: {uri}", preset.id),
                other => panic!("{}: {other:?} has no TLS default", preset.id),
            }
        }
    }

    /// OceanBase, Databend, PGlite and PolarDB have TLS only when the operator set it up, or not at all: a new connection to a remote host does
    /// not ask for it (a form that chose a mode keeps it). OceanBase's user is `user@tenant`, or `user@tenant#cluster` through OBProxy:
    /// the URL spells the `@` and `#` out, and the fields read them back.
    #[test]
    fn a_preset_whose_server_has_no_tls_by_default_connects_to_a_remote_host_without_it() {
        for id in ["oceanbase", "databend", "pglite", "polardbmysql", "polardbpostgres", "opengauss"] {
            let preset = engine_connect::preset::by_id(id).unwrap();
            let mut form = remote(preset.kind, "db.example.com");
            form.preset = Some(preset);
            let uri = form.persisted_uri().unwrap();
            assert!(!uri.contains("ssl"), "{id}: {uri}");
            assert!(!form.tls_default_applied(), "{id}");
            form.tls.mode = TlsMode::Require;
            assert!(form.persisted_uri().unwrap().contains("ssl"), "{id}");
        }
        let mut form = remote(ConnectionKind::Mysql, "ob.example.com");
        form.preset = engine_connect::preset::by_id("oceanbase");
        form.port = "2883".into();
        form.username = "app@sales#cluster1".into();
        let uri = form.persisted_uri().unwrap();
        assert_eq!(uri, "mysql://app%40sales%23cluster1@ob.example.com:2883/shop");
        let mut read = ConnectionFormState::new(ConnectionKind::Mysql);
        read.uri = uri;
        read.parse_uri_fields();
        assert_eq!((read.username.as_str(), read.port.as_str()), ("app@sales#cluster1", "2883"));
    }

    #[test]
    fn a_new_connection_to_a_remote_host_requires_tls_unless_the_form_chose_otherwise() {
        let uri = |form: &ConnectionFormState| form.persisted_uri().unwrap();
        assert_eq!(uri(&remote(ConnectionKind::Postgres, "db.example.com")), "postgresql://app@db.example.com/shop?sslmode=require");
        assert_eq!(uri(&remote(ConnectionKind::Mysql, "db.example.com")), "mysql://app@db.example.com/shop?ssl-mode=REQUIRED");
        assert_eq!(uri(&remote(ConnectionKind::Mariadb, "10.0.0.5")), "mariadb://app@10.0.0.5/shop?ssl-mode=REQUIRED");
        // The tab's own choices are kept, "Prefer" (the old default) and "Off" included.
        for (mode, text) in [(TlsMode::Prefer, "sslmode=prefer"), (TlsMode::Disable, "sslmode=disable"), (TlsMode::VerifyFull, "sslmode=verify-full")] {
            let mut form = remote(ConnectionKind::Postgres, "db.example.com");
            form.tls.mode = mode;
            assert!(uri(&form).ends_with(text), "{}", uri(&form));
        }
        // So is a TLS option typed into the free-text options.
        let mut typed = remote(ConnectionKind::Postgres, "db.example.com");
        typed.uri_options = "sslmode=disable".into();
        assert_eq!(uri(&typed), "postgresql://app@db.example.com/shop?sslmode=disable");
        // This machine, a socket and a URL used as it is keep the driver's default.
        for host in ["localhost", "127.0.0.1", "127.1.2.3", "[::1]"] {
            assert!(!uri(&remote(ConnectionKind::Postgres, host)).contains("sslmode"), "{host}");
        }
        let tunnel = || SshSettings { enabled: true, host: "bastion.example.com".into(), user: "ops".into(), ..SshSettings::default() };
        // Through an SSH tunnel the host is the bastion's view of it: the remote default does not apply.
        let mut tunneled = remote(ConnectionKind::Postgres, "db.internal.example.com");
        tunneled.ssh = Some(tunnel());
        assert!(!uri(&tunneled).contains("sslmode"), "{}", uri(&tunneled));
        let mut tunneled_mysql = remote(ConnectionKind::Mysql, "db.internal.example.com");
        tunneled_mysql.ssh = Some(tunnel());
        assert!(!uri(&tunneled_mysql).contains("ssl-mode"));
        let mut tunneled_ch = remote(ConnectionKind::Clickhouse, "ch.internal.example.com");
        tunneled_ch.port = "8443".into();
        tunneled_ch.ssh = Some(tunnel());
        assert!(!uri(&tunneled_ch).contains("secure"), "{}", uri(&tunneled_ch));
        // An SSH section that is off changes nothing.
        let mut off = remote(ConnectionKind::Postgres, "db.example.com");
        off.ssh = Some(SshSettings::default());
        assert!(uri(&off).ends_with("sslmode=require"));
        let mut socket = remote(ConnectionKind::Mysql, "db.example.com");
        socket.uri_options = "socket=/tmp/mysql.sock".into();
        assert!(!uri(&socket).contains("ssl-mode"));
        let mut by_url = remote(ConnectionKind::Postgres, "db.example.com");
        by_url.use_uri = true;
        by_url.uri = "postgresql://app@db.example.com/shop".into();
        assert_eq!(uri(&by_url), "postgresql://app@db.example.com/shop");
        // Kinds with no TLS tab are not given one; ClickHouse follows the TLS port convention.
        assert!(!uri(&remote(ConnectionKind::Mongodb, "db.example.com")).contains("tls"));
        assert!(!uri(&remote(ConnectionKind::Redis, "db.example.com")).starts_with("rediss"));
        let mut plain = remote(ConnectionKind::Clickhouse, "ch.example.com");
        plain.port = "8123".into();
        assert!(!uri(&plain).contains("secure"));
        let mut tls_port = remote(ConnectionKind::Clickhouse, "ch.example.com");
        tls_port.port = "8443".into();
        assert!(uri(&tls_port).contains("secure=true"), "{}", uri(&tls_port));
    }

    #[test]
    fn a_saved_connection_and_another_user_copy_of_one_keep_the_driver_default() {
        let mut form = remote(ConnectionKind::Postgres, "db.example.com");
        form.tls_secure_default = false;
        let saved_uri = "postgresql://app@db.example.com/shop";
        let mut saved = ConnectionFormState::from_saved(&SavedConnection::from_record(&{
            form.uri = saved_uri.into();
            form.use_uri = true;
            form.to_record(1.0, None).unwrap()
        }));
        assert_eq!(saved.persisted_uri().unwrap(), saved_uri, "editing and saving changes nothing");
        saved.name = "renamed".into();
        assert_eq!(saved.persisted_uri().unwrap(), saved_uri);
        let source = SavedConnection::from_record(&form.to_record(2.0, None).unwrap());
        let other = ConnectionFormState::another_user_of(&source, "shop");
        assert!(!other.tls_secure_default);
        // (The user is the one thing it does not copy.)
        assert_eq!(other.persisted_uri().unwrap(), "postgresql://db.example.com/shop", "no TLS option is added to it");
    }

    #[test]
    fn a_user_name_with_a_percent_sign_survives_the_uri() {
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.tls_secure_default = false;
        form.host = "db.example.com".into();
        form.username = "a%41".into();
        let uri = form.generated_uri().unwrap();
        assert_eq!(uri, "postgresql://a%2541@db.example.com");
        let mut parsed = ConnectionFormState { kind: ConnectionKind::Postgres, uri, ..Default::default() };
        parsed.parse_uri_fields();
        assert_eq!(parsed.username, "a%41");
        // A URI saved before the fix (the `%` written as it was typed) reads as it always did.
        let mut old = ConnectionFormState { kind: ConnectionKind::Postgres, uri: "postgresql://a%41@db.example.com".into(), ..Default::default() };
        old.parse_uri_fields();
        assert_eq!(old.username, "aA");
    }

    #[test]
    fn a_database_name_with_a_percent_sign_survives_the_uri() {
        let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
        form.tls_secure_default = false;
        form.host = "db.example.com".into();
        form.database = "d%42".into();
        let uri = form.generated_uri().unwrap();
        assert_eq!(uri, "postgresql://db.example.com/d%2542");
        let mut parsed = ConnectionFormState { kind: ConnectionKind::Postgres, uri, ..Default::default() };
        parsed.parse_uri_fields();
        assert_eq!(parsed.database, "d%42");
        // A URI saved before the fix reads as it always did.
        let mut old = ConnectionFormState { kind: ConnectionKind::Postgres, uri: "postgresql://db.example.com/d%42".into(), ..Default::default() };
        old.parse_uri_fields();
        assert_eq!(old.database, "dB");
    }
}
