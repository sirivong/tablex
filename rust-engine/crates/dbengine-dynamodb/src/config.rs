//! Connection URI and credentials.
//!
//! `dynamodb://[ACCESS_KEY_ID[:SECRET_ACCESS_KEY]@]REGION[?profile=NAME&endpoint=URL&session_token=TOKEN]`
//!
//! * **Credentials**, the first that applies: the key and secret of the URI; the profile it names; the environment
//!   (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`); the profile `AWS_PROFILE` or `default` of the
//!   shared files (`~/.aws/credentials` and `~/.aws/config`, or `AWS_SHARED_CREDENTIALS_FILE` / `AWS_CONFIG_FILE`).
//!   A profile that needs another service (SSO, an assumed role, `credential_process`, a web identity) is refused: the
//!   driver runs no program and calls no other service.
//! * **Region**: the host of the URI, else `AWS_REGION`, `AWS_DEFAULT_REGION` or the profile's `region`. With an
//!   `endpoint` and no region it is `us-east-1` (DynamoDB Local takes any).
//! * **Endpoint**: `https://dynamodb.<region>.amazonaws.com` (`.amazonaws.com.cn` in the China regions) unless
//!   `endpoint` names another (DynamoDB Local, a VPC endpoint). Plain HTTP only when the endpoint says `http://`.
//!
//! Neither a `Debug` output nor an error message contains a secret access key or a session token.

use engine_driver_kit::BackendError;
use percent_encoding::percent_decode_str;
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use url::Url;

/// The environment, as a function: the tests give one of their own.
pub(crate) type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key", &self.access_key)
            .field("secret_key", &"***")
            .field("session_token", &self.session_token.as_ref().map(|_| "***"))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    pub region: String,
    /// `scheme://host[:port]/`.
    pub url: String,
    /// `host[:port]`: the `Host` header, which the signature covers.
    pub host: String,
    pub credentials: Credentials,
}

fn invalid(message: impl Into<String>) -> BackendError {
    BackendError::with_code("connect.bad_request", message)
}

fn decode(value: &str) -> String {
    percent_decode_str(value).decode_utf8_lossy().into_owned()
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, BackendError> {
        Self::resolve(uri, &|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
    }

    pub(crate) fn resolve(uri: &str, env: Env<'_>) -> Result<Self, BackendError> {
        // A `/`, `?` or `#` left as it is in a secret ends the address early: say what to do, and echo nothing.
        let unreadable = || {
            invalid("invalid DynamoDB URI: dynamodb://[access_key_id[:secret]@]region[?profile=&endpoint=&session_token=] (percent-encode `/`, `+`, `?` and `#` in a secret)")
        };
        let url = Url::parse(uri.trim()).map_err(|_| unreadable())?;
        if url.scheme() != "dynamodb" {
            return Err(invalid("unsupported URI scheme (use dynamodb://)"));
        }
        if url.port().is_some() || !matches!(url.path(), "" | "/") || url.fragment().is_some() {
            return Err(unreadable());
        }
        let (mut endpoint, mut profile, mut token) = (None, None, None);
        for (name, value) in url.query_pairs() {
            let value = value.into_owned();
            let slot = match name.as_ref() {
                "endpoint" => &mut endpoint,
                "profile" => &mut profile,
                "session_token" => &mut token,
                _ => return Err(invalid("unknown URI option (known: profile, endpoint, session_token)")),
            };
            *slot = Some(value).filter(|value| !value.is_empty());
        }
        let user = Some(decode(url.username())).filter(|user| !user.is_empty());
        let secret = url.password().map(decode).filter(|secret| !secret.is_empty());

        // The profile is read only when something needs it: a URI with its own key reads no file.
        let named = profile.clone().or_else(|| env("AWS_PROFILE"));
        let mut loaded: Option<Option<Profile>> = None;
        let mut load = || -> Result<Option<Profile>, BackendError> {
            if loaded.is_none() {
                loaded = Some(read_profile(named.as_deref().unwrap_or("default"), env)?);
            }
            Ok(loaded.clone().flatten())
        };

        let credentials = match (user, secret) {
            (Some(access_key), Some(secret_key)) => {
                if profile.is_some() {
                    return Err(invalid("use either an access key or a profile, not both"));
                }
                Credentials { access_key, secret_key, session_token: token }
            }
            (Some(_), None) => return Err(invalid("the URI has an access key id but no secret access key")),
            (None, Some(_)) => return Err(invalid("the URI has a secret access key but no access key id")),
            (None, None) => {
                if token.is_some() {
                    return Err(invalid("session_token goes with an access key and a secret in the URI"));
                }
                let from_env = match (profile.is_none(), env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
                    (true, Some(access_key), Some(secret_key)) => Some(Credentials {
                        access_key,
                        secret_key,
                        session_token: env("AWS_SESSION_TOKEN"),
                    }),
                    _ => None,
                };
                match from_env {
                    Some(credentials) => credentials,
                    None => {
                        let name = named.as_deref().unwrap_or("default");
                        match load()? {
                            Some(found) => found.credentials(name)?,
                            None if profile.is_some() || named.is_some() => {
                                return Err(invalid(format!("no profile `{name}` in the AWS credentials or config file")))
                            }
                            None => {
                                return Err(invalid(
                                    "no credentials: give an access key and secret, a profile, or AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY",
                                ))
                            }
                        }
                    }
                }
            }
        };

        let host = url.host_str().map(str::to_ascii_lowercase).filter(|host| !host.is_empty());
        let region = match host.or_else(|| env("AWS_REGION")).or_else(|| env("AWS_DEFAULT_REGION")) {
            Some(region) => Some(region),
            // With an endpoint of its own the region only names the signature: no file is read for it.
            None if endpoint.is_some() && profile.is_none() => None,
            None => load()?.and_then(|profile| profile.get("region").map(str::to_owned)),
        };
        let region = match region {
            Some(region) => region,
            None if endpoint.is_some() => "us-east-1".to_owned(),
            None => return Err(invalid("no region: put it in the URI (dynamodb://eu-west-1) or set it in the profile")),
        };
        // It goes into the host name and the signature scope.
        if region.len() > 64 || !region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err(invalid("the region is not a region name such as eu-west-1"));
        }
        let (url, host) = endpoint_of(&region, endpoint.as_deref())?;
        Ok(Self { region, url, host, credentials })
    }
}

/// `(scheme://host[:port]/, host[:port])` of the region, or of the custom endpoint.
fn endpoint_of(region: &str, endpoint: Option<&str>) -> Result<(String, String), BackendError> {
    let text = match endpoint {
        None => {
            let domain = if region.starts_with("cn-") { "amazonaws.com.cn" } else { "amazonaws.com" };
            format!("https://dynamodb.{region}.{domain}")
        }
        Some(text) if text.contains("://") => text.to_owned(),
        Some(text) => format!("https://{text}"),
    };
    let bad = || invalid("`endpoint` is http(s)://host[:port], with no user, path or query");
    let url = Url::parse(&text).map_err(|_| bad())?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none();
    let name = url.host_str().filter(|_| plain).ok_or_else(bad)?;
    // `port()` is `None` for the scheme's own port, which the `Host` header leaves out.
    let host = match url.port() {
        Some(port) => format!("{name}:{port}"),
        None => name.to_owned(),
    };
    Ok((format!("{}://{host}/", url.scheme()), host))
}

/// The settings of one profile: the config file's, overridden by the credentials file's.
#[derive(Clone, Default)]
struct Profile(HashMap<String, String>);

impl Profile {
    fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str).filter(|value| !value.is_empty())
    }

    fn credentials(&self, name: &str) -> Result<Credentials, BackendError> {
        let needs = |what: &str| {
            Err(invalid(format!(
                "the profile `{name}` {what}, which needs another AWS service; use a profile with an access key, or temporary keys with their session token"
            )))
        };
        if self.get("role_arn").is_some() {
            return needs("assumes a role (role_arn)");
        }
        if let (Some(access_key), Some(secret_key)) = (self.get("aws_access_key_id"), self.get("aws_secret_access_key")) {
            return Ok(Credentials {
                access_key: access_key.to_owned(),
                secret_key: secret_key.to_owned(),
                session_token: self.get("aws_session_token").map(str::to_owned),
            });
        }
        if self.0.keys().any(|key| key.starts_with("sso_")) {
            return needs("signs in with single sign-on (SSO)");
        }
        if self.get("credential_process").is_some() {
            return needs("runs a program (credential_process), which tablex does not do");
        }
        if self.get("web_identity_token_file").is_some() || self.get("credential_source").is_some() {
            return needs("takes its credentials from another source");
        }
        Err(invalid(format!("the profile `{name}` has no access key and secret access key")))
    }
}

fn file_of(env: Env<'_>, variable: &str, default: &str) -> Option<PathBuf> {
    let path = env(variable).map(PathBuf::from);
    let home = || env("HOME").map(PathBuf::from).or_else(dirs::home_dir);
    match path {
        Some(path) => match path.strip_prefix("~") {
            Ok(rest) => home().map(|home| home.join(rest)),
            Err(_) => Some(path),
        },
        None => home().map(|home| home.join(".aws").join(default)),
    }
}

/// The profile `name` of both files; `None` when neither has it. A file that is not there is empty.
fn read_profile(name: &str, env: Env<'_>) -> Result<Option<Profile>, BackendError> {
    let mut profile = Profile::default();
    let mut found = false;
    for (variable, default, config) in [
        ("AWS_CONFIG_FILE", "config", true),
        ("AWS_SHARED_CREDENTIALS_FILE", "credentials", false),
    ] {
        let Some(path) = file_of(env, variable, default) else {
            continue;
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(invalid(format!("cannot read {}: {error}", path.display()))),
        };
        found |= merge_section(&mut profile, &text, name, config);
    }
    Ok(found.then_some(profile))
}

/// Adds the settings of the profile `name` of one INI file; whether the file has it. The config file
/// calls a profile `[profile name]` (`[default]` as it is), the credentials file `[name]`.
fn merge_section(profile: &mut Profile, text: &str, name: &str, config: bool) -> bool {
    let (mut inside, mut found) = (false, false);
    for line in text.lines() {
        // An indented line is a nested setting (`s3 =` and its keys).
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let line = line.trim_end();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(section) = line.strip_prefix('[') {
            let section = section.split(']').next().unwrap_or_default().trim();
            inside = if config {
                section.strip_prefix("profile ").map(str::trim) == Some(name) || (name == "default" && section == name)
            } else {
                section == name
            };
            found |= inside;
        } else if let (true, Some((key, value))) = (inside, line.split_once('=')) {
            // A comment after a value starts with a blank: no key, secret or token holds one.
            let value = value.trim();
            let end = value.find(" #").or_else(|| value.find(" ;")).unwrap_or(value.len());
            profile.0.insert(key.trim().to_ascii_lowercase(), value[..end].trim_end().to_owned());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";

    /// The environment of a test: these variables only, and the two files in a directory of its own.
    struct Files {
        dir: PathBuf,
        vars: HashMap<&'static str, String>,
    }

    impl Files {
        fn new(name: &str, credentials: &str, config: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("tablex-ddb-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("credentials"), credentials).unwrap();
            std::fs::write(dir.join("config"), config).unwrap();
            let vars = HashMap::from([
                ("AWS_SHARED_CREDENTIALS_FILE", dir.join("credentials").display().to_string()),
                ("AWS_CONFIG_FILE", dir.join("config").display().to_string()),
            ]);
            Self { dir, vars }
        }

        fn set(mut self, name: &'static str, value: &str) -> Self {
            self.vars.insert(name, value.to_owned());
            self
        }

        fn resolve(&self, uri: &str) -> Result<Config, BackendError> {
            Config::resolve(uri, &|name| self.vars.get(name).cloned())
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn message(result: Result<Config, BackendError>) -> String {
        let error = result.expect_err("a refusal");
        assert_eq!(error.code.as_deref(), Some("connect.bad_request"));
        error.message
    }

    #[test]
    fn the_uri_carries_region_key_and_secret() {
        let files = Files::new("uri", "", "");
        let config = files
            .resolve("dynamodb://AKIDEXAMPLE:wJalrXUtnFEMI%2FK7MDENG%2BbPxRfiCYEXAMPLEKEY@eu-west-1?session_token=tok%2Fen%3D")
            .unwrap();
        assert_eq!(config.region, "eu-west-1");
        assert_eq!(config.url, "https://dynamodb.eu-west-1.amazonaws.com/");
        assert_eq!(config.host, "dynamodb.eu-west-1.amazonaws.com");
        assert_eq!(config.credentials.access_key, "AKIDEXAMPLE");
        assert_eq!(config.credentials.secret_key, SECRET);
        assert_eq!(config.credentials.session_token.as_deref(), Some("tok/en="));
    }

    #[test]
    fn each_partition_has_its_host_and_an_endpoint_replaces_it() {
        let files = Files::new("partition", "", "");
        let host = |uri: &str| files.resolve(uri).map(|config| config.url).unwrap();
        assert_eq!(host("dynamodb://a:b@cn-north-1"), "https://dynamodb.cn-north-1.amazonaws.com.cn/");
        assert_eq!(host("dynamodb://a:b@us-gov-west-1"), "https://dynamodb.us-gov-west-1.amazonaws.com/");
        let local = files.resolve("dynamodb://a:b@eu-west-1?endpoint=http://localhost:8000").unwrap();
        assert_eq!((local.url.as_str(), local.host.as_str(), local.region.as_str()), ("http://localhost:8000/", "localhost:8000", "eu-west-1"));
        // With an endpoint and no region anywhere, the signature names us-east-1.
        let keyed = Files::new("endpoint", "", "").set("AWS_ACCESS_KEY_ID", "a").set("AWS_SECRET_ACCESS_KEY", "b");
        assert_eq!(keyed.resolve("dynamodb://?endpoint=http://localhost:8000").unwrap().region, "us-east-1");
        assert!(message(keyed.resolve("dynamodb://")).contains("region"));
        // HTTPS unless the endpoint says otherwise; the default port is no part of the Host header.
        assert_eq!(host("dynamodb://a:b@eu-west-1?endpoint=vpce.example.com"), "https://vpce.example.com/");
        assert_eq!(files.resolve("dynamodb://a:b@eu-west-1?endpoint=https://vpce.example.com:443/").unwrap().host, "vpce.example.com");
        for bad in ["ftp://h", "http://u:p@h", "http://h/path", "http://h?x=1"] {
            let encoded: String = url::form_urlencoded::byte_serialize(bad.as_bytes()).collect();
            assert!(message(files.resolve(&format!("dynamodb://a:b@eu-west-1?endpoint={encoded}"))).contains("endpoint"), "{bad}");
        }
        assert!(message(files.resolve("dynamodb://a:b@evil.example.com")).contains("region"));
    }

    #[test]
    fn the_environment_wins_over_the_default_profile_and_a_named_profile_over_both() {
        let credentials = "[default]\naws_access_key_id = FILEDEFAULT\naws_secret_access_key = s1\n\n[work]\naws_access_key_id=FILEWORK # mine\naws_secret_access_key=s2\naws_session_token=t2\n";
        let config = "[default]\nregion = eu-central-1\n[profile work]\nregion=ap-southeast-1\ns3 =\n  region = nowhere\n";
        let files = Files::new("chain", credentials, config);
        let found = files.resolve("dynamodb://").unwrap();
        assert_eq!((found.credentials.access_key.as_str(), found.region.as_str()), ("FILEDEFAULT", "eu-central-1"));
        let found = files.resolve("dynamodb://?profile=work").unwrap();
        assert_eq!((found.credentials.access_key.as_str(), found.region.as_str()), ("FILEWORK", "ap-southeast-1"));
        assert_eq!(found.credentials.session_token.as_deref(), Some("t2"));
        // The region of the URI wins over the profile's.
        assert_eq!(files.resolve("dynamodb://us-west-2?profile=work").unwrap().region, "us-west-2");
        let files = files.set("AWS_ACCESS_KEY_ID", "FROMENV").set("AWS_SECRET_ACCESS_KEY", "s3").set("AWS_REGION", "us-east-2");
        let found = files.resolve("dynamodb://").unwrap();
        assert_eq!((found.credentials.access_key.as_str(), found.region.as_str()), ("FROMENV", "us-east-2"));
        assert_eq!(files.resolve("dynamodb://?profile=work").unwrap().credentials.access_key, "FILEWORK");
        let files = Files::new("aws-profile", credentials, config).set("AWS_PROFILE", "work");
        assert_eq!(files.resolve("dynamodb://").unwrap().credentials.access_key, "FILEWORK");
    }

    #[test]
    fn a_profile_that_needs_another_service_is_refused_and_no_program_runs() {
        let marker = std::env::temp_dir().join(format!("tablex-ddb-{}-ran", std::process::id()));
        let config = format!(
            "[profile sso]\nsso_session = x\nregion = eu-west-1\n[profile role]\nrole_arn = arn:aws:iam::123456789012:role/r\nsource_profile = sso\n[profile process]\ncredential_process = touch {}\n[profile web]\nweb_identity_token_file = /tmp/t\n[profile empty]\nregion = eu-west-1\n",
            marker.display()
        );
        let files = Files::new("refused", "", &config);
        for (profile, word) in [("sso", "SSO"), ("role", "role"), ("process", "credential_process"), ("web", "another source"), ("empty", "no access key"), ("absent", "no profile")] {
            let text = message(files.resolve(&format!("dynamodb://eu-west-1?profile={profile}")));
            assert!(text.contains(word), "{profile}: {text}");
        }
        assert!(!marker.exists(), "credential_process must never run");
        assert!(message(Files::new("none", "", "").resolve("dynamodb://eu-west-1")).contains("no credentials"));
    }

    #[test]
    fn secrets_never_reach_debug_output_or_errors() {
        let files = Files::new("secret", "", "");
        let config = files.resolve("dynamodb://AKID:hunter2@eu-west-1?session_token=SECRETTOKEN").unwrap();
        let shown = format!("{config:?}");
        assert!(!shown.contains("hunter2") && !shown.contains("SECRETTOKEN") && shown.contains("AKID"), "{shown}");
        for uri in [
            "dynamodb://AKID:hunter2/more@eu-west-1",
            "dynamodb://AKID:1234/hunter2@eu-west-1",
            "dynamodb://AKID:hunter2@eu-west-1?nope=SECRETTOKEN",
            "dynamodb://AKID:hunter2@EVIL_HOST",
            "dynamodb://AKID:hunter2@eu-west-1?profile=p",
            "dynamodb://AKID:hunter2@eu-west-1?endpoint=ftp%3A%2F%2FSECRETTOKEN",
            "dynamodb://:hunter2@eu-west-1",
            "mysql://AKID:hunter2@eu-west-1",
        ] {
            let text = message(files.resolve(uri));
            assert!(!text.contains("hunter2") && !text.contains("SECRETTOKEN"), "{uri}: {text}");
        }
        assert!(message(files.resolve("dynamodb://AKID@eu-west-1")).contains("no secret"));
        assert!(message(files.resolve("dynamodb://eu-west-1?session_token=t")).contains("session_token"));
    }
}
