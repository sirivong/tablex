//! Connection URI parsing:
//! `trino://user:pass@host:8080/catalog/schema?secure=true&ca_cert=/path/ca.pem&<property>=<value>`
//! (`http://` and `https://` are accepted too).
//!
//! * `secure=true` (or `ssl=true`, or an `https://` URI) selects TLS; the default
//!   port is 8080, or 443 with TLS.
//! * The path is the session's starting `catalog` and `schema`; both may be given
//!   as query parameters instead. A connection without a catalog still works with
//!   fully qualified names.
//! * `ca_cert=<path>` trusts exactly the certificates of that PEM (or DER) file
//!   instead of the bundled web roots; without TLS it is refused, as is `secure=false` on an
//!   `https://` URI (neither is silently dropped).
//! * `time_zone=<zone>` is the session's time zone (`X-Trino-Time-Zone`). The driver
//!   shows time-zone-aware values as UTC instants, so it asks for `UTC` itself unless
//!   the URI says otherwise.
//! * Every other query parameter is a Trino **session property** sent with every
//!   statement (`query_max_run_time=5m`, `hive.insert_existing_partitions_behavior=OVERWRITE`).
//! * A password is sent only over TLS (HTTP Basic): a URI with a password and no
//!   `secure=true` is refused instead of putting the password on the wire in clear.
//!   Neither [`Config`]'s `Debug` output nor any error message contains it.

use engine_driver_kit::BackendError;
use percent_encoding::percent_decode_str;
use std::fmt;
use std::path::PathBuf;
use url::Url;

const DEFAULT_PORT: u16 = 8080;
const DEFAULT_TLS_PORT: u16 = 443;
/// Trino needs a user name on every request (it is not checked unless the server
/// authenticates); it shows in the server's query list.
const DEFAULT_USER: &str = "tablex";
const DEFAULT_TIME_ZONE: &str = "UTC";

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Config {
    pub secure: bool,
    /// Host as it appears in a URL (IPv6 literals keep their brackets).
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub catalog: Option<String>,
    pub schema: Option<String>,
    pub time_zone: String,
    pub ca_cert: Option<PathBuf>,
    /// Session properties sent with every statement, in URI order.
    pub session: Vec<(String, String)>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("secure", &self.secure)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("catalog", &self.catalog)
            .field("schema", &self.schema)
            .field("time_zone", &self.time_zone)
            .field("ca_cert", &self.ca_cert)
            .field("session", &self.session)
            .finish()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConfigError {
    Invalid(String),
    Scheme(String),
    MissingHost,
    Path,
    Flag { name: &'static str, value: String },
    Property(String),
    PasswordWithoutTls,
    CaCertWithoutTls,
    HttpsWithoutTls,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "invalid Trino URI: {reason}"),
            Self::Scheme(scheme) => write!(
                f,
                "unsupported URI scheme `{scheme}` (use trino://, http:// or https://)"
            ),
            Self::MissingHost => f.write_str("the Trino URI has no host"),
            Self::Path => f.write_str("the Trino URI path must be /catalog or /catalog/schema"),
            Self::Flag { name, value } => {
                write!(f, "`{name}` must be true or false, got `{value}`")
            }
            Self::Property(name) => {
                write!(f, "`{name}` is not a valid Trino session property name")
            }
            Self::PasswordWithoutTls => f.write_str(
                "a password is sent only over TLS: add secure=true (or use an https:// URI)",
            ),
            Self::CaCertWithoutTls => f.write_str(
                "ca_cert applies to TLS only: add secure=true (or use an https:// URI), or drop ca_cert",
            ),
            Self::HttpsWithoutTls => f.write_str(
                "an https:// URI is TLS: drop secure=false (or ssl=false), or use trino:// or http://",
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<ConfigError> for BackendError {
    fn from(error: ConfigError) -> Self {
        BackendError::with_code("connect.bad_request", error.to_string())
    }
}

fn decode(value: &str) -> String {
    percent_decode_str(value).decode_utf8_lossy().into_owned()
}

fn parse_flag(name: &'static str, value: &str) -> Result<bool, ConfigError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::Flag {
            name,
            value: value.to_owned(),
        }),
    }
}

/// `name` or `catalog.name`: lower-case words of letters, digits and `_`.
fn is_property_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// `~/ca.pem` -> `<home dir>/ca.pem` (`$HOME` on Unix, the profile on Windows).
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, ConfigError> {
        let url =
            Url::parse(uri.trim()).map_err(|error| ConfigError::Invalid(error.to_string()))?;
        let scheme_secure = match url.scheme() {
            "trino" | "http" => false,
            "https" => true,
            other => return Err(ConfigError::Scheme(other.to_owned())),
        };
        let host = url
            .host_str()
            .filter(|host| !host.is_empty())
            .ok_or(ConfigError::MissingHost)?
            .to_owned();
        let mut secure = scheme_secure;
        let (mut catalog, mut schema, mut time_zone, mut ca_cert) = (None, None, None, None);
        let mut session = Vec::new();
        for (name, value) in url.query_pairs() {
            match name.as_ref() {
                "secure" => secure = parse_flag("secure", &value)?,
                "ssl" => secure = parse_flag("ssl", &value)?,
                "ca_cert" if !value.is_empty() => ca_cert = Some(expand_home(&value)),
                "catalog" if !value.is_empty() => catalog = Some(value.into_owned()),
                "schema" if !value.is_empty() => schema = Some(value.into_owned()),
                "time_zone" if !value.is_empty() => time_zone = Some(value.into_owned()),
                name if !is_property_name(name) => {
                    return Err(ConfigError::Property(name.to_owned()));
                }
                name => session.push((name.to_owned(), value.into_owned())),
            }
        }
        if scheme_secure && !secure {
            return Err(ConfigError::HttpsWithoutTls);
        }
        if ca_cert.is_some() && !secure {
            return Err(ConfigError::CaCertWithoutTls);
        }
        // `http://host` means port 80 like any URL; `trino://host` means Trino's own default.
        let port = url.port_or_known_default().unwrap_or(if secure {
            DEFAULT_TLS_PORT
        } else {
            DEFAULT_PORT
        });
        let mut path = url.path().trim_matches('/').split('/').filter(|s| !s.is_empty());
        if let Some(first) = path.next() {
            catalog = Some(decode(first));
            if let Some(second) = path.next() {
                schema = Some(decode(second));
            }
            if path.next().is_some() {
                return Err(ConfigError::Path);
            }
        }
        let user = match decode(url.username()) {
            user if user.is_empty() => DEFAULT_USER.to_owned(),
            user => user,
        };
        let password = url
            .password()
            .map(decode)
            .filter(|password| !password.is_empty());
        if password.is_some() && !secure {
            return Err(ConfigError::PasswordWithoutTls);
        }
        Ok(Self {
            secure,
            host,
            port,
            user,
            password,
            catalog,
            schema,
            time_zone: time_zone.unwrap_or_else(|| DEFAULT_TIME_ZONE.to_owned()),
            ca_cert,
            session,
        })
    }

    /// `http(s)://host:port` (no trailing slash).
    pub(crate) fn base_url(&self) -> String {
        format!(
            "{}://{}:{}",
            if self.secure { "https" } else { "http" },
            self.host,
            self.port
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_expands_to_the_platform_home_dir() {
        let home = dirs::home_dir().expect("a home dir exists");
        assert_eq!(expand_home("~/ca.pem"), home.join("ca.pem"));
        assert_eq!(expand_home("/etc/ca.pem"), PathBuf::from("/etc/ca.pem"));
    }

    #[test]
    fn parses_the_documented_form() {
        let config = Config::parse(
            "trino://alice:s%3Acr%40t@db.example.com:8443/hive/web?secure=true&ca_cert=/etc/ca.pem&query_max_run_time=5m&hive.insert_existing_partitions_behavior=OVERWRITE&time_zone=Europe/Vienna",
        )
        .unwrap();
        assert!(config.secure);
        assert_eq!(config.base_url(), "https://db.example.com:8443");
        assert_eq!(config.user, "alice");
        assert_eq!(config.password.as_deref(), Some("s:cr@t"));
        assert_eq!(config.catalog.as_deref(), Some("hive"));
        assert_eq!(config.schema.as_deref(), Some("web"));
        assert_eq!(config.time_zone, "Europe/Vienna");
        assert_eq!(config.ca_cert, Some(PathBuf::from("/etc/ca.pem")));
        assert_eq!(
            config.session,
            [
                ("query_max_run_time".to_owned(), "5m".to_owned()),
                (
                    "hive.insert_existing_partitions_behavior".to_owned(),
                    "OVERWRITE".to_owned()
                )
            ]
        );
    }

    #[test]
    fn defaults_follow_trino() {
        let plain = Config::parse("trino://localhost").unwrap();
        assert_eq!(plain.base_url(), "http://localhost:8080");
        assert_eq!(plain.user, "tablex");
        assert_eq!((plain.catalog, plain.schema), (None, None));
        assert_eq!(plain.time_zone, "UTC");
        let tls = Config::parse("trino://localhost/tpch?ssl=1").unwrap();
        assert_eq!(tls.base_url(), "https://localhost:443");
        assert_eq!(tls.catalog.as_deref(), Some("tpch"));
        // http(s) URIs use the URL's own default port when none is given.
        assert_eq!(Config::parse("http://h").unwrap().base_url(), "http://h:80");
        assert_eq!(
            Config::parse("https://h/memory/default").unwrap().base_url(),
            "https://h:443"
        );
        assert_eq!(
            Config::parse("trino://[::1]:8080").unwrap().base_url(),
            "http://[::1]:8080"
        );
        // The catalog and schema may be query parameters; the path wins.
        let query = Config::parse("trino://h?catalog=a&schema=b").unwrap();
        assert_eq!((query.catalog.as_deref(), query.schema.as_deref()), (Some("a"), Some("b")));
        let both = Config::parse("trino://h/x?catalog=a&schema=b").unwrap();
        assert_eq!((both.catalog.as_deref(), both.schema.as_deref()), (Some("x"), Some("b")));
        let encoded = Config::parse("trino://h/my%20catalog/s%2Fchema").unwrap();
        assert_eq!(encoded.catalog.as_deref(), Some("my catalog"));
        assert_eq!(encoded.schema.as_deref(), Some("s/chema"));
    }

    #[test]
    fn rejects_what_the_driver_cannot_honour() {
        assert_eq!(
            Config::parse("postgres://h").unwrap_err(),
            ConfigError::Scheme("postgres".into())
        );
        assert_eq!(
            Config::parse("trino://h/a/b/c").unwrap_err(),
            ConfigError::Path
        );
        assert_eq!(
            Config::parse("trino://h?bad-name=1").unwrap_err(),
            ConfigError::Property("bad-name".into())
        );
        assert!(matches!(
            Config::parse("trino://h?secure=maybe").unwrap_err(),
            ConfigError::Flag { name: "secure", .. }
        ));
        assert!(Config::parse("not a uri").is_err());
        assert_eq!(Config::parse("trino://").unwrap_err(), ConfigError::MissingHost);
    }

    #[test]
    fn a_password_never_travels_in_clear() {
        assert_eq!(
            Config::parse("trino://alice:pw@h:8080/hive").unwrap_err(),
            ConfigError::PasswordWithoutTls
        );
        assert!(Config::parse("trino://alice:pw@h/hive?secure=true").is_ok());
        assert!(Config::parse("https://alice:pw@h").is_ok());
        // No password, no TLS: fine (an unauthenticated server).
        assert!(Config::parse("trino://alice@h").is_ok());
    }

    #[test]
    fn tls_options_that_would_be_ignored_are_refused() {
        assert_eq!(
            Config::parse("trino://h?ca_cert=/etc/ca.pem").unwrap_err(),
            ConfigError::CaCertWithoutTls
        );
        assert_eq!(
            Config::parse("http://h?ca_cert=/etc/ca.pem").unwrap_err(),
            ConfigError::CaCertWithoutTls
        );
        assert_eq!(
            Config::parse("trino://h?ca_cert=/etc/ca.pem&secure=false").unwrap_err(),
            ConfigError::CaCertWithoutTls
        );
        assert!(Config::parse("trino://h?ca_cert=/etc/ca.pem&secure=true").is_ok());
        assert!(Config::parse("https://h?ca_cert=/etc/ca.pem").is_ok());
        assert_eq!(
            Config::parse("https://h?secure=false").unwrap_err(),
            ConfigError::HttpsWithoutTls
        );
        assert_eq!(
            Config::parse("https://h/hive?ssl=0").unwrap_err(),
            ConfigError::HttpsWithoutTls
        );
        assert!(Config::parse("https://h?secure=true").is_ok());
        assert!(Config::parse("trino://h?secure=false").is_ok());
        let error = BackendError::from(ConfigError::CaCertWithoutTls);
        assert_eq!(error.code.as_deref(), Some("connect.bad_request"));
    }

    #[test]
    fn secrets_never_reach_debug_output_or_errors() {
        let uri = "trino://alice:hunter2@h:8443/db?secure=maybe";
        let error = Config::parse(uri).unwrap_err();
        assert!(!error.to_string().contains("hunter2"), "{error}");
        let config = Config::parse("trino://alice:hunter2@h:8443/db?secure=true").unwrap();
        let shown = format!("{config:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("***") && shown.contains("alice"), "{shown}");
        let bad_port = Config::parse("trino://alice:hunter2@h:99999999/db").unwrap_err();
        assert!(!bad_port.to_string().contains("hunter2"), "{bad_port}");
        let refused = Config::parse("trino://alice:hunter2@h/db").unwrap_err();
        assert!(!refused.to_string().contains("hunter2"), "{refused}");
        let backend = BackendError::from(error);
        assert_eq!(backend.code.as_deref(), Some("connect.bad_request"));
        assert!(!backend.message.contains("hunter2"));
    }
}
