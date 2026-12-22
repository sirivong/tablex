//! The connection URI.
//!
//! ```text
//! kafka://[user[:password]@]host1[:port][,host2[:port]...][/][?parameter=value&...]
//! ```
//!
//! | part / parameter | meaning                                                                          |
//! |------------------|----------------------------------------------------------------------------------|
//! | `host`           | one or more bootstrap servers (`[::1]:9092` for an IPv6 address), port 9092       |
//! | `user`,`password`| the SASL credentials, percent-decoded (they need `sasl`)                          |
//! | `sasl`           | `plain`, `scram-sha-256` or `scram-sha-512`; none: no authentication              |
//! | `tls`            | `true`: TLS on rustls, `false` (default): plain TCP                               |
//! | `tls_verify`     | `full` (default: chain and host name), `ca` (chain only), `none`                  |
//! | `ca_cert`        | PEM file with the CA certificates to trust (default: the system's); needs `tls`   |
//! | `client_cert`, `client_key` | PEM files of the client certificate chain and its key (mutual TLS)     |
//! | `client_id`      | the client id the brokers log (default `tablex`)                                  |
//! | `show_internal`  | `true`: list `__consumer_offsets` and the other internal topics                   |
//! | `request_timeout`| seconds a request may take (default 30, 1 to 3600)                                |
//! | `connect_timeout`| seconds to reach a broker (default 10, 1 to 600)                                  |
//! | `route`          | `real-host:port>local-host:port`, repeatable: dial `local` where a broker says `real` (an SSH tunnel, a port forward); TLS still checks the certificate for `real` |
//!
//! Nothing else is accepted: an unknown parameter is an error, never ignored. The password is
//! never part of an error message and `Config` has no `Debug`. The user info is everything up to
//! the last `@` before the first `?`, so a password may hold a raw `/` (a `?` or `#` is written `%3F`, `%23`).

use engine_driver_kit::BackendError;
use percent_encoding::percent_decode_str;
use std::path::PathBuf;
use std::time::Duration;

pub(crate) const DEFAULT_PORT: u16 = 9092;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mechanism {
    Plain,
    Scram256,
    Scram512,
}

impl Mechanism {
    fn parse(value: &str) -> Option<Self> {
        Some(match value.to_ascii_lowercase().replace('_', "-").as_str() {
            "plain" => Self::Plain,
            "scram-sha-256" => Self::Scram256,
            "scram-sha-512" => Self::Scram512,
            _ => return None,
        })
    }

    /// The name the broker knows the mechanism by.
    pub(crate) fn wire_name(self) -> &'static str {
        match self {
            Self::Plain => "PLAIN",
            Self::Scram256 => "SCRAM-SHA-256",
            Self::Scram512 => "SCRAM-SHA-512",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verify {
    Full,
    Ca,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tls {
    pub ca_cert: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
    pub verify: Verify,
}

pub(crate) struct Sasl {
    pub mechanism: Mechanism,
    pub user: String,
    pub password: String,
}

/// `real` is what a broker advertises, `local` where to dial instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Route {
    pub real: (String, u16),
    pub local: (String, u16),
}

pub(crate) struct Config {
    /// Bootstrap servers, in the order given.
    pub brokers: Vec<(String, u16)>,
    pub sasl: Option<Sasl>,
    pub tls: Option<Tls>,
    pub client_id: String,
    pub show_internal: bool,
    pub request_timeout: Duration,
    pub connect_timeout: Duration,
    pub routes: Vec<Route>,
}

fn bad(message: impl Into<String>) -> BackendError {
    BackendError::with_code("connect.bad_uri", message)
}

fn decode(text: &str, what: &str) -> Result<String, BackendError> {
    percent_decode_str(text)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| bad(format!("the {what} is not valid UTF-8 after percent-decoding")))
}

fn flag(key: &str, value: &str) -> Result<bool, BackendError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(bad(format!("`{key}` is `true` or `false`"))),
    }
}

fn seconds(key: &str, value: &str, max: u64) -> Result<Duration, BackendError> {
    value
        .parse::<u64>()
        .ok()
        .filter(|seconds| (1..=max).contains(seconds))
        .map(Duration::from_secs)
        .ok_or_else(|| bad(format!("`{key}` is a number of seconds from 1 to {max}")))
}

/// `host[:port]` of the list, `[v6]:port` included.
pub(crate) fn parse_endpoint(text: &str) -> Result<(String, u16), BackendError> {
    let text = text.trim();
    let (host, port) = if let Some(rest) = text.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or_else(|| bad("an IPv6 address misses its `]`"))?;
        match after.strip_prefix(':') {
            Some(port) => (host, Some(port)),
            None if after.is_empty() => (host, None),
            // Not echoed: what is here may be a piece of a password with a raw `?` or `#`.
            None => return Err(bad("an IPv6 address in brackets is followed by `:port` or nothing")),
        }
    } else {
        match text.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, Some(port)),
            Some(_) => return Err(bad("an IPv6 address needs its brackets: `[::1]:9092`")),
            None => (text, None),
        }
    };
    if host.is_empty() {
        return Err(bad("a bootstrap server has no host name"));
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | '?' | '#')) {
        return Err(bad(format!("`{host}` is not a host name")));
    }
    let port = match port {
        None => DEFAULT_PORT,
        Some(port) => port
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| bad("the port of a server is not a number from 1 to 65535 (a `?` or `#` in a password is written %3F or %23)"))?,
    };
    Ok((host.to_owned(), port))
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, BackendError> {
        let rest = uri
            .strip_prefix("kafka://")
            .ok_or_else(|| bad("the URI does not start with kafka://"))?;
        // The query starts at the first `?` (a `?` in a password is written `%3F`), so an `@` in an option value is the value's.
        let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
        let (before_query, query) = match rest.split_once('?') {
            Some((before, query)) => (before, query),
            None => (rest, ""),
        };
        // Credentials end at the last `@` before the query: a password may hold a raw `/`.
        let (userinfo, authority) = match before_query.rfind('@') {
            Some(at) => (Some(&before_query[..at]), &before_query[at + 1..]),
            None => (None, before_query),
        };
        // With no `@` before the query, one in a parameter's name or after `#` is the end of a user info that a raw `?` or `#` cut:
        // said as such, without repeating what may be the password.
        if userinfo.is_none() && (fragment.contains('@') || query.split('&').any(|pair| pair.split('=').next().is_some_and(|name| name.contains('@')))) {
            return Err(bad("a `?` or `#` in a user name or password is written %3F or %23"));
        }
        let hosts = authority.split('/').next().unwrap_or_default();
        let brokers = hosts
            .split(',')
            .filter(|entry| !entry.trim().is_empty())
            .map(parse_endpoint)
            .collect::<Result<Vec<_>, _>>()?;
        if brokers.is_empty() {
            return Err(bad("give at least one bootstrap server: kafka://host:9092"));
        }
        let (user, password) = match userinfo {
            None => (None, None),
            Some(info) => match info.split_once(':') {
                Some((user, password)) => (Some(decode(user, "user name")?), Some(decode(password, "password")?)),
                None => (Some(decode(info, "user name")?), None),
            },
        };
        let mut config = Config {
            brokers,
            sasl: None,
            tls: None,
            client_id: "tablex".to_owned(),
            show_internal: false,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            routes: Vec::new(),
        };
        let mut mechanism = None;
        let (mut tls, mut verify) = (false, None);
        let (mut ca, mut cert, mut key) = (None, None, None);
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let name = decode(name, "parameter name")?.to_ascii_lowercase();
            let value = decode(value, "parameter value")?;
            match name.as_str() {
                "sasl" => {
                    mechanism = Some(Mechanism::parse(&value).ok_or_else(|| {
                        bad("`sasl` is `plain`, `scram-sha-256` or `scram-sha-512`")
                    })?)
                }
                "tls" => tls = flag("tls", &value)?,
                "tls_verify" => {
                    verify = Some(match value.to_ascii_lowercase().as_str() {
                        "full" => Verify::Full,
                        "ca" => Verify::Ca,
                        "none" | "false" => Verify::None,
                        _ => return Err(bad("`tls_verify` is `full`, `ca` or `none`")),
                    })
                }
                "ca_cert" => ca = Some(PathBuf::from(value)),
                "client_cert" => cert = Some(PathBuf::from(value)),
                "client_key" => key = Some(PathBuf::from(value)),
                "client_id" => {
                    if value.is_empty() || value.len() > 200 {
                        return Err(bad("`client_id` is 1 to 200 characters"));
                    }
                    config.client_id = value;
                }
                "show_internal" => config.show_internal = flag("show_internal", &value)?,
                "request_timeout" => config.request_timeout = seconds("request_timeout", &value, 3600)?,
                "connect_timeout" => config.connect_timeout = seconds("connect_timeout", &value, 600)?,
                "route" => {
                    let (real, local) = value
                        .split_once('>')
                        .ok_or_else(|| bad("`route` is `real-host:port>local-host:port`"))?;
                    config.routes.push(Route { real: parse_endpoint(real)?, local: parse_endpoint(local)? });
                }
                // With an `@` in the query this may be the rest of a password that a raw `?` cut: its name is not repeated.
                _ if query.contains('@') => {
                    return Err(bad("the query has a parameter a Kafka connection does not take (a `?` in a user name or password is written %3F)"))
                }
                other => return Err(bad(format!("`{other}` is not a parameter of a Kafka connection"))),
            }
        }
        // Asking how to check a certificate and getting plain text would be a surprise.
        if !tls && (ca.is_some() || cert.is_some() || key.is_some() || verify.is_some()) {
            return Err(bad("`tls_verify`, `ca_cert`, `client_cert` and `client_key` need `tls=true`"));
        }
        if cert.is_some() != key.is_some() {
            return Err(bad("`client_cert` and `client_key` go together"));
        }
        if tls {
            config.tls = Some(Tls { ca_cert: ca, client_cert: cert, client_key: key, verify: verify.unwrap_or(Verify::Full) });
        }
        match (mechanism, user, password) {
            (Some(mechanism), Some(user), Some(password)) if !user.is_empty() => {
                config.sasl = Some(Sasl { mechanism, user, password });
            }
            (Some(_), _, _) => return Err(bad("`sasl` needs a user name and a password")),
            (None, None, None) => {}
            (None, _, _) => return Err(bad("a user name and a password need `sasl=plain`, `scram-sha-256` or `scram-sha-512`")),
        }
        Ok(config)
    }

    /// Where to dial a broker that advertises `host:port`: a route's local address, else itself.
    pub(crate) fn dial(&self, host: &str, port: u16) -> (String, u16) {
        self.routes
            .iter()
            .find(|route| route.real.1 == port && route.real.0.eq_ignore_ascii_case(host))
            .map_or_else(|| (host.to_owned(), port), |route| route.local.clone())
    }

    /// The broker a bootstrap entry stands for: the real address of the route whose local address it is (a tunnel's forward), else
    /// itself. Opened under that name, the dial goes through the route and TLS is checked against the broker's own name, not
    /// against `127.0.0.1`.
    pub(crate) fn bootstrap_name(&self, host: &str, port: u16) -> (String, u16) {
        self.routes
            .iter()
            .find(|route| route.local.1 == port && route.local.0.eq_ignore_ascii_case(host))
            .map_or_else(|| (host.to_owned(), port), |route| route.real.clone())
    }

    /// Whether the routes name every broker that is dialled through one (a tunnel): a broker that
    /// is not routed while routes exist would be dialled directly, outside the tunnel.
    pub(crate) fn routed(&self) -> bool {
        !self.routes.is_empty()
    }

    pub(crate) fn is_routed(&self, host: &str, port: u16) -> bool {
        self.routes
            .iter()
            .any(|route| route.real.1 == port && route.real.0.eq_ignore_ascii_case(host))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(uri: &str) -> Config {
        Config::parse(uri).unwrap_or_else(|error| panic!("{uri}: {}", error.message))
    }

    fn refused(uri: &str) -> String {
        match Config::parse(uri) {
            Ok(_) => panic!("{uri} was accepted"),
            Err(error) => {
                assert_eq!(error.code.as_deref(), Some("connect.bad_uri"));
                error.message
            }
        }
    }

    #[test]
    fn bootstrap_servers_default_to_port_9092_and_keep_their_order() {
        let config = parse("kafka://a.example,b.example:9093,[::1]:9094/?client_id=tx");
        assert_eq!(
            config.brokers,
            [("a.example".into(), 9092), ("b.example".into(), 9093), ("::1".into(), 9094)]
        );
        assert_eq!(config.client_id, "tx");
        assert!(config.sasl.is_none() && config.tls.is_none() && !config.show_internal);
        assert_eq!(parse("kafka://h").brokers, [("h".into(), 9092)]);
    }

    #[test]
    fn credentials_need_a_mechanism_and_a_mechanism_needs_credentials() {
        let config = parse("kafka://alice:p%40ss/w%3Frd@h:9092?sasl=SCRAM_SHA_512");
        let sasl = config.sasl.unwrap();
        assert_eq!((sasl.mechanism, sasl.user.as_str(), sasl.password.as_str()), (Mechanism::Scram512, "alice", "p@ss/w?rd"));
        assert_eq!(config.brokers, [("h".into(), 9092)]);
        // An `@` in an option value is the value's, not the end of the user info.
        let config = parse("kafka://h:9092/?client_id=a%40b&ca_cert=/x@y&tls=true");
        assert!(config.sasl.is_none() && config.client_id == "a@b");
        assert_eq!(config.brokers, [("h".into(), 9092)]);
        assert!(refused("kafka://alice:x@h").contains("sasl"));
        assert!(refused("kafka://h?sasl=plain").contains("user name"));
        assert!(refused("kafka://alice@h?sasl=plain").contains("password"));
        assert!(refused("kafka://a:b@h?sasl=gssapi").contains("scram-sha-256"));
    }

    #[test]
    fn tls_options_need_tls_and_certificates_come_in_pairs() {
        let config = parse("kafka://h?tls=true&tls_verify=ca&ca_cert=/etc/ca.pem&client_cert=/c.pem&client_key=/k.pem");
        let tls = config.tls.unwrap();
        assert_eq!(tls.verify, Verify::Ca);
        assert_eq!(tls.ca_cert.as_deref(), Some(std::path::Path::new("/etc/ca.pem")));
        assert!(refused("kafka://h?ca_cert=/x").contains("tls=true"));
        assert!(refused("kafka://h?tls_verify=full").contains("tls=true"));
        assert!(refused("kafka://h?tls=false&tls_verify=ca").contains("tls=true"));
        assert!(refused("kafka://h?tls=true&client_cert=/x").contains("go together"));
        assert!(refused("kafka://h?tls=true&tls_verify=sometimes").contains("full"));
        assert_eq!(parse("kafka://h?tls=true").tls.unwrap().verify, Verify::Full);
    }

    #[test]
    fn a_password_with_a_raw_question_mark_or_hash_is_refused_without_repeating_it() {
        for uri in [
            "kafka://u:sec?ret@h?sasl=plain",
            "kafka://u:sec#ret@h?sasl=plain",
            "kafka://u:12?secret&more@h",
            "kafka://u:12#secret@h",
            "kafka://u:se?cret@h",
            "kafka://u:12?sec=ret@h",
            "kafka://u:p@ss?sec=ret@h",
        ] {
            let message = refused(uri);
            assert!(message.contains("%3F"), "{uri}: {message}");
            for piece in ["sec", "ret", "cret"] {
                assert!(!message.contains(&format!("`{piece}")), "{uri}: {message}");
            }
        }
        // An `@` in an option value is still the value's.
        assert_eq!(parse("kafka://h?client_id=a@b").client_id, "a@b");
    }

    #[test]
    fn unknown_parameters_and_bad_values_are_errors() {
        assert!(refused("kafka://h?acks=all").contains("acks"));
        assert!(refused("kafka://h?request_timeout=0").contains("request_timeout"));
        assert!(refused("kafka://h?show_internal=maybe").contains("show_internal"));
        assert!(refused("kafka://").contains("bootstrap"));
        assert!(refused("kafka://h:0").contains("port"));
        assert!(refused("kafka://h:99999").contains("port"));
        assert!(refused("redis://h").contains("kafka://"));
        assert!(refused("kafka://::1:9092").contains("brackets"));
    }

    #[test]
    fn a_route_sends_the_dial_to_a_local_address_and_leaves_other_brokers_alone() {
        let config = parse("kafka://127.0.0.1:50001?route=broker-1.internal:9092>127.0.0.1:50001&route=broker-2.internal:9092>127.0.0.1:50002");
        assert_eq!(config.dial("BROKER-2.internal", 9092), ("127.0.0.1".into(), 50002));
        assert_eq!(config.dial("other", 9092), ("other".into(), 9092));
        assert!(config.routed() && config.is_routed("broker-1.internal", 9092) && !config.is_routed("other", 9092));
        assert!(refused("kafka://h?route=a:1").contains("route"));
        // A bootstrap entry that is the local side of a route stands for the broker behind it.
        assert_eq!(config.bootstrap_name("127.0.0.1", 50002), ("broker-2.internal".into(), 9092));
        assert_eq!(config.bootstrap_name("127.0.0.1", 50001), ("broker-1.internal".into(), 9092));
        assert_eq!(config.bootstrap_name("elsewhere", 1), ("elsewhere".into(), 1));
    }
}
