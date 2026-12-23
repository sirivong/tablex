//! `add_connection`, `duplicate_connection`, `remove_connection` and `update_connection`: the MCP
//! server's [`ConnectionAdmin`] over the app's saved connections (`tablex.db`) and credential store.
//!
//! **Every change is put to the user** through MCP elicitation, or in the tablex app when the client
//! cannot ask ([`ElicitingApprover::ask_connection_change`]), with a question that says what will be added,
//! copied or removed: name, kind, address (the stored URI, which has no password), connection type
//! (and that it is a production one), whether a password is saved or copied. The password is never
//! in a question, the audit line, an error or the stored record: it goes to the credential store
//! only, under the connection's id, as the New Connection dialog saves it. A question that is
//! declined, dismissed or not answered, or a client that can be asked in neither way, changes nothing.
//!
//! Records are built by [`engine_connect::new_connection`] (add) and
//! [`engine_connect::records::duplicate_record`] (duplicate, as the sidebar's Duplicate does:
//! options outside the routing set, the access setting and the tunnel's secrets are not copied), so
//! this adds no format of its own. A new connection has no access setting of its own: it follows
//! the user's settings for its type. After a change the running app is told to reload
//! ([`Request::ConnectionsChanged`]); an app that is not running is not an error.
//!
//! `update_connection` changes only the user name in the stored URI (see
//! [`records::with_uri_user`]) and the password in the credential store, for one connection or for
//! every one of a server. What is changed is exactly the set the user approved. A server is what a
//! direct address names: a connection through a tunnel or a proxy is changed by its id only. A
//! password is never saved for a connection that does not save its own. Of a connection agents have
//! no access to, the model is told no more than that it was not changed, and a `host` that only such
//! connections go to answers as one nothing goes to. While changes are turned off, nothing is looked
//! up at all.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use engine_agent::sanitize::{is_right_to_left, is_shapeless, spell_out};
use engine_agent::tools::{SkippedConnection, UpdateConnectionRequest, UpdatedConnection};
use engine_agent::{
    AgentAccess, AgentError, ApprovalDecision, CancelToken, ConnectionAdmin, ConnectionChange,
    ConnectionChanged, ConnectionInfo,
};
use engine_connect::app_channel::{AppClient, ApprovalAsk, Request};
use engine_connect::connect::{accounts_of, Connector};
use engine_connect::credentials::{CredentialError, SecretKind};
use engine_connect::new_connection::{self, NewConnection, Tls};
use engine_connect::profile::{
    self, AgentLevel, AgentResolution, ConnectionProfile, ConnectionType, OverrideValue, Overrides, AGENT_ACCESS,
    DEVELOPMENT,
};
use engine_connect::records::{self, ConnectionKind};
use engine_connect::tunnel::profile as tunnel_profile;
use engine_connect::tunnel::ssh::{plan_for, SshSettings};
use engine_storage::connection::{self, SavedConnectionRecord};

use crate::approver::{code_span, ConnectionQuestion, ElicitingApprover, CONNECTION_TITLE, MAX_LINE_CHARS, REASON_TOO_LONG};

/// What a new connection takes from saved connections of the same address (see
/// [`ConnectionStore::same_address_limits`]).
#[derive(Debug, Default, PartialEq, Eq)]
struct Inherited {
    /// The names of those connections.
    names: Vec<String>,
    /// One of them is of a production type: the new connection has that type.
    production: bool,
    /// The agent access it is held to, when lower than what its own type would give it.
    level: Option<AgentLevel>,
}

/// The most connections one `update_connection` changes: each is listed in the question, which
/// has to stay within what a person can review ([`ElicitingApprover::review_problem`]).
const MAX_UPDATED: usize = 40;

/// What the model is told of a connection with agent access `off` that is left alone: not why, which
/// would say how it signs in or where it goes.
const HIDDEN_REASON: &str = "update_connection does not change it; the user can change its sign-in in the tablex app";

/// What the user can do in the app instead of `update_connection`.
const UPDATE_INSTEAD: &str = "change the sign-in in the tablex app (Edit Connection)";

/// Said of a `host` nothing can be changed for, and of one that only connections with agent access
/// `off` go to: the two must not differ.
const NO_SUCH_HOST: &str = "no saved connection to that host (with that port and kind) can be changed by update_connection; list_connections shows the endpoints of the ones you may see, and one can be named by `connection_id`";

/// The tunnel or proxy a connection goes through.
struct Routed {
    /// What it goes through, each with its `host:port`; empty when the settings cannot be read.
    gateways: Vec<(&'static str, String)>,
    /// Where the gateway connects to (a tunnel's own remote host and port, when it has them).
    servers: Vec<(String, u16)>,
}

/// A selected connection that is left alone.
struct Skipped {
    one: SkippedConnection,
    /// Agents have no access to it: the model is not told why.
    hidden: bool,
}

/// One connection an `update_connection` changes.
struct Target {
    /// As it is stored now.
    record: SavedConnectionRecord,
    /// The URI to store: with the new user name, when one is given.
    uri: String,
    type_name: String,
    production: bool,
    route: Option<Routed>,
    /// Agents have no access to it.
    hidden: bool,
}

/// What an `update_connection` request selects.
struct Selection {
    targets: Vec<Target>,
    /// Of the server, but not to be changed (another way to sign in, a tunnel, no saved password).
    skipped: Vec<Skipped>,
    user: Option<String>,
}

/// What a change comes to, found before the user is asked and again when it is made.
enum Plan {
    Add {
        record: SavedConnectionRecord,
        password: Option<String>,
        type_name: String,
        production: bool,
        /// The agent access the new connection ends up with, in words.
        access: String,
        inherited: Option<Inherited>,
    },
    Duplicate {
        source: Box<SavedConnectionRecord>,
        copy: Box<SavedConnectionRecord>,
        source_name: String,
        type_name: String,
        production: bool,
        /// The agent access the copy ends up with, in words.
        access: String,
    },
    Remove {
        record: SavedConnectionRecord,
        type_name: String,
        production: bool,
    },
    Update {
        selection: Selection,
        password: Option<String>,
    },
}

/// [`ConnectionAdmin`] over the app's connection store. Changes are made one at a time, so two
/// calls cannot both take a name.
pub struct ConnectionStore {
    connector: Connector,
    approver: Arc<ElicitingApprover>,
    /// `None`: this platform has no data directory, so there is no socket to tell the app on.
    app: Option<AppClient>,
    changing: Mutex<()>,
}

fn store_error(what: &str, error: impl std::fmt::Display) -> AgentError {
    AgentError::driver("connections.store_failed", format!("{what}: {error}"), false)
}

fn credentials_error(connector: &Connector, what: &str, error: CredentialError) -> AgentError {
    // The Keychain would have to ask the user: say how to allow it, as an open does.
    if error == CredentialError::InteractionNotAllowed {
        return AgentError::driver("credentials.keychain_access_needed", connector.keychain_access_needed(), false);
    }
    if error == CredentialError::Locked {
        return AgentError::driver("credentials.locked", format!("{what}: {}", engine_connect::credentials::LOCKED_FOR_AGENTS), false);
    }
    AgentError::driver("credentials.unavailable", format!("{what}: {error}"), false)
}

/// What to say of a removed connection whose secrets could not all be cleared. An old Keychain
/// item that macOS would have to ask about stays (nothing here may ask). Nothing reads it again;
/// the user may delete it in Keychain Access.
fn removal_warning(error: &CredentialError) -> String {
    if *error == CredentialError::InteractionNotAllowed {
        return "the connection was removed, but an old Keychain item of its password stays (macOS would \
                have to ask before deleting it). Nothing reads it any more; delete it in Keychain Access if \
                you like"
            .to_owned();
    }
    format!("the connection was removed, but its saved secrets could not be cleared: {error}")
}

/// Said when "Don't save passwords" is on and a password was given or would be copied: the
/// connection is made without one, as the app's own dialog does.
const NOT_SAVED: &str = "passwords are not being saved (Don't save passwords is on), so the connection has no saved password; tablex asks for it when connecting";

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

impl ConnectionStore {
    pub fn new(connector: Connector, approver: Arc<ElicitingApprover>, app: Option<AppClient>) -> Self {
        Self {
            connector,
            approver,
            app,
            changing: Mutex::new(()),
        }
    }

    fn settings(&self) -> Result<profile::ProfileSettings, AgentError> {
        self.connector.profile_settings().map_err(|error| {
            AgentError::invalid(format!(
                "the connection types could not be read from the tablex settings, so nothing was changed: {error}"
            ))
        })
    }

    /// The connection type named `wanted` (an id or a name; default `development`).
    fn resolve_type(
        &self,
        wanted: Option<&str>,
    ) -> Result<ConnectionType, AgentError> {
        let types = self.settings()?.connection_types;
        let wanted = wanted.map(str::trim).filter(|wanted| !wanted.is_empty()).unwrap_or(DEVELOPMENT);
        types
            .iter()
            .find(|ty| ty.id == wanted)
            .or_else(|| types.iter().find(|ty| ty.name.trim().eq_ignore_ascii_case(wanted)))
            .cloned()
            .ok_or_else(|| {
                let known: Vec<&str> = types.iter().map(|ty| ty.id.as_str()).collect();
                AgentError::invalid(format!(
                    "unknown connection type `{}`; the user's types are: {}",
                    wanted.chars().take(64).collect::<String>(),
                    known.join(", ")
                ))
            })
    }

    /// The name, valid and not used (case-insensitive) by another saved connection.
    fn free_name(name: &str) -> Result<String, AgentError> {
        let name = new_connection::check_name(name).map_err(AgentError::invalid)?;
        if name.chars().any(is_shapeless) {
            return Err(AgentError::invalid(
                "the connection name has a character with no shape of its own (a direction change or zero-width character)",
            ));
        }
        let records = connection::list_connections().map_err(|error| store_error("the saved connections could not be read", error))?;
        if records.iter().any(|record| record.name.trim().to_lowercase() == name.to_lowercase()) {
            return Err(AgentError::invalid(format!(
                "a connection named `{name}` already exists (names are compared without regard to case); choose another name"
            )));
        }
        Ok(name)
    }

    fn saved(&self, info: &ConnectionInfo) -> Result<SavedConnectionRecord, AgentError> {
        // The id is stored in the spelling the app that saved it used (upper or lower case).
        for id in accounts_of(&info.id) {
            let found = connection::get_connection(&id)
                .map_err(|error| store_error("the saved connection could not be read", error))?;
            if let Some(record) = found {
                return Ok(record);
            }
        }
        Err(AgentError::NotConnected(format!("connection `{}` no longer exists", info.name)))
    }

    /// The TLS choice of an `add_connection`: `options.tls`, and/or the `ssl` flag (`true` is
    /// `require`, or `verify_full` where `require` is not offered; `false` is `disable`). Both
    /// must say the same.
    fn tls_choice(request: &engine_agent::tools::AddConnectionRequest, kind: ConnectionKind) -> Result<Option<Tls>, AgentError> {
        let from_id = match request.options.as_ref().and_then(|options| options.tls.as_deref()) {
            Some(id) => Some(Tls::from_id(id).ok_or_else(|| {
                AgentError::invalid(format!("`options.tls` is one of {}", Tls::IDS.join(", ")))
            })?),
            None => None,
        };
        let flags = [request.ssl, request.options.as_ref().and_then(|options| options.ssl)];
        let ssl = match (flags[0], flags[1]) {
            (Some(a), Some(b)) if a != b => {
                return Err(AgentError::invalid("`ssl` and `options.ssl` disagree"));
            }
            (a, b) => a.or(b),
        };
        let from_flag = ssl.map(|on| match (on, kind) {
            (false, _) => Tls::Disable,
            (true, ConnectionKind::Mongodb) => Tls::VerifyFull,
            (true, _) => Tls::Require,
        });
        match (from_id, from_flag) {
            (Some(id), Some(flag)) => {
                let agree = id == flag || (flag == Tls::Require && id == Tls::VerifyFull);
                if !agree {
                    return Err(AgentError::invalid(
                        "`ssl` and `options.tls` disagree: `ssl` true means `require` or `verify_full`, false means `disable`",
                    ));
                }
                Ok(Some(id))
            }
            (id, flag) => Ok(id.or(flag)),
        }
    }

    /// A new connection to an address that is already saved must not be a way round the old one's
    /// limits. For every saved connection of the same address (see [`new_connection::same_server`]:
    /// the server, not the database): when its type is a production one the new connection gets that
    /// type, and when it gives agents less access than the new one would get, the new one gets that
    /// lower level as its own. (Refusing would also be safe; this keeps a legitimate second
    /// connection to the same server possible, held to what the first one allows.)
    fn same_address_limits(
        settings: &profile::ProfileSettings,
        record: &mut SavedConnectionRecord,
    ) -> Result<Option<Inherited>, AgentError> {
        let saved = connection::list_connections()
            .map_err(|error| store_error("the saved connections could not be read", error))?;
        let (types, globals) = (&settings.connection_types, settings.globals());
        let mut inherited = Inherited::default();
        for other in saved.iter().filter(|other| other.id != record.id && new_connection::same_server(&record.uri, &other.uri)) {
            let info = ConnectionType::agent_info_in(types, &other.connection_type, globals.agent_access);
            let mine = ConnectionType::agent_info_in(types, &record.connection_type, globals.agent_access);
            let mut limited = false;
            if info.production && !mine.production {
                record.connection_type = other.connection_type.clone();
                inherited.production = true;
                limited = true;
            }
            let theirs = settings.effective(&ConnectionProfile::from_record(other)).agent_access;
            let own = settings.effective(&ConnectionProfile::from_record(record)).agent_access;
            if theirs < own {
                let level = AgentLevel::from_access(theirs);
                let mut overrides = Overrides::from_json(&record.overrides_json);
                overrides.set(AGENT_ACCESS, OverrideValue::Text(level.id().to_owned()));
                record.overrides_json = overrides.to_json();
                inherited.level = Some(level);
                limited = true;
            }
            if limited || info.production {
                inherited.names.push(spell_out(&other.name, false).0);
            }
        }
        Ok((!inherited.names.is_empty()).then_some(inherited))
    }

    /// The tunnel or proxy of `record`, `None` for a direct connection. Settings that cannot be
    /// read count as a route, as they do when the connection is opened.
    fn route_of(record: &SavedConnectionRecord, kind: ConnectionKind) -> Option<Routed> {
        let unreadable = Routed { gateways: Vec::new(), servers: Vec::new() };
        let Ok(settings) = SshSettings::parse(&record.network_settings_json) else {
            return Some(unreadable);
        };
        if !settings.routed() {
            return None;
        }
        // A connection linked to an SSH profile goes the profile's way.
        let Ok(settings) = tunnel_profile::resolve_at(&engine_storage::app_db::default_path(), &settings) else {
            return Some(unreadable);
        };
        let at = |host: &str, port: Option<u16>| port.map_or_else(|| host.to_owned(), |port| format!("{host}:{port}"));
        let mut gateways = Vec::new();
        if settings.proxy.enabled {
            gateways.push(("proxy", at(settings.proxy.host.trim(), settings.proxy.port_number())));
        }
        if settings.enabled {
            gateways.push(("SSH gateway", at(settings.host.trim(), settings.port_number())));
        }
        // What the connect itself forwards to; an address it cannot plan is taken as written, with the
        // tunnel's own remote host and port.
        let servers = match plan_for(kind, &record.uri, &settings) {
            Ok(plan) => plan.targets().iter().map(|target| (target.host.clone(), target.port)).collect(),
            Err(_) => {
                let remote_host = Some(settings.remote_host.trim()).filter(|host| settings.enabled && !host.is_empty());
                let remote_port = settings.remote_port.trim().parse::<u16>().ok().filter(|_| settings.enabled);
                new_connection::servers_of(&record.uri)
                    .into_iter()
                    .map(|(host, port)| (remote_host.map_or(host, str::to_owned), remote_port.unwrap_or(port)))
                    .collect()
            }
        };
        Some(Routed { gateways, servers })
    }

    /// The connections an `update_connection` request is about, sorted by name. One named by id
    /// that cannot be changed is an error; one of a server's is listed as skipped.
    fn select(&self, request: &UpdateConnectionRequest) -> Result<Selection, AgentError> {
        let user = match request.user.as_deref().map(str::trim) {
            Some(user) if user.is_empty() || user.chars().count() > new_connection::FIELD_MAX_CHARS || user.chars().any(is_shapeless) => {
                return Err(AgentError::invalid(format!(
                    "`user` is empty, longer than {} characters or has a character with no shape of its own",
                    new_connection::FIELD_MAX_CHARS
                )));
            }
            user => user.map(str::to_owned),
        };
        if let Some(password) = &request.password {
            new_connection::check_password(password).map_err(AgentError::invalid)?;
        }
        let records = connection::list_connections().map_err(|error| store_error("the saved connections could not be read", error))?;
        let settings = self.settings()?;
        let types = &settings.connection_types;
        let host = request.host.as_deref().map(new_connection::normalize_host);
        let wanted_id = request.connection_id.as_deref().map(records::display_connection_id);
        let mut targets = Vec::new();
        let mut skipped: Vec<Skipped> = Vec::new();
        for record in records {
            let Some(kind) = ConnectionKind::from_persisted(&record.db_type) else {
                continue;
            };
            let id = records::display_connection_id(&record.id);
            if wanted_id.as_ref().is_some_and(|wanted| *wanted != id) {
                continue;
            }
            let route = Self::route_of(&record, kind);
            // Where it goes instead, when the address names `host` but dials another (`hostaddr=`).
            let mut elsewhere = Vec::new();
            if let Some(host) = &host {
                let on_server = |servers: &[(String, u16)]| {
                    servers.iter().any(|(name, port)| {
                        new_connection::normalize_host(name) == *host && request.port.is_none_or(|wanted| wanted == i64::from(*port))
                    })
                };
                let named = on_server(&new_connection::servers_of(&record.uri)) || route.as_ref().is_some_and(|route| on_server(&route.servers));
                if !named {
                    elsewhere = new_connection::names_behind(&record.uri)
                        .into_iter()
                        .filter(|(name, port, _)| name == host && request.port.is_none_or(|wanted| wanted == i64::from(*port)))
                        .map(|(_, _, address)| address)
                        .collect();
                }
                if (!named && elsewhere.is_empty()) || request.kind.is_some_and(|wanted| wanted.driver_id() != kind.driver_id()) {
                    continue;
                }
            }
            let hidden = settings.agent_info(&record).is_none_or(|info| info.effective_access() == AgentAccess::Off);
            let uri = match records::sign_in_refusal(kind, &record.uri, user.is_some()) {
                Some(reason) => Err(reason.to_owned()),
                // Every account's connections to a region go to one host: a key and secret given for one would replace all.
                None if host.is_some() && kind == ConnectionKind::Dynamodb => Err(
                    "its address is a region, which connections of any account share: change it by `connection_id`".to_owned(),
                ),
                None if host.is_some() && route.is_some() => Err(
                    "it goes through an SSH tunnel or a proxy, so its address does not say which server it reaches: change it by `connection_id`".to_owned(),
                ),
                None if !elsewhere.is_empty() => Err(format!(
                    "it connects to {}, not to the host its address names: select it by that address or change it by `connection_id`",
                    elsewhere.join(", ")
                )),
                // A tunnel rewrites the address before the driver sees it, so only a direct one is judged by the driver.
                None if host.is_some() && new_connection::driver_refusal(&record.uri).is_some() => Err(format!(
                    "the database driver refuses its address ({}), so which server it reaches cannot be told: change it by `connection_id`",
                    new_connection::driver_refusal(&record.uri).unwrap_or_default()
                )),
                None if request.password.is_some() && !record.save_password => Err(
                    "it does not save its password (tablex asks for it when connecting), so none is saved for it; the user name alone can be changed".to_owned(),
                ),
                None => user.as_deref().map_or_else(|| Ok(record.uri.clone()), |user| records::with_uri_user(&record.uri, user)),
            };
            match uri {
                Ok(uri) => {
                    let info = ConnectionType::agent_info_in(types, &record.connection_type, settings.globals().agent_access);
                    targets.push(Target {
                        type_name: profile::find_type(types, &record.connection_type).map_or(info.name, |ty| ty.name.clone()),
                        production: info.production,
                        route,
                        hidden,
                        uri,
                        record,
                    });
                }
                Err(reason) => skipped.push(Skipped {
                    hidden,
                    one: SkippedConnection { connection_id: id, name: spell_out(&record.name, false).0, reason },
                }),
            }
        }
        // By host, with no target the model may see: only what it may see is said, and with nothing of that
        // it answers as a host no connection goes to, whatever is saved there.
        if host.is_some() && targets.iter().all(|target| target.hidden) {
            let visible: Vec<String> =
                skipped.iter().filter(|skipped| !skipped.hidden).map(|skipped| format!("`{}` ({})", skipped.one.name, skipped.one.reason)).collect();
            return Err(AgentError::invalid(if visible.is_empty() {
                NO_SUCH_HOST.to_owned()
            } else {
                format!("none of the connections to that host can be changed this way: {}", visible.join("; "))
            }));
        }
        // Empty here means one connection was named by its id.
        if targets.is_empty() {
            return Err(AgentError::invalid(match skipped.first() {
                Some(skipped) => format!(
                    "connection `{}` cannot be changed this way: {}",
                    skipped.one.name,
                    if skipped.hidden { HIDDEN_REASON } else { &skipped.one.reason }
                ),
                None => format!(
                    "`{}` is not a saved connection of tablex (a connection from a project folder is changed in the project's file)",
                    wanted_id.unwrap_or_default().chars().take(64).collect::<String>()
                ),
            }));
        }
        if targets.len() > MAX_UPDATED {
            // A number is said only when the connections the model may see are too many by themselves.
            return Err(if targets.iter().filter(|target| !target.hidden).count() > MAX_UPDATED {
                AgentError::invalid(format!(
                    "`host` selects more connections than one call changes ({MAX_UPDATED}): narrow it with `port` or `kind`"
                ))
            } else {
                Self::not_reviewable(REASON_TOO_LONG, false)
            });
        }
        targets.sort_by(|a, b| (&a.record.name, &a.record.id).cmp(&(&b.record.name, &b.record.id)));
        Ok(Selection { targets, skipped, user })
    }

    fn plan(&self, change: &ConnectionChange<'_>) -> Result<Plan, AgentError> {
        match change {
            ConnectionChange::Add(request) => {
                let kind = ConnectionKind::from_persisted(request.kind.driver_id())
                    .ok_or_else(|| AgentError::invalid("this kind of connection is not supported"))?;
                let tls = Self::tls_choice(request, kind)?;
                if let Some(password) = &request.password {
                    new_connection::check_password(password).map_err(AgentError::invalid)?;
                }
                let ty = self.resolve_type(request.connection_type.as_deref())?;
                let name = Self::free_name(&request.name)?;
                let settings = self.settings()?;
                let new = NewConnection {
                    name,
                    kind,
                    uri: request.uri.clone(),
                    host: request.host.clone(),
                    port: request.port,
                    database: request.database.clone(),
                    user: request.user.clone(),
                    path: request.path.clone(),
                    tls,
                    connection_type: ty.id.clone(),
                };
                let mut record = new_connection::build_record(&new, &new_connection::new_id(), now())
                    .map_err(AgentError::invalid)?;
                record.save_password = request.password.is_some();
                if kind.is_file_database() {
                    // Looked at again when the change is made, as everything here is.
                    let uri = record.uri.clone();
                    let path = uri.split_once("://").map_or("", |(_, path)| path);
                    let path = path.strip_suffix("?mode=ro").filter(|_| kind == ConnectionKind::Duckdb).unwrap_or(path);
                    new_connection::check_database_file(path).map_err(AgentError::invalid)?;
                }
                let inherited = Self::same_address_limits(&settings, &mut record)?;
                let types = &settings.connection_types;
                let globals = settings.globals();
                let info = ConnectionType::agent_info_in(types, &record.connection_type, globals.agent_access);
                Ok(Plan::Add {
                    password: request.password.clone(),
                    type_name: profile::find_type(types, &record.connection_type).map_or(info.name.clone(), |ty| ty.name.clone()),
                    production: info.production,
                    access: AgentResolution::of(types, globals.agent_access, &ConnectionProfile::from_record(&record)).note,
                    inherited,
                    record,
                })
            }
            ConnectionChange::Duplicate { source, name } => {
                let name = Self::free_name(name)?;
                let record = self.saved(source)?;
                let mut copy = records::duplicate_record(&record, &new_connection::new_id(), now())
                    .map_err(|error| AgentError::invalid(format!("the connection cannot be copied: {error}")))?;
                copy.name = name;
                // Never more agent access than the original had: a lower level of its own stays.
                let settings = self.settings()?;
                let globals = settings.globals();
                copy.overrides_json = profile::duplicate_overrides(
                    &record.overrides_json,
                    &settings.connection_types,
                    globals.agent_access,
                    &record.connection_type,
                );
                let access = AgentResolution::of(
                    &settings.connection_types,
                    globals.agent_access,
                    &ConnectionProfile::from_record(&copy),
                )
                .note;
                Ok(Plan::Duplicate {
                    source: Box::new(record),
                    copy: Box::new(copy),
                    source_name: source.name.clone(),
                    type_name: source.connection_type.name.clone(),
                    production: source.connection_type.production,
                    access,
                })
            }
            ConnectionChange::Remove { connection } => Ok(Plan::Remove {
                record: self.saved(connection)?,
                type_name: connection.connection_type.name.clone(),
                production: connection.connection_type.production,
            }),
            ConnectionChange::Update { request, targets } => {
                let selection = self.select(request)?;
                let approved: BTreeSet<String> = targets.iter().map(|target| target.id.clone()).collect();
                let selected: BTreeSet<String> =
                    selection.targets.iter().map(|target| records::display_connection_id(&target.record.id)).collect();
                if approved != selected {
                    return Err(AgentError::NotConnected(
                        "the saved connections this selects changed while the question was open, so nothing was changed; ask again".into(),
                    ));
                }
                let plan = Plan::Update { selection, password: request.password.clone() };
                Self::check_reviewable(&plan, request.connection_id.is_some())?;
                Ok(plan)
            }
        }
    }

    /// The one-line description for the audit log: no password, and the address is the stored URI,
    /// which has none.
    fn describe(plan: &Plan) -> String {
        match plan {
            Plan::Add { record, password, type_name, .. } => format!(
                "add_connection name={:?} kind={} type={:?} address={} password={}",
                record.name,
                record.db_type,
                type_name,
                record.uri,
                if password.is_some() { "saved" } else { "none" }
            ),
            Plan::Duplicate { source, copy, .. } => format!(
                "duplicate_connection of={} name={:?} kind={} address={} password={}",
                records::display_connection_id(&source.id),
                copy.name,
                copy.db_type,
                copy.uri,
                if source.save_password { "copied" } else { "none" }
            ),
            Plan::Remove { record, production, .. } => format!(
                "remove_connection id={} name={:?} kind={} address={}{}",
                records::display_connection_id(&record.id),
                record.name,
                record.db_type,
                record.uri,
                if *production { " production" } else { "" }
            ),
            Plan::Update { selection, password } => {
                let targets: Vec<String> = selection
                    .targets
                    .iter()
                    .map(|target| {
                        format!(
                            "id={} name={:?} kind={} address={} user={:?}{}{}",
                            records::display_connection_id(&target.record.id),
                            target.record.name,
                            target.record.db_type,
                            Self::shown_address(&target.record.uri),
                            records::user_of_uri(&target.record.uri).unwrap_or_default(),
                            selection.user.as_ref().map(|user| format!("->{user:?}")).unwrap_or_default(),
                            if target.production { " production" } else { "" }
                        )
                    })
                    .collect();
                format!(
                    "update_connection password={} connections=[{}] skipped={}",
                    if password.is_some() { "given" } else { "unchanged" },
                    targets.join("; "),
                    selection.skipped.len()
                )
            }
        }
    }

    /// The stored address, without a password a hand-edited one could hold.
    fn shown_address(uri: &str) -> String {
        records::sanitized_uri(uri).unwrap_or_else(|_| "(not shown)".to_owned())
    }

    /// One connection of an `update_connection` question: one line, or one for each part when
    /// that would be too wide to review. `label` marks a name; `between` ends a line.
    fn target_line(target: &Target, user: Option<&str>, label: &dyn Fn(&str) -> String, between: &str) -> String {
        let record = &target.record;
        let servers = |servers: &[(String, u16)]| {
            servers.iter().map(|(host, port)| label(&format!("{host}:{port}"))).collect::<Vec<_>>().join(", ")
        };
        let ty = if target.type_name.trim().is_empty() { "No type".to_owned() } else { label(&target.type_name) };
        let old = records::user_of_uri(&record.uri).map_or_else(|| "(none)".to_owned(), |old| label(&old));
        let mut parts = vec![
            format!("{}: {}", label(&record.name), label(&record.db_type)),
            format!("at {}", label(&Self::shown_address(&record.uri))),
            match &target.route {
                None => match new_connection::driver_refusal(&record.uri) {
                    Some(why) => format!("an address the database driver refuses ({why})"),
                    None => format!("server {}", servers(&new_connection::servers_of(&record.uri))),
                },
                Some(route) if route.gateways.is_empty() => "through a tunnel or proxy whose settings cannot be read".to_owned(),
                Some(route) => {
                    let through: Vec<String> = route.gateways.iter().map(|(what, at)| format!("{what} {}", label(at))).collect();
                    format!("through {} to {}", through.join(" and "), servers(&route.servers))
                }
            },
            format!("type {ty}"),
        ];
        if target.production {
            parts.push("PRODUCTION".to_owned());
        }
        if target.hidden {
            parts.push("agent access off".to_owned());
        }
        parts.push(match user {
            Some(user) => format!("user {old} -> {}", label(user)),
            None => format!("user {old} (unchanged)"),
        });
        let line = parts.join(", ");
        if line.chars().count() <= MAX_LINE_CHARS {
            line
        } else {
            parts.join(between)
        }
    }

    /// The line of a connection the question says is left alone.
    fn skipped_line(skipped: &Skipped, label: &dyn Fn(&str) -> String) -> String {
        let access = if skipped.hidden { "; agent access off" } else { "" };
        format!("Not changed: {} ({}{access}).", label(&skipped.one.name), skipped.one.reason)
    }

    fn update_title(selection: &Selection) -> String {
        let count = selection.targets.len();
        let production = selection.targets.iter().filter(|target| target.production).count();
        let what = match (count, production) {
            (1, 0) => "a saved connection".to_owned(),
            (1, _) => "a PRODUCTION connection".to_owned(),
            (count, 0) => format!("{count} saved connections"),
            (count, production) => format!("{count} saved connections, {production} of them PRODUCTION,"),
        };
        format!("An MCP client asks to CHANGE the user name or password of {what} in tablex.")
    }

    /// The finished question, in both its forms, within the limits of what can be reviewed.
    fn check_reviewable(plan: &Plan, by_id: bool) -> Result<(), AgentError> {
        let app = Self::app_question(plan);
        let app = app.notes.iter().chain(&app.statements).map(String::as_str).collect::<Vec<_>>().join("\n");
        match ElicitingApprover::review_problem(&Self::message(plan)).or_else(|| ElicitingApprover::review_problem(&app)) {
            None => Ok(()),
            Some(reason) => Err(Self::not_reviewable(reason, by_id)),
        }
    }

    /// The refusal of a question that cannot be reviewed. It counts nothing.
    fn not_reviewable(reason: &str, by_id: bool) -> AgentError {
        // The approver's own text is about a statement.
        let reason = if reason == REASON_TOO_LONG {
            "too long to be reviewed (more than 200 lines, 8000 characters in all or 400 in one line)"
        } else {
            reason
        };
        let way = if by_id {
            "Change it in the tablex app"
        } else {
            "Narrow it with `port` or `kind`, change one connection with `connection_id`, or change it in the tablex app"
        };
        AgentError::invalid(format!("the question for this change is {reason}. {way}"))
    }

    const KEPT: &'static str = "Addresses, connection types, access settings and everything else stay as they are.";

    /// Whether a name the question shows has right-to-left letters.
    fn update_has_right_to_left(selection: &Selection) -> bool {
        let targets = selection.targets.iter().flat_map(|target| {
            let mut shown = vec![target.record.name.clone(), target.record.uri.clone(), target.type_name.clone()];
            shown.extend(records::user_of_uri(&target.record.uri));
            // The server line or the route: a host can be written encoded in the address, or in the tunnel's settings.
            shown.extend(new_connection::servers_of(&target.record.uri).into_iter().map(|(host, _)| host));
            if let Some(route) = &target.route {
                shown.extend(route.gateways.iter().map(|(_, at)| at.clone()));
                shown.extend(route.servers.iter().map(|(host, _)| host.clone()));
            }
            shown
        });
        let skipped = selection.skipped.iter().map(|skipped| skipped.one.name.clone());
        targets.chain(skipped).chain(selection.user.clone()).any(|text| text.chars().any(is_right_to_left))
    }

    const RIGHT_TO_LEFT: &'static str = "\n\nWarning: a name above has right-to-left letters, which can change how the text around it is displayed. Read it with care.";

    /// The question. Every name and address is a code span; characters without a shape of their
    /// own are spelled out, and right-to-left letters are announced.
    fn message(plan: &Plan) -> String {
        let label = |text: &str| code_span(&spell_out(text, false).0);
        let kind_type = |record: &SavedConnectionRecord, type_name: &str, production: bool| {
            let ty = if type_name.trim().is_empty() { "No type".to_owned() } else { label(type_name) };
            let mut text = format!(
                "Kind: {}\n\nAddress (the password is never part of it): {}\n\nConnection type: {ty}\n\n",
                label(&record.db_type),
                label(&record.uri),
            );
            if production {
                text.push_str("WARNING: this is a PRODUCTION connection.\n\n");
            }
            text
        };
        let (mut message, shown): (String, Vec<&str>) = match plan {
            Plan::Add { record, type_name, production, .. } => {
                let mut message = format!(
                    "An MCP client asks to ADD a connection to tablex. Nothing is added unless you accept. To add it, choose \"{CONNECTION_TITLE}\" and accept.\n\nName: {}\n\n{}",
                    label(&record.name),
                    kind_type(record, type_name, *production),
                );
                message.push_str(&format!("{}\n\n{}", Self::password_note(plan), Self::footer(plan, true)));
                (message, vec![&record.name, &record.uri, type_name])
            }
            Plan::Duplicate { copy, source_name, type_name, production, .. } => {
                let mut message = format!(
                    "An MCP client asks to COPY the connection {} as a new connection. Nothing is copied unless you accept. To copy it, choose \"{CONNECTION_TITLE}\" and accept.\n\nNew name: {}\n\n{}",
                    label(source_name),
                    label(&copy.name),
                    kind_type(copy, type_name, *production),
                );
                message.push_str(&format!("{}\n\n{}", Self::password_note(plan), Self::footer(plan, true)));
                (message, vec![&copy.name, source_name, &copy.uri, type_name])
            }
            Plan::Remove { record, type_name, production } => {
                let mut message = format!(
                    "An MCP client asks to REMOVE a connection from tablex. This cannot be undone. Nothing is removed unless you accept. To remove it, choose \"{CONNECTION_TITLE}\" and accept.\n\nName: {}\n\n{}",
                    label(&record.name),
                    kind_type(record, type_name, *production),
                );
                message.push_str(&Self::footer(plan, true));
                (message, vec![&record.name, &record.uri, type_name])
            }
            Plan::Update { selection, .. } => {
                let mut message = format!(
                    "{} Nothing is changed unless you accept. To change it, choose \"{CONNECTION_TITLE}\" and accept.\n\n{}\n\n",
                    Self::update_title(selection),
                    Self::password_note(plan),
                );
                for target in &selection.targets {
                    message.push_str(&Self::target_line(target, selection.user.as_deref(), &label, "\n\n"));
                    message.push_str("\n\n");
                }
                for skipped in &selection.skipped {
                    message.push_str(&Self::skipped_line(skipped, &label));
                    message.push_str("\n\n");
                }
                message.push_str(Self::KEPT);
                if Self::update_has_right_to_left(selection) {
                    message.push_str(Self::RIGHT_TO_LEFT);
                }
                (message, Vec::new())
            }
        };
        if shown.iter().any(|text| text.chars().any(is_right_to_left)) {
            message.push_str(Self::RIGHT_TO_LEFT);
        }
        message
    }

    /// The "Password: ..." line of a question (none for a removal).
    fn password_note(plan: &Plan) -> String {
        let saves = engine_connect::key_home::passwords_saved();
        match plan {
            Plan::Add { password: Some(_), .. } if !saves => "Password: one is given, but passwords are not being saved (Don't save passwords is on); the connection is added without one and tablex asks for it when connecting.",
            Plan::Add { password: Some(_), .. } => "Password: one is given; it is saved in tablex's credential store and not shown here.",
            Plan::Add { .. } => "Password: none is saved; tablex asks for it when connecting.",
            Plan::Duplicate { source, .. } if source.save_password && !saves => "Password: passwords are not being saved (Don't save passwords is on), so the copy has none and tablex asks for it when connecting.",
            Plan::Duplicate { source, .. } if source.save_password && records::uri_has_session_token(&source.uri) => "Password: the saved password and session token of the original are copied; they are not shown here.",
            Plan::Duplicate { source, .. } if source.save_password => "Password: the saved password of the original is copied; it is not shown here.",
            Plan::Duplicate { .. } => "Password: none (the original has none saved).",
            Plan::Remove { .. } => "",
            Plan::Update { password: Some(_), .. } if !saves => "Password: one is given, but passwords are not being saved (Don't save passwords is on); it is not saved and tablex asks for it when connecting.",
            Plan::Update { password: Some(_), .. } => "Password: a new one is given; it replaces the saved one in tablex's credential store and is not shown here.",
            Plan::Update { .. } => "Password: unchanged.",
        }
        .to_owned()
    }

    /// The closing sentence of a question: what agents may do on the new connection or the copy
    /// (`markdown`: names are code spans), or what a removal takes with it.
    fn footer(plan: &Plan, markdown: bool) -> String {
        match plan {
            Plan::Add { access, inherited, .. } => {
                let mut text = format!("Agent access on the new connection: {access}.");
                if let Some(inherited) = inherited {
                    let names: Vec<String> = inherited
                        .names
                        .iter()
                        .map(|name| if markdown { code_span(name) } else { name.clone() })
                        .collect();
                    text.push_str(&format!(
                        "\n\nThis address (the server by its host name and port, whatever the database; a different name for the same machine does not match) is already saved as {}, so the new connection is held to it:",
                        names.join(", ")
                    ));
                    if inherited.production {
                        text.push_str(" it takes that PRODUCTION connection type;");
                    }
                    if let Some(level) = inherited.level {
                        text.push_str(&format!(" its agent access is limited to {};", level.label()));
                    }
                    text.pop();
                    text.push('.');
                }
                text
            }
            Plan::Duplicate { access, .. } => {
                format!("Agent access on the copy: {access} (never more than the original has).")
            }
            Plan::Remove { .. } => "Its saved passwords and pinned objects are removed with it.".to_owned(),
            Plan::Update { .. } => Self::KEPT.to_owned(),
        }
    }

    /// What the user can do in the app instead of asking the agent, for a refusal.
    fn instead(change: &ConnectionChange<'_>) -> &'static str {
        match change {
            ConnectionChange::Add(_) => "add the connection in the tablex app (New Connection)",
            ConnectionChange::Duplicate { .. } => "copy the connection in the tablex app",
            ConnectionChange::Remove { .. } => "remove the connection in the tablex app",
            ConnectionChange::Update { .. } => UPDATE_INSTEAD,
        }
    }

    /// The same facts as [`message`](Self::message) for the app's dialog, as plain text (names are
    /// spelled, not marked up): the sentence that says what is asked, the production warning as the
    /// danger line, and the details in the block the dialog shows in monospace.
    fn app_question(plan: &Plan) -> ApprovalAsk {
        let name = |text: &str| spell_out(text, false).0;
        if let Plan::Update { selection, .. } = plan {
            let mut notes = vec![format!("{} Nothing is changed unless you approve.", Self::update_title(selection)), Self::password_note(plan)];
            notes.extend(selection.skipped.iter().map(|skipped| Self::skipped_line(skipped, &|text| text.to_owned())));
            notes.push(Self::KEPT.to_owned());
            if Self::update_has_right_to_left(selection) {
                notes.push(Self::RIGHT_TO_LEFT.trim_start().to_owned());
            }
            let production = selection.targets.iter().any(|target| target.production);
            return ApprovalAsk {
                title: CONNECTION_TITLE.to_owned(),
                danger: production.then(|| "a PRODUCTION connection is among them".to_owned()),
                // The saved password is overwritten: approved by a mouse click only.
                click_only: true,
                notes,
                statements: selection
                    .targets
                    .iter()
                    .map(|target| Self::target_line(target, selection.user.as_deref(), &name, "\n"))
                    .collect(),
                ..ApprovalAsk::default()
            };
        }
        let (what, record, type_name, production, first) = match plan {
            Plan::Add { record, type_name, production, .. } => (
                "An MCP client asks to ADD a connection to tablex. Nothing is added unless you approve.",
                record,
                type_name,
                *production,
                ("Name", name(&record.name)),
            ),
            Plan::Duplicate { copy, type_name, production, source_name, .. } => (
                "An MCP client asks to COPY a connection as a new connection. Nothing is copied unless you approve.",
                &**copy,
                type_name,
                *production,
                ("Copy of", name(source_name)),
            ),
            Plan::Remove { record, type_name, production } => (
                "An MCP client asks to REMOVE a connection from tablex. This cannot be undone. Nothing is removed unless you approve.",
                record,
                type_name,
                *production,
                ("Name", name(&record.name)),
            ),
            Plan::Update { .. } => unreachable!("asked about above"),
        };
        let mut lines = vec![format!("{}: {}", first.0, first.1)];
        if matches!(plan, Plan::Duplicate { .. }) {
            lines.push(format!("New name: {}", name(&record.name)));
        }
        lines.push(format!("Kind: {}", name(&record.db_type)));
        lines.push(format!("Address (the password is never part of it): {}", name(&record.uri)));
        lines.push(format!(
            "Connection type: {}",
            if type_name.trim().is_empty() { "No type".to_owned() } else { name(type_name) }
        ));
        let password = Self::password_note(plan);
        if !password.is_empty() {
            lines.push(password);
        }
        let mut notes = vec![what.to_owned(), Self::footer(plan, false)];
        let shown = [&record.name, &record.uri, type_name];
        if shown.iter().any(|text| text.chars().any(is_right_to_left)) {
            notes.push("Warning: a name above has right-to-left letters, which can change how the text around it is displayed. Read it with care.".to_owned());
        }
        ApprovalAsk {
            title: CONNECTION_TITLE.to_owned(),
            danger: production.then(|| "this is a PRODUCTION connection".to_owned()),
            // Removing cannot be undone: approved by a mouse click only.
            click_only: matches!(plan, Plan::Remove { .. }),
            notes,
            statements: vec![lines.join("\n")],
            ..ApprovalAsk::default()
        }
    }

    /// Both forms of the question about `plan`.
    fn question(plan: &Plan, change: &ConnectionChange<'_>) -> ConnectionQuestion {
        ConnectionQuestion {
            message: Self::message(plan),
            app: Self::app_question(plan),
            instead: Self::instead(change),
        }
    }

    /// Tells the running app; whatever comes back, the change was made.
    fn notify(&self) -> bool {
        self.app
            .as_ref()
            .is_some_and(|app| app.send(&Request::ConnectionsChanged {}).is_ok())
    }

    fn driver_missing(&self, db_type: &str) -> Option<String> {
        matches!(self.connector.driver_store().record(db_type), Ok(None)).then(|| {
            format!(
                "the {db_type} driver is not installed yet: install it from tablex's Driver Manager before connecting"
            )
        })
    }

    /// The new user name (already in `target.uri`) and `password` of one connection, and which of
    /// them were saved. The password goes first, so the record never claims one that was not
    /// saved; when the record then cannot be saved, the old password is put back.
    fn save_sign_in(&self, target: Target, password: Option<&str>) -> Result<Vec<String>, AgentError> {
        let Target { mut record, uri, .. } = target;
        let mut changed = Vec::new();
        if record.uri != uri {
            record.uri = uri;
            changed.push("user".to_owned());
        }
        let credentials = self.connector.credentials();
        let mut written = None;
        if let Some(password) = password {
            // Under the spelling of the id the password is saved with now, else the record's.
            let mut saved = None;
            for account in accounts_of(&record.id) {
                let old = credentials.load(SecretKind::Database, &account).map_err(|error| {
                    credentials_error(&self.connector, "the saved password could not be read, so nothing was changed", error)
                })?;
                if let Some(old) = old {
                    saved = Some((account, old));
                    break;
                }
            }
            let (account, old) = saved.map_or_else(|| (record.id.clone(), None), |(account, old)| (account, Some(old)));
            credentials.write(SecretKind::Database, &account, password).map_err(|error| {
                credentials_error(&self.connector, "the password could not be saved, so nothing was changed", error)
            })?;
            record.save_password = true;
            written = Some((account, old));
            changed.push("password".to_owned());
        }
        if changed.is_empty() {
            return Ok(changed);
        }
        record.updated_at = now();
        if let Err(error) = connection::upsert_connection(&record) {
            let restored = written.is_none_or(|(account, old)| match old {
                Some(old) => credentials.write(SecretKind::Database, &account, &old).is_ok(),
                None => credentials.delete(SecretKind::Database, &account).is_ok(),
            });
            let what = if restored {
                "the connection could not be saved, so nothing was changed"
            } else {
                "the connection could not be saved, but its new password was: set the sign-in again"
            };
            return Err(store_error(what, error));
        }
        Ok(changed)
    }

    /// Every target in turn: one that fails is reported and does not stop the others. An error
    /// only when all of them failed.
    fn apply_update(&self, selection: Selection, password: Option<String>) -> Result<ConnectionChanged, AgentError> {
        let saves = engine_connect::key_home::passwords_saved();
        let dropped = !saves && password.is_some();
        let password = password.filter(|_| saves);
        let updated: Vec<UpdatedConnection> = selection
            .targets
            .into_iter()
            .map(|target| {
                let connection_id = records::display_connection_id(&target.record.id);
                let name = target.record.name.clone();
                match self.save_sign_in(target, password.as_deref()) {
                    Ok(changed) => UpdatedConnection { connection_id, name, changed, error: None },
                    Err(error) => UpdatedConnection { connection_id, name, changed: Vec::new(), error: Some(error.to_string()) },
                }
            })
            .collect();
        if updated.iter().all(|one| one.error.is_some()) {
            let why: Vec<String> = updated
                .iter()
                .map(|one| format!("`{}`: {}", spell_out(&one.name, false).0, one.error.as_deref().unwrap_or_default()))
                .collect();
            return Err(AgentError::driver("connections.store_failed", why.join("; "), false));
        }
        Ok(ConnectionChanged {
            updated,
            skipped: selection
                .skipped
                .into_iter()
                .map(|Skipped { one, hidden }| if hidden { SkippedConnection { reason: HIDDEN_REASON.to_owned(), ..one } } else { one })
                .collect(),
            warning: dropped.then(|| NOT_SAVED.to_owned()),
            ..ConnectionChanged::default()
        })
    }

    /// Stores `record`, and `password` under its id first (a secret without a record is cleaned up
    /// when the record cannot be saved; a record never claims a password that was not stored).
    fn store(&self, mut record: SavedConnectionRecord, password: Option<&str>) -> Result<SavedConnectionRecord, AgentError> {
        let credentials = self.connector.credentials();
        record.save_password = password.is_some();
        if let Some(password) = password {
            credentials
                .write(SecretKind::Database, &record.id, password)
                .map_err(|error| credentials_error(&self.connector, "the password could not be saved, so the connection was not added", error))?;
        }
        if let Err(error) = connection::upsert_connection(&record) {
            if password.is_some() {
                let _ = credentials.delete(SecretKind::Database, &record.id);
            }
            return Err(store_error("the connection could not be saved", error));
        }
        Ok(record)
    }
}

impl ConnectionAdmin for ConnectionStore {
    fn update_targets(&self, request: &UpdateConnectionRequest) -> Result<Vec<String>, AgentError> {
        // Before anything is looked up: what is refused then says nothing about what is saved.
        self.approver.connection_change_still_allowed(UPDATE_INSTEAD).map_err(AgentError::WriteRefused)?;
        let selection = self.select(request)?;
        Ok(selection.targets.iter().map(|target| records::display_connection_id(&target.record.id)).collect())
    }

    fn check(&self, change: &ConnectionChange<'_>) -> Result<String, AgentError> {
        self.plan(change).map(|plan| Self::describe(&plan))
    }

    fn agent_settings(&self) -> Result<serde_json::Value, AgentError> {
        crate::agent_settings::read(self.connector.settings_path())
    }

    fn update_agent_settings(
        &self,
        request: &engine_agent::tools::UpdateAgentSettingsRequest,
        cancel: &CancelToken,
    ) -> Result<(engine_agent::tools::UpdateAgentSettingsResult, String), AgentError> {
        crate::agent_settings::update(self.connector.settings_path(), self.app.as_ref(), request, cancel)
    }

    fn approve(&self, change: &ConnectionChange<'_>, cancel: &CancelToken) -> ApprovalDecision {
        match self.plan(change) {
            Ok(plan) => self.approver.ask_connection_change(Self::question(&plan, change), cancel),
            Err(error) => ApprovalDecision::Refuse { reason: error.to_string() },
        }
    }

    fn apply(&self, change: &ConnectionChange<'_>) -> Result<ConnectionChanged, AgentError> {
        let _one_at_a_time = self.changing.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // The question may have waited a long time: the app's switch may be off by now.
        self.approver
            .connection_change_still_allowed(Self::instead(change))
            .map_err(|reason| AgentError::WriteRefused(format!("the change was approved, but it can no longer be made: {reason}")))?;
        // Looked at again: the name may be taken, the connection gone.
        let plan = self.plan(change)?;
        let mut changed = match plan {
            Plan::Add { record, password, .. } => {
                let saves = engine_connect::key_home::passwords_saved();
                let dropped = !saves && password.is_some();
                let record = self.store(record, password.filter(|_| saves).as_deref())?;
                ConnectionChanged {
                    connection_id: records::display_connection_id(&record.id),
                    password_saved: record.save_password,
                    app_notified: false,
                    warning: dropped
                        .then(|| NOT_SAVED.to_owned())
                        .or_else(|| self.driver_missing(&record.db_type)),
                    ..ConnectionChanged::default()
                }
            }
            Plan::Duplicate { source, copy, .. } => {
                let saves = engine_connect::key_home::passwords_saved();
                let mut password = None;
                if source.save_password && saves {
                    // Under the spelling of the id the secret was saved with.
                    for account in accounts_of(&source.id) {
                        password = self
                            .connector
                            .credentials()
                            .load(SecretKind::Database, &account)
                            .map_err(|error| credentials_error(&self.connector, "the saved password of the original could not be read, so nothing was copied", error))?;
                        if password.is_some() {
                            break;
                        }
                    }
                }
                let dropped = source.save_password && !saves;
                // Temporary DynamoDB keys: the secret key and its session token are copied together or not at all.
                let temporary = source.save_password && saves && records::uri_has_session_token(&source.uri);
                let mut token = None;
                if temporary {
                    for account in accounts_of(&source.id) {
                        token = self
                            .connector
                            .credentials()
                            .load(SecretKind::SessionToken, &account)
                            .map_err(|error| credentials_error(&self.connector, "the saved session token of the original could not be read, so nothing was copied", error))?;
                        if token.is_some() {
                            break;
                        }
                    }
                }
                let missing = source.save_password && saves && (password.is_none() || temporary && token.is_none());
                if missing {
                    (password, token) = (None, None);
                }
                let mut record = self.store(*copy, password.as_deref())?;
                let mut token_warning = None;
                if let Some(token) = token {
                    if self.connector.credentials().write(SecretKind::SessionToken, &record.id, &token).is_err() {
                        let _ = self.connector.credentials().delete(SecretKind::Database, &record.id);
                        record.save_password = false;
                        connection::upsert_connection(&record).map_err(|error| store_error("the copy was added, but its secrets could not be saved: set them in tablex", error))?;
                        token_warning = Some("the session token could not be saved, so the copy has neither it nor the secret key".to_owned());
                    }
                }
                ConnectionChanged {
                    connection_id: records::display_connection_id(&record.id),
                    password_saved: record.save_password,
                    app_notified: false,
                    warning: missing
                        .then(|| match temporary {
                            true => "the original's saved secret key or session token was not found, so the copy has neither".to_owned(),
                            false => "the original's saved password was not found, so the copy has none".to_owned(),
                        })
                        .or_else(|| dropped.then(|| NOT_SAVED.to_owned()))
                        .or(token_warning)
                        .or_else(|| self.driver_missing(&record.db_type)),
                    ..ConnectionChanged::default()
                }
            }
            Plan::Remove { record, .. } => {
                // The record goes first, with its memberships and pinned objects; then the secrets.
                connection::delete_connection(&record.id).map_err(|error| store_error("the connection could not be removed", error))?;
                // Every spelling of the id is cleared, whatever happens to the others.
                let mut warning = None;
                for account in accounts_of(&record.id) {
                    if let Err(error) = self.connector.credentials().delete_all(&account) {
                        warning.get_or_insert(removal_warning(&error));
                    }
                }
                ConnectionChanged {
                    connection_id: records::display_connection_id(&record.id),
                    password_saved: false,
                    app_notified: false,
                    warning,
                    ..ConnectionChanged::default()
                }
            }
            Plan::Update { selection, password } => self.apply_update(selection, password)?,
        };
        changed.app_notified = self.notify();
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connector(command: Option<&str>) -> Connector {
        let dir = std::env::temp_dir();
        let connector = Connector::new(std::sync::Arc::new(engine_driver_host::InstalledDriverStore::new(&dir)));
        match command {
            Some(command) => connector.with_keychain_command(command.into()),
            None => connector,
        }
    }

    #[test]
    fn a_keychain_that_would_ask_the_user_is_told_with_the_fix_and_other_errors_stay_unavailable() {
        let command = "'/Users/a b/tablex-mcp' --authorize-keychain";
        let blocked = credentials_error(
            &connector(Some(command)),
            "the password could not be saved",
            CredentialError::InteractionNotAllowed,
        );
        assert_eq!(blocked.code(), "credentials.keychain_access_needed");
        let text = blocked.to_string();
        assert!(text.contains("Allow Keychain access") && text.contains(command), "{text}");
        assert!(!text.contains("could not be saved"), "{text}");
        let other = credentials_error(
            &connector(None),
            "the password could not be saved",
            CredentialError::Platform("locked".into()),
        );
        assert_eq!(other.code(), "credentials.unavailable");
    }

    #[test]
    fn a_locked_master_password_is_told_as_locked_not_as_an_unreadable_store() {
        let locked = credentials_error(&connector(None), "the saved password of the original could not be read", CredentialError::Locked);
        assert_eq!(locked.code(), "credentials.locked");
        let text = locked.to_string();
        assert!(text.contains("unlock tablex") && text.contains("master password is on"), "{text}");
    }

    #[test]
    fn a_removed_connection_whose_old_item_needs_the_user_says_it_stays_not_that_it_cannot_be_read() {
        let text = removal_warning(&CredentialError::InteractionNotAllowed);
        assert!(text.contains("stays") && text.contains("Keychain Access") && !text.contains("cannot read"), "{text}");
        assert!(!text.contains("cannot read"), "{text}");
        let other = removal_warning(&CredentialError::Platform("keychain locked".into()));
        assert!(other.ends_with("could not be cleared: keychain locked"), "{other}");
    }

    #[test]
    fn removing_a_connection_is_click_only_in_the_app_and_adding_is_not() {
        let new = NewConnection {
            name: "shop".into(),
            kind: ConnectionKind::Sqlite,
            uri: None,
            host: None,
            port: None,
            database: None,
            user: None,
            path: Some(std::env::temp_dir().join("shop.db").to_string_lossy().into_owned()),
            tls: None,
            connection_type: "development".into(),
        };
        let record = new_connection::build_record(&new, "id-1", 0.0).unwrap();
        let remove = Plan::Remove { record: record.clone(), type_name: "Development".into(), production: false };
        assert!(ConnectionStore::app_question(&remove).click_only);
        let add = Plan::Add {
            record,
            password: None,
            type_name: "Development".into(),
            production: false,
            access: "Off".into(),
            inherited: None,
        };
        assert!(!ConnectionStore::app_question(&add).click_only);
    }
}
