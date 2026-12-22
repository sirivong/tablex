//! The connection address: `nats://[user[:password]@]host[:port]/?option=value&...`.
//!
//! * `servers=h2:4222,h3:4222`: more servers of the same cluster, tried after the first. One written
//!   `tls://` requires TLS, of every server.
//! * `auth=none|password|token|nkey|creds`: how to authenticate. Absent: `password` when the
//!   address has a user and a password, `none` when it has neither; one without the other is
//!   refused. The secret is the address's password, so the
//!   credential store keeps it like any other connection's: the token (`auth=token`) and the
//!   NKey seed (`auth=nkey`) are passed as the password with no user name.
//! * `creds=/path/user.creds`: the credentials file (JWT and seed) of `auth=creds`.
//! * `secure=true` (or `tls=true`) requires TLS (the server's `tls://` form), `tls_first=true` starts the handshake
//!   before the server's INFO, `tls_verify=false` accepts any server certificate,
//!   `ca_cert=`, `client_cert=` and `client_key=` are PEM files.
//! * `tls_server_name=` the name the server's certificate is checked against (a tunnel makes the
//!   address `127.0.0.1`; the connection planner writes the real host here). `tls_verify=false`
//!   alone also means TLS: a certificate that is not checked is one that is not there to check.
//! * `discover=false` never dials a server the cluster announces; a loopback address (a tunnel's
//!   local end, a server of this machine) does so without being asked (see [`Config::ignore_discovered`]).
//! * `name=` the client name the server lists for this connection.

use crate::BackendError;
use std::path::PathBuf;
use url::Url;

pub(crate) const DEFAULT_PORT: u16 = 4222;

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Auth {
    None,
    UserPassword { user: String, password: String },
    Token(String),
    NKey(String),
    Credentials(PathBuf),
}

impl std::fmt::Debug for Auth {
    // Never prints a secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::None => f.write_str("None"),
            Auth::UserPassword { user, .. } => write!(f, "UserPassword({user})"),
            Auth::Token(_) => f.write_str("Token"),
            Auth::NKey(_) => f.write_str("NKey"),
            Auth::Credentials(path) => write!(f, "Credentials({})", path.display()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    /// `host:port`, the first one is the address's own.
    pub servers: Vec<String>,
    pub auth: Auth,
    pub require_tls: bool,
    pub tls_first: bool,
    pub tls_verify: bool,
    pub ca_cert: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
    pub tls_server_name: Option<String>,
    /// `discover=false`.
    pub no_discovery: bool,
    pub name: Option<String>,
}

fn bad(message: impl Into<String>) -> BackendError {
    BackendError::with_code("connect.bad_request", message)
}

/// `text` as an error may repeat it: never anything that holds `@`, which can be a password.
fn shown(text: &str) -> &str {
    if text.contains('@') {
        "..."
    } else {
        text
    }
}

fn decode(text: &str) -> String {
    percent_encoding::percent_decode_str(text).decode_utf8_lossy().into_owned()
}

fn flag(value: &str, option: &str) -> Result<bool, BackendError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(bad(format!("`{option}` must be true or false, got `{}`", shown(value)))),
    }
}

/// `host`, `host:port` or `[::1]:port` as `host:port`.
fn server_address(text: &str) -> Result<String, BackendError> {
    let text = text.trim();
    let text = text
        .strip_prefix("nats://")
        .or_else(|| text.strip_prefix("tls://"))
        .unwrap_or(text);
    if text.contains('@') {
        return Err(bad("an entry of `servers=` has user information: the servers are host:port, and the sign-in is that of the address"));
    }
    if text.is_empty() || text.contains(['/', ' ']) {
        return Err(bad(format!("`{text}` is not a server address (host:port)")));
    }
    let has_port = match text.rsplit_once(':') {
        Some((host, port)) => {
            (!host.contains(':') || host.ends_with(']')) && port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty()
        }
        None => false,
    };
    Ok(if has_port { text.to_owned() } else { format!("{text}:{DEFAULT_PORT}") })
}

/// `host:port` whose host is this machine (`localhost`, `127.x.x.x`, `::1`).
fn is_loopback(server: &str) -> bool {
    let host = server.rsplit_once(':').map_or(server, |(host, _)| host).trim_matches(['[', ']']);
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, BackendError> {
        let url = Url::parse(uri.trim()).map_err(|error| bad(format!("not a NATS address: {error}")))?;
        if url.scheme() != "nats" {
            return Err(bad("a NATS address starts with nats://"));
        }
        let host = url.host_str().filter(|host| !host.is_empty()).ok_or_else(|| bad("the NATS address has no host"))?;
        let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_owned() };
        let mut servers = vec![format!("{host}:{}", url.port().unwrap_or(DEFAULT_PORT))];
        let user = decode(url.username());
        let password = url.password().map(decode);

        let mut auth_mode: Option<String> = None;
        let mut creds: Option<PathBuf> = None;
        let mut config = Config {
            servers: Vec::new(),
            auth: Auth::None,
            require_tls: false,
            tls_first: false,
            tls_verify: true,
            ca_cert: None,
            client_cert: None,
            client_key: None,
            tls_server_name: None,
            no_discovery: false,
            name: None,
        };
        let path = |value: &str| (!value.trim().is_empty()).then(|| PathBuf::from(value.trim()));
        let mut asks_tls = false;
        for (key, value) in url.query_pairs() {
            match key.to_ascii_lowercase().as_str() {
                "servers" => {
                    for server in value.split(',').filter(|part| !part.trim().is_empty()) {
                        // Written as TLS it asks for TLS; the client has one switch for all of them.
                        asks_tls |= server.trim_start().starts_with("tls://");
                        let server = server_address(server)?;
                        if !servers.contains(&server) {
                            servers.push(server);
                        }
                    }
                }
                "auth" => auth_mode = Some(value.to_ascii_lowercase()),
                "creds" | "credentials" => creds = path(&value),
                "tls" | "secure" => config.require_tls = flag(&value, "tls")?,
                "tls_first" => config.tls_first = flag(&value, "tls_first")?,
                "tls_verify" => config.tls_verify = flag(&value, "tls_verify")?,
                "ca_cert" => config.ca_cert = path(&value),
                "client_cert" => config.client_cert = path(&value),
                "client_key" => config.client_key = path(&value),
                "tls_server_name" => config.tls_server_name = Some(value.trim().to_owned()).filter(|name| !name.is_empty()),
                "discover" => config.no_discovery = !flag(&value, "discover")?,
                "name" => config.name = Some(value.into_owned()).filter(|name| !name.is_empty()),
                _ => {}
            }
        }
        // `tls_first` is TLS from the first byte, and a certificate left unchecked is a TLS connection that skips the check.
        if config.tls_first || !config.tls_verify || asks_tls {
            config.require_tls = true;
        }
        if config.client_cert.is_some() != config.client_key.is_some() {
            return Err(bad("a client certificate needs its key (client_cert and client_key go together)"));
        }
        let secret = password.filter(|password| !password.is_empty());
        // Without `auth=` the address has to say what it means: `nats://xyz@host` is how other clients write a token, and a password
        // with no user would be dropped and the connection made with no sign-in.
        let mode = match auth_mode {
            Some(mode) => mode,
            None => match (user.is_empty(), secret.is_some()) {
                (false, true) => "password".into(),
                (false, false) => return Err(bad("the address names a user and no password: give a token as the password with auth=token, or add auth=password for a user that has none")),
                (true, true) => return Err(bad("the address has a password and no user: add auth=token or auth=nkey, or name the user")),
                (true, false) => "none".into(),
            },
        };
        config.auth = match mode.as_str() {
            "none" => Auth::None,
            "password" | "user" | "userpass" => match (user.is_empty(), secret) {
                (true, _) => return Err(bad("password authentication needs a user name")),
                (false, secret) => Auth::UserPassword { user, password: secret.unwrap_or_default() },
            },
            "token" => Auth::Token(secret.ok_or_else(|| bad("token authentication needs the token (the address's password)"))?),
            "nkey" => {
                let seed = secret.ok_or_else(|| bad("NKey authentication needs the seed (the address's password)"))?;
                if !seed.starts_with("SU") && !seed.starts_with("SA") && !seed.starts_with("SO") && !seed.starts_with("SN") {
                    return Err(bad("an NKey seed starts with SU, SA, SO or SN"));
                }
                Auth::NKey(seed)
            }
            "creds" | "credentials" => Auth::Credentials(creds.ok_or_else(|| bad("credentials authentication needs creds=<file>"))?),
            other => return Err(bad(format!("unknown auth `{}` (none, password, token, nkey or creds)", shown(other)))),
        };
        config.servers = servers;
        Ok(config)
    }

    /// The client must not dial the servers the cluster announces (`connect_urls` of its INFO): they are addresses of the cluster's own
    /// network, which a tunnelled connection (the address is its local end, `127.0.0.1`) cannot reach but a direct dial would, with the
    /// credentials, bypassing the tunnel. A loopback address says it is such a connection; `discover=false` says it for any other.
    pub(crate) fn ignore_discovered(&self) -> bool {
        self.no_discovery || self.servers.iter().any(|server| is_loopback(server))
    }

    /// Only a name for the certificate is given (a tunnelled address has one, and no `tls=true`): TLS is then the server's to ask for. A
    /// name alone makes async-nats ask for TLS, which a plain server does not offer; `tls_optional` makes nothing ask, while a server whose
    /// INFO says it needs TLS still gets it, checked against the name. It cannot go with `require_tls` or `tls_first`, and not with a CA
    /// or a client certificate either: they ask for TLS by themselves, and `tls_optional` would cancel that, so the sign-in would go in
    /// clear to a server that offers none (or to whoever stripped it from the INFO).
    pub(crate) fn leaves_tls_to_the_server(&self) -> bool {
        self.tls_server_name.is_some() && !self.require_tls && !self.tls_first && self.ca_cert.is_none() && self.client_cert.is_none()
    }

    /// The `nats://` / `tls://` addresses the client dials.
    pub(crate) fn urls(&self) -> Vec<String> {
        let scheme = if self.require_tls { "tls" } else { "nats" };
        self.servers.iter().map(|server| format!("{scheme}://{server}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_address_has_the_default_port_and_no_auth() {
        let config = Config::parse("nats://localhost").unwrap();
        assert_eq!(config.servers, ["localhost:4222"]);
        assert_eq!(config.auth, Auth::None);
        assert!(config.tls_verify && !config.require_tls);
        assert_eq!(config.urls(), ["nats://localhost:4222"]);
    }

    #[test]
    fn a_user_means_password_authentication_and_the_secret_is_decoded() {
        let config = Config::parse("nats://al%40ice:p%3Ass@h:4223").unwrap();
        assert_eq!(config.auth, Auth::UserPassword { user: "al@ice".into(), password: "p:ss".into() });
        assert_eq!(config.servers, ["h:4223"]);
        // A `+` in a password is a plus, not a space.
        let config = Config::parse("nats://u:a+b@h").unwrap();
        assert_eq!(config.auth, Auth::UserPassword { user: "u".into(), password: "a+b".into() });
    }

    #[test]
    fn a_token_and_a_seed_travel_as_the_password() {
        assert_eq!(Config::parse("nats://:tok@h?auth=token").unwrap().auth, Auth::Token("tok".into()));
        assert_eq!(Config::parse("nats://:SUAABC@h?auth=nkey").unwrap().auth, Auth::NKey("SUAABC".into()));
        assert!(Config::parse("nats://h?auth=token").is_err());
        assert!(Config::parse("nats://:ABC@h?auth=nkey").is_err());
        assert!(Config::parse("nats://h?auth=password").is_err());
    }

    #[test]
    fn a_credentials_file_is_a_path() {
        let config = Config::parse("nats://h?auth=creds&creds=/etc/a.creds").unwrap();
        assert_eq!(config.auth, Auth::Credentials("/etc/a.creds".into()));
        assert!(Config::parse("nats://h?auth=creds").is_err());
    }

    #[test]
    fn more_servers_and_tls_options() {
        let config = Config::parse("nats://a?servers=b:4223,tls://c,a:4222&tls=true&tls_verify=false&ca_cert=/x/ca.pem").unwrap();
        assert_eq!(config.servers, ["a:4222", "b:4223", "c:4222"]);
        assert_eq!(config.urls()[1], "tls://b:4223");
        assert!(config.require_tls && !config.tls_verify);
        assert_eq!(config.ca_cert.as_deref(), Some(std::path::Path::new("/x/ca.pem")));
        assert!(Config::parse("nats://a?client_cert=/x/c.pem").is_err());
        assert!(Config::parse("nats://a?tls=maybe").is_err());
        assert!(Config::parse("nats://a?servers=b/c").is_err());
        assert!(Config::parse("nats://a?servers=b,tls://c").unwrap().require_tls);
        assert!(!Config::parse("nats://a?servers=b,nats://c").unwrap().require_tls);
    }

    #[test]
    fn other_schemes_and_hosts_are_refused() {
        assert!(Config::parse("redis://h").is_err());
        assert!(Config::parse("nats://").is_err());
        assert!(Config::parse("nats://h?auth=magic").is_err());
        assert_eq!(Config::parse("nats://[::1]:4333").unwrap().servers, ["[::1]:4333"]);
    }

    #[test]
    fn a_certificate_that_is_not_checked_is_still_tls_and_a_tunnel_names_its_server() {
        let config = Config::parse("nats://h?tls_verify=false").unwrap();
        assert!(config.require_tls && !config.tls_verify);
        assert_eq!(config.urls(), ["tls://h:4222"]);
        let tunnelled = Config::parse("nats://u:p@127.0.0.1:40001?tls=true&tls_server_name=nats.example.com").unwrap();
        assert_eq!(tunnelled.tls_server_name.as_deref(), Some("nats.example.com"));
        assert!(Config::parse("nats://h?tls=true").unwrap().tls_server_name.is_none());
    }

    #[test]
    fn a_name_alone_leaves_tls_to_the_server_and_an_asked_for_tls_does_not() {
        for (uri, left) in [
            ("nats://127.0.0.1:1?tls_server_name=n.example.com", true),
            ("nats://127.0.0.1:1?tls_server_name=n.example.com&ca_cert=/x/ca.pem", false),
            ("nats://127.0.0.1:1?tls_server_name=n.example.com&client_cert=/x/c.pem&client_key=/x/c.key", false),
            ("nats://127.0.0.1:1?tls=true&tls_server_name=n.example.com", false),
            ("nats://127.0.0.1:1?secure=true&tls_server_name=n.example.com", false),
            ("nats://127.0.0.1:1?tls_first=true&tls_server_name=n.example.com", false),
            ("nats://127.0.0.1:1?tls_verify=false&tls_server_name=n.example.com", false),
            ("nats://127.0.0.1:1", false),
        ] {
            assert_eq!(Config::parse(uri).unwrap().leaves_tls_to_the_server(), left, "{uri}");
        }
    }

    #[test]
    fn a_loopback_address_or_discover_false_never_dials_what_the_cluster_announces() {
        for (uri, ignored) in [
            ("nats://127.0.0.1:40001", true),
            ("nats://localhost", true),
            ("nats://[::1]:4222", true),
            ("nats://h?servers=127.0.0.1:4223", true),
            ("nats://nats.example.com", false),
            ("nats://nats.example.com?discover=false", true),
            ("nats://nats.example.com?discover=true", false),
            ("nats://10.0.0.5:4222", false),
        ] {
            assert_eq!(Config::parse(uri).unwrap().ignore_discovered(), ignored, "{uri}");
        }
        assert!(Config::parse("nats://h?discover=maybe").is_err());
    }

    #[test]
    fn an_address_that_does_not_say_how_it_signs_in_is_refused() {
        for uri in ["nats://s3cretTOKEN@h", "nats://:hunter2@h"] {
            let error = Config::parse(uri).unwrap_err();
            assert!(error.message.contains("auth="), "{}", error.message);
            assert!(!error.message.contains("hunter2") && !error.message.contains("s3cretTOKEN"), "{}", error.message);
        }
        assert_eq!(Config::parse("nats://u@h?auth=password").unwrap().auth, Auth::UserPassword { user: "u".into(), password: String::new() });
        assert_eq!(Config::parse("nats://:p@h?auth=none").unwrap().auth, Auth::None);
    }

    #[test]
    fn no_error_repeats_what_holds_user_information() {
        for uri in [
            "nats://a?servers=u:hunter2@h2:4222",
            "nats://a?servers=nats://u:hunter2@h2",
            "nats://a?servers=b,u:hunter2%40h2",
            "nats://a?tls=u:hunter2@h2",
            "nats://a?auth=u:hunter2@h2",
        ] {
            let error = Config::parse(uri).unwrap_err();
            assert!(!error.message.contains("hunter2"), "{uri}: {}", error.message);
        }
    }

    #[test]
    fn a_secret_never_reaches_the_debug_text() {
        let config = Config::parse("nats://u:hunter2@h").unwrap();
        assert!(!format!("{config:?}").contains("hunter2"));
    }
}
