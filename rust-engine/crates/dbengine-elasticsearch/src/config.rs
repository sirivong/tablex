//! Connection URI parsing:
//! `elasticsearch://user:pass@host:9200/?secure=true&ca_cert=/path/ca.pem` (`opensearch://` is the
//! same, for an OpenSearch cluster).
//!
//! * `secure=true` (or `ssl=true`) selects TLS; the default port is 9200 either way.
//! * A path is a prefix the cluster is served under (a reverse proxy: `elasticsearch://h/search`).
//! * Authentication is HTTP Basic (`user:pass@`) or an API key (`api_key=<encoded>`, the `encoded`
//!   value Elasticsearch returns, or `id:key`, which is encoded here), never both. A password or an
//!   API key is sent only over TLS: a URI with one and no `secure=true` is refused instead of
//!   putting the secret on the wire in clear. A password needs a user name (`:pw@host` is refused:
//!   it would silently connect without credentials).
//! * `ca_cert=<path>` trusts exactly the certificates of that PEM (or DER) file instead of the
//!   bundled web roots (a development cluster's self-signed CA). `tls_verify=false` accepts any
//!   certificate (no protection against an impostor: for a throw-away cluster only). Either one
//!   without TLS is refused, as are both together (neither is silently dropped).
//! * `system_indices=true` lists the dot indices (`.kibana`, `.security-7` ...) in the navigator
//!   without a filter naming them; by default they are hidden.
//!
//! Neither [`Config`]'s `Debug` output nor any error message contains a password or an API key.

use engine_driver_kit::BackendError;
use percent_encoding::percent_decode_str;
use std::fmt;
use std::path::PathBuf;
use url::Url;

const DEFAULT_PORT: u16 = 9200;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Config {
    pub secure: bool,
    /// Host as it appears in a URL (IPv6 literals keep their brackets).
    pub host: String,
    pub port: u16,
    /// The path the cluster is served under, without a trailing slash (`""` or `"/search"`).
    pub prefix: String,
    pub user: Option<String>,
    pub password: Option<String>,
    /// The base64 an `Authorization: ApiKey` header carries.
    pub api_key: Option<String>,
    pub ca_cert: Option<PathBuf>,
    pub tls_verify: bool,
    pub system_indices: bool,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("secure", &self.secure)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("prefix", &self.prefix)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("ca_cert", &self.ca_cert)
            .field("tls_verify", &self.tls_verify)
            .field("system_indices", &self.system_indices)
            .finish()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConfigError {
    Invalid(String),
    Scheme(String),
    MissingHost,
    Flag { name: &'static str },
    Option(String),
    SecretWithoutTls,
    TwoCredentials,
    PasswordWithoutUser,
    CaCertWithoutTls,
    VerifyWithoutTls,
    CaCertAndNoVerify,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "invalid Elasticsearch URI: {reason}"),
            Self::Scheme(scheme) => write!(
                f,
                "unsupported URI scheme `{scheme}` (use elasticsearch:// or opensearch://)"
            ),
            Self::MissingHost => f.write_str("the Elasticsearch URI has no host"),
            Self::Flag { name } => write!(f, "`{name}` must be true or false"),
            Self::Option(name) => write!(
                f,
                "unknown URI option `{name}` (known: secure, ssl, ca_cert, tls_verify, api_key, system_indices)"
            ),
            Self::SecretWithoutTls => f.write_str(
                "a password or an API key is sent only over TLS: add secure=true",
            ),
            Self::TwoCredentials => {
                f.write_str("use either a user and password or an API key, not both")
            }
            Self::PasswordWithoutUser => f.write_str(
                "the URI has a password but no user name: add the user before the colon, or drop the password",
            ),
            Self::CaCertWithoutTls => {
                f.write_str("ca_cert applies to TLS only: add secure=true, or drop ca_cert")
            }
            Self::VerifyWithoutTls => {
                f.write_str("tls_verify applies to TLS only: add secure=true, or drop tls_verify")
            }
            Self::CaCertAndNoVerify => f.write_str(
                "ca_cert and tls_verify=false contradict each other: the CA is not used when nothing is verified",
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
        // The error names the option, never the value: it may be a secret put in the wrong place.
        _ => Err(ConfigError::Flag { name }),
    }
}

/// `~/ca.pem` -> `<home dir>/ca.pem` (`$HOME` on Unix, the profile on Windows).
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

/// The base64 of an API key: the `encoded` value as given, or `id:key` encoded here.
fn api_key_token(value: &str) -> String {
    use base64::Engine as _;
    if value.contains(':') {
        base64::engine::general_purpose::STANDARD.encode(value)
    } else {
        value.to_owned()
    }
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, ConfigError> {
        let url =
            Url::parse(uri.trim()).map_err(|error| ConfigError::Invalid(error.to_string()))?;
        match url.scheme() {
            "elasticsearch" | "opensearch" => {}
            other => return Err(ConfigError::Scheme(other.to_owned())),
        }
        let host = url
            .host_str()
            .filter(|host| !host.is_empty())
            .ok_or(ConfigError::MissingHost)?
            .to_owned();
        let mut secure = false;
        let mut ca_cert = None;
        let mut tls_verify = None;
        let mut api_key = None;
        let mut system_indices = false;
        for (name, value) in url.query_pairs() {
            match name.as_ref() {
                "secure" => secure = parse_flag("secure", &value)?,
                "ssl" => secure = parse_flag("ssl", &value)?,
                "tls_verify" => tls_verify = Some(parse_flag("tls_verify", &value)?),
                "system_indices" => system_indices = parse_flag("system_indices", &value)?,
                "ca_cert" if !value.is_empty() => ca_cert = Some(expand_home(&value)),
                "api_key" if !value.is_empty() => api_key = Some(api_key_token(value.trim())),
                "ca_cert" | "api_key" => {}
                other => return Err(ConfigError::Option(other.to_owned())),
            }
        }
        if ca_cert.is_some() && !secure {
            return Err(ConfigError::CaCertWithoutTls);
        }
        if tls_verify.is_some() && !secure {
            return Err(ConfigError::VerifyWithoutTls);
        }
        if ca_cert.is_some() && tls_verify == Some(false) {
            return Err(ConfigError::CaCertAndNoVerify);
        }
        let user = Some(decode(url.username())).filter(|user| !user.is_empty());
        let password = url
            .password()
            .map(decode)
            .filter(|password| !password.is_empty());
        if api_key.is_some() && (user.is_some() || password.is_some()) {
            return Err(ConfigError::TwoCredentials);
        }
        // A password with no user would send no credentials at all.
        if password.is_some() && user.is_none() {
            return Err(ConfigError::PasswordWithoutUser);
        }
        if (password.is_some() || api_key.is_some()) && !secure {
            return Err(ConfigError::SecretWithoutTls);
        }
        Ok(Self {
            secure,
            host,
            port: url.port().unwrap_or(DEFAULT_PORT),
            prefix: url.path().trim_end_matches('/').to_owned(),
            user,
            password,
            api_key,
            ca_cert,
            tls_verify: tls_verify.unwrap_or(true),
            system_indices,
        })
    }

    /// `http(s)://host:port[/prefix]` (no trailing slash).
    pub(crate) fn base_url(&self) -> String {
        format!(
            "{}://{}:{}{}",
            if self.secure { "https" } else { "http" },
            self.host,
            self.port,
            self.prefix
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
            "elasticsearch://alice:s%3Acr%40t@es.example.com:9243/search/?secure=true&ca_cert=/etc/ca.pem&system_indices=1",
        )
        .unwrap();
        assert!(config.secure && config.system_indices && config.tls_verify);
        assert_eq!(config.base_url(), "https://es.example.com:9243/search");
        assert_eq!(config.user.as_deref(), Some("alice"));
        assert_eq!(config.password.as_deref(), Some("s:cr@t"));
        assert_eq!(config.ca_cert, Some(PathBuf::from("/etc/ca.pem")));
        assert_eq!(config.api_key, None);
    }

    #[test]
    fn defaults_follow_elasticsearch() {
        let plain = Config::parse("elasticsearch://localhost").unwrap();
        assert_eq!(plain.base_url(), "http://localhost:9200");
        assert_eq!((plain.user, plain.password, plain.api_key), (None, None, None));
        assert!(!plain.system_indices);
        let tls = Config::parse("opensearch://[::1]?ssl=1").unwrap();
        assert_eq!(tls.base_url(), "https://[::1]:9200");
        assert!(tls.tls_verify);
    }

    #[test]
    fn an_api_key_is_the_encoded_value_or_id_and_key() {
        let encoded = Config::parse("elasticsearch://h?secure=true&api_key=aWQ6a2V5").unwrap();
        assert_eq!(encoded.api_key.as_deref(), Some("aWQ6a2V5"));
        let pair = Config::parse("elasticsearch://h?secure=true&api_key=id:key").unwrap();
        assert_eq!(pair.api_key.as_deref(), Some("aWQ6a2V5"));
        assert_eq!(
            Config::parse("elasticsearch://u:p@h?secure=true&api_key=aWQ6a2V5").unwrap_err(),
            ConfigError::TwoCredentials
        );
    }

    #[test]
    fn rejects_what_the_driver_cannot_honour() {
        assert_eq!(
            Config::parse("postgres://h").unwrap_err(),
            ConfigError::Scheme("postgres".into())
        );
        assert_eq!(
            Config::parse("elasticsearch://h?bad_name=1").unwrap_err(),
            ConfigError::Option("bad_name".into())
        );
        assert!(matches!(
            Config::parse("elasticsearch://h?secure=maybe").unwrap_err(),
            ConfigError::Flag { name: "secure", .. }
        ));
        assert!(Config::parse("not a uri").is_err());
        assert_eq!(
            Config::parse("elasticsearch://").unwrap_err(),
            ConfigError::MissingHost
        );
    }

    #[test]
    fn a_secret_never_travels_in_clear() {
        assert_eq!(
            Config::parse("elasticsearch://alice:pw@h:9200").unwrap_err(),
            ConfigError::SecretWithoutTls
        );
        assert_eq!(
            Config::parse("elasticsearch://h?api_key=abc").unwrap_err(),
            ConfigError::SecretWithoutTls
        );
        assert!(Config::parse("elasticsearch://alice:pw@h?secure=true").is_ok());
        // No secret, no TLS: an open development cluster.
        assert!(Config::parse("elasticsearch://alice@h").is_ok());
    }

    #[test]
    fn a_password_without_a_user_is_refused_without_echoing_it() {
        let error = Config::parse("elasticsearch://:hunter2@h?secure=true").unwrap_err();
        assert_eq!(error, ConfigError::PasswordWithoutUser);
        assert!(!error.to_string().contains("hunter2"));
        assert_eq!(
            Config::parse("elasticsearch://:hunter2@h").unwrap_err(),
            ConfigError::PasswordWithoutUser
        );
        // A user with no password stays an open-cluster URI.
        assert!(Config::parse("elasticsearch://alice:@h").is_ok());
    }

    #[test]
    fn tls_options_that_would_be_ignored_are_refused() {
        assert_eq!(
            Config::parse("elasticsearch://h?ca_cert=/etc/ca.pem").unwrap_err(),
            ConfigError::CaCertWithoutTls
        );
        assert_eq!(
            Config::parse("elasticsearch://h?tls_verify=false").unwrap_err(),
            ConfigError::VerifyWithoutTls
        );
        assert_eq!(
            Config::parse("elasticsearch://h?secure=true&ca_cert=/c.pem&tls_verify=false")
                .unwrap_err(),
            ConfigError::CaCertAndNoVerify
        );
        let skip = Config::parse("elasticsearch://h?secure=true&tls_verify=false").unwrap();
        assert!(!skip.tls_verify);
        let error = BackendError::from(ConfigError::CaCertWithoutTls);
        assert_eq!(error.code.as_deref(), Some("connect.bad_request"));
    }

    #[test]
    fn secrets_never_reach_debug_output_or_errors() {
        let uri = "elasticsearch://alice:hunter2@h:9200?secure=maybe";
        let error = Config::parse(uri).unwrap_err();
        assert!(!error.to_string().contains("hunter2"), "{error}");
        let config = Config::parse("elasticsearch://alice:hunter2@h:9200?secure=true").unwrap();
        let shown = format!("{config:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("***") && shown.contains("alice"), "{shown}");
        let keyed = Config::parse("elasticsearch://h?secure=true&api_key=SECRETKEY").unwrap();
        assert!(!format!("{keyed:?}").contains("SECRETKEY"));
        // A secret in a misspelled option, a bad flag or a bad port is not echoed.
        for uri in [
            "elasticsearch://h?api_ky=SECRETKEY",
            "elasticsearch://h?secure=SECRETKEY",
            "elasticsearch://alice:hunter2@h:99999999",
            "elasticsearch://alice:hunter2@h?ca_cert=/x",
            "elasticsearch://alice:hunter2@h",
        ] {
            let message = Config::parse(uri).unwrap_err().to_string();
            assert!(!message.contains("hunter2") && !message.contains("SECRETKEY"), "{message}");
        }
        let backend = BackendError::from(error);
        assert_eq!(backend.code.as_deref(), Some("connect.bad_request"));
        assert!(!backend.message.contains("hunter2"));
    }
}
