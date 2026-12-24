//! The cards of the quick preview that list facts: a connection row, a MongoDB collection or view, a Redis key (see `quick_preview`).
//!
//! * a connection: read from what the app already holds (the saved connection without its password, its type and overrides, the sidebar
//!   groups, the route, the live session): no server round trip;
//! * a MongoDB collection: `listCollections` (type and options), `collStats` and the indexes the Indexes folder lists, through the
//!   read-only command the driver runs; a part the account may not read is told in one line and the rest is still shown;
//! * a Redis key: the `redis.key_info` read the key tab makes (type, TTL, length, encoding, memory); the value is never read.
//!
//! The parts that turn replies into [`Facts`] are plain functions of the replies, so a test feeds them what a server says.

use engine_connect::profile::{AgentLevel, ConnectionType};

use super::data_dictionary::job::MongoSource;
use super::table_stats::format_bytes;
use super::*;
use crate::connections::{ConnectionKind, SavedConnection};
use crate::mongo_admin::MongoIndexInfo;
use crate::redis::{KeyInfo, KeyType};

/// Indexes the card lists; the rest is counted.
const MAX_INDEXES: usize = 12;
/// The longest reason a note quotes.
const REASON_LIMIT: usize = 140;

/// One `label  value` line of a card.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Fact {
    pub(super) label: String,
    pub(super) value: String,
    /// The environment of a connection, drawn as its badge before the value.
    pub(super) tag: Option<ConnectionType>,
    /// A count or a size: numbers that follow each other line up on the right.
    pub(super) numeric: bool,
}

/// An entry of a card's list.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ListItem {
    pub(super) name: String,
    pub(super) detail: String,
    /// What is worth seeing at a glance (a unique index, a TTL).
    pub(super) marks: Vec<String>,
}

/// What a card lists.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Facts {
    pub(super) title: String,
    /// The logo of a connection's database type.
    pub(super) kind: Option<ConnectionKind>,
    pub(super) rows: Vec<Fact>,
    /// A list under the rows (the indexes of a collection): its heading, its entries and the line that counts the rest.
    pub(super) list_heading: Option<String>,
    pub(super) list: Vec<ListItem>,
    pub(super) list_more: Option<String>,
    /// What could not be read, one line each.
    pub(super) notes: Vec<String>,
}

impl Facts {
    fn new(title: impl Into<String>) -> Self {
        Self { title: title.into(), ..Self::default() }
    }

    fn row(&mut self, label: impl Into<String>, value: impl Into<String>) {
        self.rows.push(Fact { label: label.into(), value: value.into(), tag: None, numeric: false });
    }

    fn number(&mut self, label: impl Into<String>, value: impl Into<String>) {
        self.rows.push(Fact { label: label.into(), value: value.into(), tag: None, numeric: true });
    }

    /// The value of the row called `label`.
    #[cfg(test)]
    pub(super) fn value(&self, label: &str) -> Option<&str> {
        self.rows.iter().find(|row| row.label == label).map(|row| row.value.as_str())
    }

    /// Every word the card shows (rows, list and notes): what a test looks a value or a secret up in.
    #[cfg(test)]
    pub(super) fn text(&self) -> String {
        let rows = self.rows.iter().map(|row| format!("{} {}", row.label, row.value));
        let list = self.list.iter().map(|item| format!("{} {} {}", item.name, item.detail, item.marks.join(" ")));
        std::iter::once(self.title.clone()).chain(rows).chain(list).chain(self.notes.iter().cloned()).collect::<Vec<_>>().join("\n")
    }
}

fn yes_no(on: bool) -> String {
    if on { t!("quick_preview.answer_yes") } else { t!("quick_preview.answer_no") }.into_owned()
}

/// `12,840`.
fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn reason(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() > REASON_LIMIT {
        format!("{}…", line.chars().take(REASON_LIMIT).collect::<String>())
    } else {
        line.to_owned()
    }
}

// ---- a connection ---------------------------------------------------------------------------------

impl AppRoot {
    /// The facts of the connection row `connection`: `None` when it is not a saved connection.
    pub(super) fn connection_facts(&self, connection: &str) -> Option<Facts> {
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection))?;
        let key = saved.id.to_string();
        let effective = self.effective_for(&key);
        let mut facts = Facts::new(saved.name.clone());
        facts.kind = Some(saved.kind);
        let mut info = crate::connection_dashboard::connection_info(saved);
        self.show_project_variables(&key, &mut info);
        for row in info {
            facts.row(row.label, row.value);
        }
        let driver = self.driver_ui.records.get(saved.kind.driver_id());
        let driver_text = match driver {
            Some(record) if !record.version.is_empty() => format!("{} {}", record.id, record.version),
            Some(record) => record.id.clone(),
            None => saved.kind.driver_id().to_owned(),
        };
        facts.row(t!("quick_preview.conn_driver"), driver_text);
        if let Some(ty) = effective.connection_type.clone() {
            facts.rows.push(Fact { label: t!("quick_preview.conn_environment").into_owned(), value: ty.name.clone(), tag: Some(ty), numeric: false });
        }
        if let Some(group) = self.connection_group_path(&key) {
            facts.row(t!("quick_preview.conn_group"), group);
        }
        if !saved.kind.is_file_database() {
            let route = self.route_settings_of(saved);
            // What is off says nothing and is left out; read only and agent access always show, for safety.
            if route.enabled {
                let port = Some(route.port.trim()).filter(|port| !port.is_empty() && *port != "22").map(|port| format!(":{port}")).unwrap_or_default();
                let jumps = if route.jumps.is_empty() { String::new() } else { format!(" · {}", t!("tunnel_route.jump_other", count = route.jumps.len())) };
                facts.row(t!("quick_preview.conn_ssh"), format!("{}@{}{port}{jumps}", route.user.trim(), route.host.trim()));
            }
            if route.proxy.enabled {
                facts.row(t!("quick_preview.conn_proxy"), route.proxy.describe());
            }
            if let Some(tls) = tls_text(saved) {
                facts.row(t!("quick_preview.conn_tls"), tls);
            }
        }
        facts.row(t!("quick_preview.conn_read_only"), yes_no(effective.read_only));
        facts.row(t!("quick_preview.conn_agent"), crate::agent_access::level_label(AgentLevel::from_access(effective.agent_access)).into_owned());
        if self.sessions.is_connected(&key) {
            if let Some(version) = self.driver_runtime.server_versions.get(&key) {
                facts.row(t!("quick_preview.conn_server_version"), crate::connection_dashboard::server_version_text(*version));
            }
            match self.sessions.connected_since(&key) {
                Some(since) => facts.row(t!("quick_preview.conn_connected_since"), connected_since_text(since)),
                None => facts.row(t!("quick_preview.conn_status"), tstatic!("overview.connected")),
            }
        } else {
            facts.row(t!("quick_preview.conn_status"), tstatic!("overview.disconnected"));
        }
        Some(facts)
    }

    /// A project connection keeps `${DB_HOST}` in its file: the card says the variable, not what it expanded to (a value that may be
    /// private to the machine). Only the fields the card shows.
    fn show_project_variables(&self, connection: &str, info: &mut [crate::connection_dashboard::InfoRow]) {
        let Some((project, found)) = self.projects.connection(connection) else { return };
        let Some(table) = project.project.as_ref().ok().and_then(|project| project.slots.iter().find(|slot| slot.slug == found.slug)).and_then(|slot| slot.table.as_ref().ok()) else { return };
        let variable = |key: &str| table.get(key).and_then(|value| value.as_str()).filter(|text| text.contains("${")).map(str::to_owned);
        for row in info.iter_mut() {
            let raw = match row.label {
                label if label == tstatic!("overview.info_host") => variable("host").map(|host| match row.value.rsplit_once(':') {
                    Some((_, port)) => format!("{host}:{port}"),
                    None => host,
                }),
                label if label == tstatic!("overview.info_user") => variable("user"),
                label if label == tstatic!("overview.info_database") => variable("database"),
                label if label == tstatic!("overview.info_file") => variable("path"),
                _ => None,
            };
            if let Some(raw) = raw {
                row.value = raw;
            }
        }
    }

    /// `Parent / Group` of the sidebar group the connection sits in.
    fn connection_group_path(&self, connection: &str) -> Option<String> {
        let preferences = self.navigator.preferences();
        let mut current = preferences.connections.iter().find(|item| item.id == connection)?.group.clone();
        let mut names = Vec::new();
        while let Some(id) = current.take() {
            let group = preferences.groups.iter().find(|group| group.id == id)?;
            names.push(group.name.clone());
            current = group.parent.clone();
            if names.len() > 16 {
                break;
            }
        }
        names.reverse();
        (!names.is_empty()).then(|| names.join(" / "))
    }

    /// The SSH tunnel and proxy of a connection: the live tunnel's, else what the app holds for a fixture, else the stored record's
    /// (a project connection's is its file's). No secret is in them.
    fn route_settings_of(&self, saved: &SavedConnection) -> crate::ssh_tunnel::SshSettings {
        let key = saved.id.to_string();
        if let Some(live) = self.tunnel_ui.live.get(&key) {
            return live.access.settings.clone();
        }
        if let Some(settings) = self.tunnel_ui.settings_override.get(&key) {
            return settings.clone();
        }
        if self.scenario_ui.service.is_some() {
            return Default::default();
        }
        let record = self.project_record(&key).or_else(|| {
            engine_storage::connection::get_connection(&key.to_uppercase()).ok().flatten().or_else(|| engine_storage::connection::get_connection(&key).ok().flatten())
        });
        record.map(|record| crate::ssh_tunnel::SshSettings::from_network_json(&record.network_settings_json)).unwrap_or_default()
    }
}

/// TLS of a connection when it is on, with the mode its driver names. `None` when it is off, and for a file database.
fn tls_text(saved: &SavedConnection) -> Option<String> {
    use crate::connection_tls::{TlsFamily, TlsMode};
    if saved.kind.is_file_database() {
        return None;
    }
    let form = crate::connection_form::ConnectionFormState::from_saved(saved);
    match TlsFamily::of(saved.kind) {
        Some(family) => match form.tls.mode {
            TlsMode::Disable => None,
            TlsMode::Default => Some(family.label(TlsMode::Default).to_owned()),
            mode => Some(t!("quick_preview.conn_tls_on", mode = family.label(mode)).into_owned()),
        },
        None => (form.secure || uri_option_on(&saved.uri, "tls")).then(|| t!("quick_preview.state_on").into_owned()),
    }
}

/// Whether the URI's query says `name=true` (or `1`).
fn uri_option_on(uri: &str, name: &str) -> bool {
    let Some(query) = uri.split('#').next().and_then(|rest| rest.split_once('?')).map(|(_, query)| query) else { return false };
    query.split('&').filter_map(|pair| pair.split_once('=')).any(|(key, value)| key.eq_ignore_ascii_case(name) && (value.eq_ignore_ascii_case("true") || value == "1"))
}

/// `2026-12-08 09:41`, in the computer's time zone.
pub(super) fn connected_since_text(since: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(since).format("%Y-%m-%d %H:%M").to_string()
}

// ---- a MongoDB collection -------------------------------------------------------------------------

/// A number of a reply: plain, or canonical Extended JSON (`{"$numberLong": "3"}`).
fn number(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::Object(map) => ["$numberInt", "$numberLong", "$numberDouble", "$numberDecimal"].into_iter().find_map(|key| map.get(key)?.as_str()?.parse::<f64>().ok()),
        _ => None,
    }
}

fn whole(value: &serde_json::Value) -> Option<u64> {
    number(value).filter(|number| *number >= 0.0).map(|number| number as u64)
}

/// A server's refusal in a reply (`ok: 0`), else the reply.
fn accepted(reply: Result<Option<serde_json::Value>, String>) -> Result<Option<serde_json::Value>, String> {
    let Some(reply) = reply? else { return Ok(None) };
    if number(&reply["ok"]) == Some(1.0) {
        return Ok(Some(reply));
    }
    let message = reply["errmsg"].as_str().or_else(|| reply["codeName"].as_str()).unwrap_or("the server refused the command");
    Err(crate::sessions::redact_secrets(&reason(message)))
}

/// What the server said to the three reads of a collection card.
struct MongoReads {
    /// `listCollections` of the one collection: its entry, `None` when the driver cannot run commands.
    listed: Result<Option<serde_json::Value>, String>,
    /// `collStats`; not asked of a view.
    stats: Option<Result<Option<serde_json::Value>, String>>,
    /// The indexes of the Indexes folder; not asked of a view.
    indexes: Option<Result<Vec<MongoIndexInfo>, String>>,
}

/// The blocking reads of a collection card, off the UI thread.
pub(super) fn read_collection(source: &mut dyn MongoSource, database: &str, collection: &str) -> Result<Facts, String> {
    let listed = accepted(source.command(serde_json::json!({ "listCollections": 1, "filter": { "name": collection } })))
        .map(|reply| reply.map(|reply| reply["cursor"]["firstBatch"][0].clone()));
    let view = matches!(&listed, Ok(Some(entry)) if entry["type"].as_str() == Some("view"));
    let (stats, indexes) = if view {
        (None, None)
    } else {
        (Some(accepted(source.command(serde_json::json!({ "collStats": collection })))), Some(source.indexes(collection).map_err(|error| reason(&error))))
    };
    mongo_facts(database, collection, MongoReads { listed, stats, indexes })
}

fn mongo_facts(database: &str, collection: &str, reads: MongoReads) -> Result<Facts, String> {
    // Every read failed: there is nothing to show but why.
    let failures = [reads.listed.as_ref().err(), reads.stats.as_ref().and_then(|stats| stats.as_ref().err()), reads.indexes.as_ref().and_then(|indexes| indexes.as_ref().err())];
    let attempted = 1 + usize::from(reads.stats.is_some()) + usize::from(reads.indexes.is_some());
    if failures.iter().flatten().count() == attempted {
        return Err(failures.iter().flatten().next().map(|error| (*error).clone()).unwrap_or_default());
    }
    let entry = reads.listed.as_ref().ok().and_then(Option::as_ref).filter(|entry| entry.is_object());
    let options = entry.map(|entry| &entry["options"]).filter(|options| options.is_object());
    let stats = reads.stats.as_ref().and_then(|stats| stats.as_ref().ok()).and_then(Option::as_ref);
    let kind = entry.and_then(|entry| entry["type"].as_str()).unwrap_or("collection");
    let capped = stats.and_then(|stats| stats["capped"].as_bool()).or_else(|| options.and_then(|options| options["capped"].as_bool()));
    let mut facts = Facts::new(format!("{database}.{collection}"));
    let type_text = match (kind, capped) {
        ("view", _) => t!("quick_preview.mongo_view"),
        ("timeseries", _) => t!("quick_preview.mongo_time_series"),
        (_, Some(true)) => t!("quick_preview.mongo_capped_collection"),
        _ => t!("quick_preview.mongo_collection"),
    };
    facts.row(t!("quick_preview.mongo_type"), type_text);
    if kind == "view" {
        if let Some(source) = options.and_then(|options| options["viewOn"].as_str()) {
            facts.row(t!("quick_preview.mongo_view_on"), source);
        }
        if let Some(stages) = options.and_then(|options| options["pipeline"].as_array()) {
            facts.row(t!("quick_preview.mongo_pipeline"), t!("quick_preview.mongo_stages", count = stages.len(), s = crate::i18n::inflect(stages.len() as i64, "", "s")));
        }
        return Ok(facts);
    }
    if let Some(stats) = stats {
        if let Some(count) = whole(&stats["count"]) {
            facts.number(t!("quick_preview.mongo_documents"), grouped(count));
        }
        for (label, field) in [(t!("quick_preview.mongo_data_size"), "size"), (t!("quick_preview.mongo_storage_size"), "storageSize"), (t!("quick_preview.mongo_avg_size"), "avgObjSize")] {
            if let Some(bytes) = whole(&stats[field]) {
                facts.number(label, format_bytes(bytes));
            }
        }
    }
    // The flags are said only when they are true.
    if capped == Some(true) {
        let limit = stats.and_then(|stats| whole(&stats["maxSize"])).or_else(|| options.and_then(|options| whole(&options["size"])));
        let value = match limit {
            Some(limit) => t!("quick_preview.mongo_capped_max", size = format_bytes(limit)).into_owned(),
            None => yes_no(true),
        };
        facts.row(t!("quick_preview.mongo_capped"), value);
    }
    if kind == "timeseries" || options.is_some_and(|options| options["timeseries"].is_object()) {
        facts.row(t!("quick_preview.mongo_time_series_flag"), yes_no(true));
    }
    if options.is_some_and(|options| options["validator"].is_object()) {
        facts.row(t!("quick_preview.mongo_validator"), yes_no(true));
    }
    match &reads.stats {
        Some(Err(error)) => facts.notes.push(t!("quick_preview.mongo_stats_unreadable", reason = error).into_owned()),
        Some(Ok(None)) => facts.notes.push(t!("quick_preview.mongo_stats_unavailable").into_owned()),
        _ => {}
    }
    match &reads.indexes {
        Some(Ok(indexes)) => {
            facts.list_heading = Some(t!("quick_preview.mongo_indexes", count = indexes.len()).into_owned());
            facts.list = indexes.iter().take(MAX_INDEXES).map(index_item).collect();
            if indexes.len() > MAX_INDEXES {
                facts.list_more = Some(t!("quick_preview.mongo_more_indexes", count = indexes.len() - MAX_INDEXES).into_owned());
            }
        }
        Some(Err(error)) => facts.notes.push(t!("quick_preview.mongo_indexes_unreadable", reason = error).into_owned()),
        None => {}
    }
    Ok(facts)
}

/// An index on the card: the keys and flags the Indexes folder says, with unique and TTL set apart.
fn index_item(info: &MongoIndexInfo) -> ListItem {
    let unique = info.unique.then(|| t!("sidebar.mongo_index_unique").into_owned());
    let ttl = info.ttl_seconds.map(|seconds| t!("sidebar.mongo_index_ttl", seconds = seconds).into_owned());
    let detail = super::mongo_index_tree::detail(&MongoIndexInfo { unique: false, ttl_seconds: None, ..info.clone() });
    ListItem { name: info.name.clone(), detail, marks: unique.into_iter().chain(ttl).collect() }
}

/// The answers of the scenario fixture's MongoDB server (no driver session in a scenario): the same replies a server gives, so the card
/// reads them through the code a real one does.
pub(super) struct FixtureMongo {
    pub(super) indexes: Result<Vec<MongoIndexInfo>, String>,
}

impl MongoSource for FixtureMongo {
    fn collections(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn validator(&mut self, _collection: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn sample(&mut self, _collection: &str, _size: u32, _cancel: &std::sync::atomic::AtomicBool) -> Result<crate::mongo_sample::Sample, String> {
        Ok(Default::default())
    }

    fn indexes(&mut self, _collection: &str) -> Result<Vec<MongoIndexInfo>, String> {
        self.indexes.clone()
    }

    fn command(&mut self, command: serde_json::Value) -> Result<Option<serde_json::Value>, String> {
        let name = command.as_object().and_then(|object| object.keys().next().cloned()).unwrap_or_default();
        Ok(Some(match name.as_str() {
            "listCollections" => serde_json::json!({
                "ok": { "$numberDouble": "1.0" },
                "cursor": { "firstBatch": [{ "name": command["filter"]["name"], "type": "collection", "options": { "validator": { "$jsonSchema": { "bsonType": "object" } } } }] },
            }),
            _ => serde_json::json!({
                "ok": { "$numberDouble": "1.0" },
                "capped": false,
                "count": { "$numberInt": "12840" },
                "size": { "$numberLong": "3145728" },
                "storageSize": { "$numberLong": "1572864" },
                "avgObjSize": { "$numberInt": "245" },
            }),
        }))
    }
}

// ---- a Redis key ----------------------------------------------------------------------------------

/// The facts of the key `display` of database `db` from what `redis.key_info` read.
pub(super) fn redis_facts(display: &str, db: &str, info: &KeyInfo) -> Facts {
    let mut facts = Facts::new(display);
    facts.row(t!("quick_preview.redis_database"), format!("db{db}"));
    facts.row(t!("quick_preview.redis_type"), info.type_name.clone());
    facts.row(
        t!("quick_preview.redis_ttl"),
        match info.ttl {
            Some(seconds) => crate::redis::format_ttl(seconds),
            None => t!("redis.no_expiry").into_owned(),
        },
    );
    if let Some(encoding) = &info.encoding {
        facts.row(t!("quick_preview.redis_encoding"), encoding.clone());
    }
    if let Some(length) = info.length {
        let elements = match info.key_type() {
            Some(KeyType::String) => t!("redis.bytes", length = length, s = crate::i18n::inflect(length, "", "s")).into_owned(),
            Some(key_type) => crate::redis::count_label(length, key_type),
            None => t!("redis.items", length = length).into_owned(),
        };
        facts.number(t!("quick_preview.redis_elements"), elements);
    }
    match info.memory.and_then(|bytes| u64::try_from(bytes).ok()) {
        Some(bytes) => facts.number(t!("quick_preview.redis_memory"), format_bytes(bytes)),
        None => facts.notes.push(t!("quick_preview.redis_memory_unavailable").into_owned()),
    }
    facts
}

/// What the key tab says of a failed `redis.key_info`, for the card.
pub(super) fn redis_error(error: &super::drivers::DriverQueryError) -> String {
    let gone = matches!(error, super::drivers::DriverQueryError::Driver(engine_driver_host::LoaderError::DriverRejected { code, .. }) if code == "query.key_not_found");
    if gone {
        t!("redis.this_key_no_longer_exists").into_owned()
    } else {
        crate::sessions::redact_secrets(&error.to_string())
    }
}
