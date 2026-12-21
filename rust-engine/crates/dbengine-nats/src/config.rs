//! The connection address: `nats://[user[:password]@]host[:port]/?option=value&...`.
//!
//! * `servers=h2:4222,h3:4222`: more servers of the same cluster, tried after the first.
//! * `auth=none|password|token|nkey|creds`: how to authenticate. Absent: `password` when the
//!   address names a user, `none` otherwise. The secret is the address's password, so the
//!   credential store keeps it like any other connection's: the token (`auth=token`) and the
//!   NKey seed (`auth=nkey`) are passed as the password with no user name.
//! * `creds=/path/user.creds`: the credentials file (JWT and seed) of `auth=creds`.
//! * `secure=true` (or `tls=true`) requires TLS (the server's `tls://` form), `tls_first=true` starts the handshake
//!   before the server's INFO, `tls_verify=false` accepts any server certificate,
//!   `ca_cert=`, `client_cert=` and `client_key=` are PEM files.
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
    pub name: Option<String>,
}

fn bad(message: impl Into<String>) -> BackendError {
    BackendError::with_code("connect.bad_request", message)
}

fn decode(text: &str) -> String {
    percent_encoding::percent_decode_str(text).decode_utf8_lossy().into_owned()
}

fn flag(value: &str, option: &str) -> Result<bool, BackendError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(bad(format!("`{option}` must be true or false, got `{value}`"))),
    }
}

/// `host`, `host:port` or `[::1]:port` as `host:port`.
fn server_address(text: &str) -> Result<String, BackendError> {
    let text = text.trim();
    let text = text
        .strip_prefix("nats://")
        .or_else(|| text.strip_prefix("tls://"))
        .unwrap_or(text);
    if text.is_empty() || text.contains(['/', '@', ' ']) {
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
            name: None,
        };
        let path = |value: &str| (!value.trim().is_empty()).then(|| PathBuf::from(value.trim()));
        for (key, value) in url.query_pairs() {
            match key.to_ascii_lowercase().as_str() {
                "servers" => {
                    for server in value.split(',').filter(|part| !part.trim().is_empty()) {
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
                "name" => config.name = Some(value.into_owned()).filter(|name| !name.is_empty()),
                _ => {}
            }
        }
        if config.tls_first {
            config.require_tls = true;
        }
        if config.client_cert.is_some() != config.client_key.is_some() {
            return Err(bad("a client certificate needs its key (client_cert and client_key go together)"));
        }
        let secret = password.filter(|password| !password.is_empty());
        let mode = auth_mode.unwrap_or_else(|| if !user.is_empty() { "password".into() } else { "none".into() });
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
            other => return Err(bad(format!("unknown auth `{other}` (none, password, token, nkey or creds)"))),
        };
        config.servers = servers;
        Ok(config)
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
    }

    #[test]
    fn other_schemes_and_hosts_are_refused() {
        assert!(Config::parse("redis://h").is_err());
        assert!(Config::parse("nats://").is_err());
        assert!(Config::parse("nats://h?auth=magic").is_err());
        assert_eq!(Config::parse("nats://[::1]:4333").unwrap().servers, ["[::1]:4333"]);
    }

    #[test]
    fn a_secret_never_reaches_the_debug_text() {
        let config = Config::parse("nats://u:hunter2@h").unwrap();
        assert!(!format!("{config:?}").contains("hunter2"));
    }
}
