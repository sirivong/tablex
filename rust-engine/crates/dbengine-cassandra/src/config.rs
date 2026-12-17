//! The connection URI.
//!
//! ```text
//! cassandra://user[:password]@host1[:port][,host2[:port]...][/keyspace][?parameter=value&...]
//! ```
//!
//! | part / parameter     | meaning                                                                       |
//! |----------------------|-------------------------------------------------------------------------------|
//! | `host`               | one or more contact points (`[::1]:9042` for an IPv6 address), port 9042      |
//! | `user`, `password`   | PasswordAuthenticator credentials, percent-decoded; a password needs a user   |
//! | `/keyspace`          | the keyspace statements run in until a tab names another (case-sensitive)     |
//! | `datacenter`         | the local datacenter the coordinators are chosen from                         |
//! | `consistency`        | `any`, `one`, `two`, `three`, `quorum`, `all`, `local_quorum` (default), `each_quorum`, `local_one` |
//! | `serial_consistency` | `serial` or `local_serial` (conditional statements only; default: the driver's) |
//! | `tls`                | `true`: TLS on rustls, `false` (default): none                                |
//! | `tls_verify`         | `full` (default: chain and the node's IP address), `ca` (chain only), `none`  |
//! | `ca_cert`            | PEM file with the CA certificates to trust (default: the system's); needs `tls` |
//! | `page_size`          | rows the server sends per round trip (default 1000, 1 to 100000)              |
//! | `request_timeout`    | seconds a statement may take (default 30, 1 to 3600)                          |
//! | `connect_timeout`    | seconds to reach a node (default 10, 1 to 600)                                |
//! | `discovery`          | `false`: use only the contact points (every node address the cluster reports is mapped to the one contact point: a port forward, an SSH tunnel, Docker); default `true`, except for a single loopback contact point |
//!
//! Nothing else is accepted: an unknown parameter is an error, never ignored. The password is
//! sent as the server's authenticator asks for it, over TLS when `tls=true` and over plain TCP
//! otherwise (as the PostgreSQL and MySQL drivers do); it is never logged and never part of an
//! error message. `Config` has no `Debug` for the same reason. The user info is everything up to the
//! last `@` of the URI, so a password may hold a raw `/`, `?` or `#`; an `@` in a parameter value
//! is written `%40`.

use engine_driver_kit::BackendError;
use percent_encoding::percent_decode_str;
use std::path::PathBuf;
use std::time::Duration;

pub(crate) const DEFAULT_PORT: u16 = 9042;
pub(crate) const DEFAULT_PAGE_SIZE: i32 = 1000;
const MAX_PAGE_SIZE: i32 = 100_000;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A CQL consistency level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Any,
    One,
    Two,
    Three,
    Quorum,
    All,
    LocalQuorum,
    EachQuorum,
    LocalOne,
}

impl Level {
    fn parse(value: &str) -> Option<Self> {
        Some(match value.to_ascii_lowercase().replace('-', "_").as_str() {
            "any" => Self::Any,
            "one" => Self::One,
            "two" => Self::Two,
            "three" => Self::Three,
            "quorum" => Self::Quorum,
            "all" => Self::All,
            "local_quorum" => Self::LocalQuorum,
            "each_quorum" => Self::EachQuorum,
            "local_one" => Self::LocalOne,
            _ => return None,
        })
    }

    pub(crate) fn driver(self) -> scylla::statement::Consistency {
        use scylla::statement::Consistency as C;
        match self {
            Self::Any => C::Any,
            Self::One => C::One,
            Self::Two => C::Two,
            Self::Three => C::Three,
            Self::Quorum => C::Quorum,
            Self::All => C::All,
            Self::LocalQuorum => C::LocalQuorum,
            Self::EachQuorum => C::EachQuorum,
            Self::LocalOne => C::LocalOne,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Serial {
    Serial,
    LocalSerial,
}

impl Serial {
    pub(crate) fn driver(self) -> scylla::statement::SerialConsistency {
        match self {
            Self::Serial => scylla::statement::SerialConsistency::Serial,
            Self::LocalSerial => scylla::statement::SerialConsistency::LocalSerial,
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
    pub verify: Verify,
}

pub(crate) struct Config {
    /// Contact points, in the order given.
    pub hosts: Vec<(String, u16)>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub keyspace: Option<String>,
    pub datacenter: Option<String>,
    pub consistency: Level,
    pub serial: Option<Serial>,
    pub tls: Option<Tls>,
    pub page_size: i32,
    pub request_timeout: Duration,
    pub connect_timeout: Duration,
    /// Map every node address the cluster reports to the contact point (see the module docs).
    pub pinned: bool,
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

/// `host`, `host:port` or `[v6]`, `[v6]:port`.
fn parse_host(text: &str) -> Result<(String, u16), BackendError> {
    let (host, port) = if let Some(rest) = text.strip_prefix('[') {
        let (address, after) = rest
            .split_once(']')
            .ok_or_else(|| bad("an IPv6 address is missing its closing `]`"))?;
        let port = match after {
            "" => None,
            after => Some(after.strip_prefix(':').ok_or_else(|| bad("expected `:port` after `]`"))?),
        };
        (address, port)
    } else {
        match text.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (text, None),
        }
    };
    if host.is_empty() {
        return Err(bad("a contact point has no host name"));
    }
    if host.bytes().any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control() || byte == b'/') {
        return Err(bad("a host name holds a character a host name cannot"));
    }
    let port = match port {
        None => DEFAULT_PORT,
        Some(port) => port
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| bad("a port is a whole number from 1 to 65535"))?,
    };
    Ok((host.to_owned(), port))
}

fn flag(name: &str, value: &str) -> Result<bool, BackendError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(bad(format!("`{name}` takes true or false"))),
    }
}

fn bounded(name: &str, value: &str, min: u64, max: u64) -> Result<u64, BackendError> {
    value
        .parse::<u64>()
        .ok()
        .filter(|number| (min..=max).contains(number))
        .ok_or_else(|| bad(format!("`{name}` takes a whole number from {min} to {max}")))
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, BackendError> {
        let rest = uri
            .strip_prefix("cassandra://")
            .ok_or_else(|| bad("the URI must start with cassandra://"))?;
        // The user info ends at the LAST `@` of the whole text, before `/`, `?` or `#` are looked for:
        // a password with a raw `/` or `?` in it must not be cut in two (and half of it echoed in
        // an error). An `@` in a parameter value has to be written `%40`.
        let (userinfo, rest) = match rest.rsplit_once('@') {
            Some((userinfo, rest)) => (Some(userinfo), rest),
            None => (None, rest),
        };
        let (before_query, query) = match rest.split_once('?') {
            Some((before, query)) => (before, Some(query)),
            None => (rest, None),
        };
        let (hosts, path) = match before_query.split_once('/') {
            Some((hosts, path)) => (hosts, path),
            None => (before_query, ""),
        };
        let (user, password) = match userinfo {
            None => (None, None),
            Some(userinfo) => match userinfo.split_once(':') {
                Some((user, password)) => (Some(decode(user, "user")?), Some(decode(password, "password")?)),
                None => (Some(decode(userinfo, "user")?), None),
            },
        };
        let user = user.filter(|user| !user.is_empty());
        if password.is_some() && user.is_none() {
            return Err(bad("a password needs a user name"));
        }
        let hosts = hosts
            .split(',')
            .map(parse_host)
            .collect::<Result<Vec<_>, _>>()?;
        let keyspace = match path {
            "" => None,
            path if path.contains('/') => return Err(bad("the path is one keyspace name")),
            path => Some(decode(path, "keyspace")?),
        };
        if keyspace.as_deref().is_some_and(|keyspace| keyspace.is_empty() || keyspace.len() > 48) {
            return Err(bad("a keyspace name has 1 to 48 characters"));
        }
        let mut config = Self {
            pinned: hosts.len() == 1 && is_loopback(&hosts[0].0),
            hosts,
            user,
            password,
            keyspace,
            datacenter: None,
            consistency: Level::LocalQuorum,
            serial: None,
            tls: None,
            page_size: DEFAULT_PAGE_SIZE,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        };
        let mut tls = false;
        let mut verify: Option<Verify> = None;
        let mut ca_cert: Option<PathBuf> = None;
        let mut seen: Vec<String> = Vec::new();
        for pair in query.into_iter().flat_map(|query| query.split('&')).filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let name = decode(name, "parameter name")?.to_ascii_lowercase();
            let value = decode(value, "parameter value")?;
            if seen.contains(&name) {
                return Err(bad(format!("`{name}` is given twice")));
            }
            match name.as_str() {
                "datacenter" => {
                    config.datacenter = Some(value).filter(|value| !value.is_empty());
                }
                "consistency" => {
                    config.consistency = Level::parse(&value)
                        .ok_or_else(|| bad(format!("`consistency` is not a consistency level: `{value}`")))?;
                }
                "serial_consistency" => {
                    config.serial = Some(match value.to_ascii_lowercase().replace('-', "_").as_str() {
                        "serial" => Serial::Serial,
                        "local_serial" => Serial::LocalSerial,
                        _ => return Err(bad("`serial_consistency` takes serial or local_serial")),
                    });
                }
                "tls" => tls = flag("tls", &value)?,
                "tls_verify" => {
                    verify = Some(match value.to_ascii_lowercase().as_str() {
                        "full" => Verify::Full,
                        "ca" => Verify::Ca,
                        "none" => Verify::None,
                        _ => return Err(bad("`tls_verify` takes full, ca or none")),
                    });
                }
                "ca_cert" => ca_cert = Some(PathBuf::from(value)).filter(|path| !path.as_os_str().is_empty()),
                "page_size" => {
                    config.page_size = bounded("page_size", &value, 1, MAX_PAGE_SIZE as u64)? as i32;
                }
                "request_timeout" => {
                    config.request_timeout = Duration::from_secs(bounded("request_timeout", &value, 1, 3600)?);
                }
                "connect_timeout" => {
                    config.connect_timeout = Duration::from_secs(bounded("connect_timeout", &value, 1, 600)?);
                }
                "discovery" => config.pinned = !flag("discovery", &value)?,
                other => return Err(bad(format!("`{other}` is not a connection parameter"))),
            }
            seen.push(name);
        }
        if !tls && (ca_cert.is_some() || verify.is_some()) {
            return Err(bad("`ca_cert` and `tls_verify` need tls=true"));
        }
        if tls {
            config.tls = Some(Tls {
                ca_cert,
                verify: verify.unwrap_or(Verify::Full),
            });
        }
        Ok(config)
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
            Err(error) => {
                assert_eq!(error.code.as_deref(), Some("connect.bad_uri"), "{uri}");
                error.message
            }
            Ok(_) => panic!("{uri} was accepted"),
        }
    }

    #[test]
    fn a_bare_host_gets_the_defaults() {
        let config = parse("cassandra://db.example.net");
        assert_eq!(config.hosts, [("db.example.net".to_owned(), 9042)]);
        assert!(config.user.is_none() && config.password.is_none() && config.keyspace.is_none());
        assert_eq!(config.consistency, Level::LocalQuorum);
        assert_eq!(config.page_size, 1000);
        assert_eq!(config.request_timeout, Duration::from_secs(30));
        assert!(config.tls.is_none() && config.serial.is_none() && config.datacenter.is_none());
        // A remote contact point is a cluster to discover.
        assert!(!config.pinned);
    }

    #[test]
    fn credentials_hosts_and_keyspace_are_percent_decoded() {
        let config = parse("cassandra://me%40corp:p%3Aw%2Fd%40@h1:9043,h2,[::1]:19042/My%20Space");
        assert_eq!(config.user.as_deref(), Some("me@corp"));
        assert_eq!(config.password.as_deref(), Some("p:w/d@"));
        assert_eq!(
            config.hosts,
            [("h1".to_owned(), 9043), ("h2".to_owned(), 9042), ("::1".to_owned(), 19042)]
        );
        assert_eq!(config.keyspace.as_deref(), Some("My Space"));
        let config = parse("cassandra://reader@h/ks");
        assert_eq!(config.user.as_deref(), Some("reader"));
        assert!(config.password.is_none());
    }

    #[test]
    fn parameters_are_read_and_checked() {
        let config = parse(
            "cassandra://u:p@h/ks?datacenter=dc1&consistency=QUORUM&serial_consistency=local-serial\
             &tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fca.pem&page_size=250&request_timeout=5&connect_timeout=2&discovery=false",
        );
        assert_eq!(config.datacenter.as_deref(), Some("dc1"));
        assert_eq!(config.consistency, Level::Quorum);
        assert_eq!(config.serial, Some(Serial::LocalSerial));
        assert_eq!(
            config.tls,
            Some(Tls { ca_cert: Some(PathBuf::from("/etc/ca.pem")), verify: Verify::Ca })
        );
        assert_eq!(config.page_size, 250);
        assert_eq!(config.request_timeout, Duration::from_secs(5));
        assert_eq!(config.connect_timeout, Duration::from_secs(2));
        assert!(config.pinned);
        let config = parse("cassandra://h?tls=true");
        assert_eq!(config.tls, Some(Tls { ca_cert: None, verify: Verify::Full }));
        assert!(parse("cassandra://h?tls=false").tls.is_none());
    }

    #[test]
    fn a_single_loopback_contact_point_pins_the_cluster_unless_told_otherwise() {
        assert!(parse("cassandra://127.0.0.1:19042").pinned);
        assert!(parse("cassandra://localhost").pinned);
        assert!(parse("cassandra://[::1]").pinned);
        assert!(!parse("cassandra://127.0.0.1:19042?discovery=true").pinned);
        assert!(!parse("cassandra://127.0.0.1,127.0.0.2").pinned);
        assert!(parse("cassandra://db.example.net?discovery=false").pinned);
    }

    #[test]
    fn bad_uris_are_refused_without_echoing_the_password() {
        assert!(refused("postgres://h").contains("cassandra://"));
        assert!(refused("cassandra://").contains("host"));
        assert!(refused("cassandra://h:0").contains("port"));
        assert!(refused("cassandra://h:70000").contains("port"));
        assert!(refused("cassandra://h,/ks").contains("host"));
        assert!(refused("cassandra://:secret@h").contains("user"));
        assert!(refused("cassandra://[::1/ks").contains("]"));
        assert!(refused("cassandra://h/a/b").contains("one keyspace"));
        assert!(refused("cassandra://h?bogus=1").contains("bogus"));
        assert!(refused("cassandra://h?consistency=sometimes").contains("consistency"));
        assert!(refused("cassandra://h?serial_consistency=one").contains("serial"));
        assert!(refused("cassandra://h?page_size=0").contains("page_size"));
        assert!(refused("cassandra://h?page_size=100001").contains("page_size"));
        assert!(refused("cassandra://h?request_timeout=0").contains("request_timeout"));
        assert!(refused("cassandra://h?tls=maybe").contains("tls"));
        assert!(refused("cassandra://h?tls=true&consistency=one&consistency=all").contains("twice"));
        // A TLS setting without TLS would be silently dropped: refused.
        assert!(refused("cassandra://h?ca_cert=%2Fca.pem").contains("tls=true"));
        assert!(refused("cassandra://h?tls_verify=none").contains("tls=true"));
        for uri in ["cassandra://u:topsecret@h?bogus=1", "cassandra://u:topsecret@h:x", "cassandra://u:topsecret@h?page_size=0"] {
            assert!(!refused(uri).contains("topsecret"), "{uri}");
        }
    }

    #[test]
    fn a_password_may_hold_a_raw_slash_question_mark_or_hash() {
        for password in ["pa/ss", "a?b", "a#b", "a/b?c#d", "p@ss/w?rd", "?", "/"] {
            let config = parse(&format!("cassandra://u:{password}@h1:9043/ks?page_size=5"));
            assert_eq!(config.user.as_deref(), Some("u"), "{password}");
            assert_eq!(config.password.as_deref(), Some(password), "{password}");
            assert_eq!(config.hosts, [("h1".to_owned(), 9043)], "{password}");
            assert_eq!(config.keyspace.as_deref(), Some("ks"), "{password}");
            assert_eq!(config.page_size, 5, "{password}");
            // A bad URI after such a password never echoes any of it.
            for tail in ["h:x", "h?bogus=1", "h/a/b", "h?page_size=0", ":", "h,"] {
                let message = refused(&format!("cassandra://u:{password}@{tail}"));
                assert!(!message.contains(password), "{password} @ {tail}: {message}");
            }
        }
        // No `@`: it is all a host, and the port text is not echoed either.
        assert!(!refused("cassandra://u:pa55word").contains("pa55word"));
        assert!(!refused("cassandra://u:pa55word/ks").contains("pa55word"));
    }
}
