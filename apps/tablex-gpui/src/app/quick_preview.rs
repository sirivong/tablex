//! Quick structure preview: a card with the columns of a table, view or materialized view (name, type, null, key, comment) and the
//! estimates the tree already read (rows, size, comment), without opening a tab. The rows of a connection, a MongoDB collection or view
//! and a Redis key have a card of facts too (see `quick_facts`), shown, cached and dropped the same way.
//!
//! * hovering such a row for a moment (the tooltip delay) shows the card, and it goes when the pointer leaves;
//! * Space on the selected row shows it next to the tree, stays while the selection moves (it follows an arrow key to the next row that
//!   has one), and Space again, Esc, or a selection that has none closes it.
//!
//! The columns come from metadata that is already loaded when it can be (a table tab whose Properties were read, or a card shown a
//! moment ago: a small cache, dropped when the tree refreshes), else one `describe_object` on the connection's session, off the UI
//! thread. The read belongs to the card: closing the card drops the task, so a pointer that moved on does not keep a read waiting, and its
//! answer is not applied. Every SQL driver that describes tables is covered; a driver that does not gets no card. A connection's card reads
//! nothing from the server; a collection's and a key's are read like a table's.

use std::sync::Arc;

use engine_driver_api::sql::TableProperties;
use gpui::{Entity, Subscription, Task, WeakEntity};

use super::data_dictionary::job::{MongoSource, SessionMongo};
use super::mongo_admin::MongoNodeTarget;
use super::object_actions::ObjectKind;
use super::quick_facts::{self, Facts};
use super::redis::RedisTarget;
use super::*;
use crate::properties_model::PropertiesKey;
#[cfg(test)]
use crate::redis::KeyInfo;

/// Columns the card lists; the rest is counted.
const MAX_COLUMNS: usize = 16;
/// Reads kept for the next card.
const CACHE: usize = 16;
const CARD_WIDTH: f32 = 520.0;

/// A row whose facts were read, on the session they were read on.
#[derive(Clone, PartialEq)]
struct FactsKey {
    id: NavigatorNodeId,
    session: u64,
}

/// A cache of the last [`CACHE`] reads, the one used last at the end.
fn lru_get<K: PartialEq, V>(cache: &mut Vec<(K, Arc<V>)>, key: &K) -> Option<Arc<V>> {
    let at = cache.iter().position(|(cached, _)| cached == key)?;
    let entry = cache.remove(at);
    let found = Arc::clone(&entry.1);
    cache.push(entry);
    Some(found)
}

fn lru_put<K: PartialEq, V>(cache: &mut Vec<(K, Arc<V>)>, key: K, value: Arc<V>) {
    cache.retain(|(cached, _)| *cached != key);
    cache.push((key, value));
    if cache.len() > CACHE {
        cache.remove(0);
    }
}

/// What the app keeps for the card.
#[derive(Default)]
pub(super) struct QuickPreviewState {
    /// Descriptions read for a card, the last one used last.
    cache: Vec<(PropertiesKey, Arc<TableProperties>)>,
    /// The facts read for a collection or a key, the last one used last.
    facts: Vec<(FactsKey, Arc<Facts>)>,
    /// The card Space opened: its row and the card.
    pinned: Option<(NavigatorNodeId, Entity<QuickPreviewCard>)>,
    /// Descriptions and facts asked of the driver (tests count them).
    #[cfg(test)]
    pub(super) reads: usize,
    /// What answers a collection card's reads in a test (no MongoDB server in the tests that are not live).
    #[cfg(test)]
    pub(super) mongo_source: Option<Arc<dyn Fn() -> Box<dyn MongoSource> + Send + Sync>>,
    /// What answers a key card's read in a test, given the key's raw name.
    #[cfg(test)]
    #[allow(clippy::type_complexity)] // the seam of a test: one closure
    pub(super) redis_info: Option<Arc<dyn Fn(&str) -> Result<Option<KeyInfo>, String> + Send + Sync>>,
}

impl QuickPreviewState {
    fn cached(&mut self, key: &PropertiesKey) -> Option<Arc<TableProperties>> {
        lru_get(&mut self.cache, key)
    }

    fn remember(&mut self, key: PropertiesKey, properties: Arc<TableProperties>) {
        lru_put(&mut self.cache, key, properties);
    }

    /// The tree refreshed (a node, a connection, a structure change): what was read may be out of date.
    pub(super) fn forget(&mut self) {
        self.cache.clear();
        self.facts.clear();
    }

    /// Facts kept for the next card (tests).
    #[cfg(test)]
    pub(super) fn facts_len(&self) -> usize {
        self.facts.len()
    }

    /// The row the pinned card is of.
    pub(super) fn pinned_row(&self) -> Option<&NavigatorNodeId> {
        self.pinned.as_ref().map(|(id, _)| id)
    }
}

/// How a card's read starts.
enum Started {
    Ready(Arc<TableProperties>),
    Facts(Arc<Facts>),
    Failed(String),
    Pending(Task<()>),
}

enum Phase {
    Loading,
    Ready(Arc<TableProperties>),
    /// The card of a connection, a collection or a key.
    Facts(Arc<Facts>),
    Failed(String),
}

pub(in crate::app) struct QuickPreviewCard {
    root: WeakEntity<AppRoot>,
    id: NavigatorNodeId,
    phase: Phase,
    /// The read in flight; dropped with the card.
    _load: Option<Task<()>>,
    /// Redraws the card when the app changes (the estimates of the tree arrive after the card is shown).
    _observe: Option<Subscription>,
}

impl QuickPreviewCard {
    /// A card that reads nothing yet: [`Self::start`] begins.
    fn unstarted(root: WeakEntity<AppRoot>, id: NavigatorNodeId) -> Self {
        Self { root, id, phase: Phase::Loading, _load: None, _observe: None }
    }

    fn begin(&mut self, started: Started, root: Option<Entity<AppRoot>>, cx: &mut Context<Self>) {
        match started {
            Started::Ready(properties) => self.phase = Phase::Ready(properties),
            Started::Facts(facts) => self.phase = Phase::Facts(facts),
            Started::Failed(error) => self.phase = Phase::Failed(error),
            Started::Pending(task) => self._load = Some(task),
        }
        self._observe = root.map(|root| cx.observe(&root, |_, _, cx| cx.notify()));
    }

    /// A card for the row `id`, made while no `AppRoot` update is running (a tooltip): it asks the app for its read itself.
    pub(in crate::app) fn show(root: WeakEntity<AppRoot>, id: NavigatorNodeId, cx: &mut gpui::App) -> Entity<Self> {
        cx.new(|cx| {
            let mut card = Self::unstarted(root.clone(), id.clone());
            let card_handle = cx.weak_entity();
            let started = root.update(cx, |root, root_cx| root.quick_preview_read(id, card_handle, root_cx)).ok().flatten();
            let entity = root.upgrade();
            if let Some(started) = started {
                card.begin(started, entity, cx);
            }
            card
        })
    }

    fn finish(&mut self, result: Result<Arc<TableProperties>, String>, cx: &mut Context<Self>) {
        self.phase = match result {
            Ok(properties) => Phase::Ready(properties),
            Err(error) => Phase::Failed(error),
        };
        cx.notify();
    }

    fn finish_facts(&mut self, result: Result<Arc<Facts>, String>, cx: &mut Context<Self>) {
        self.phase = match result {
            Ok(facts) => Phase::Facts(facts),
            Err(error) => Phase::Failed(error),
        };
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::app) fn facts_for_test(&self) -> Option<Arc<Facts>> {
        match &self.phase {
            Phase::Facts(facts) => Some(Arc::clone(facts)),
            _ => None,
        }
    }

    /// The error a card that failed shows.
    #[cfg(test)]
    pub(in crate::app) fn error_for_test(&self) -> Option<String> {
        match &self.phase {
            Phase::Failed(error) => Some(error.clone()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn columns_for_test(&self) -> Option<Vec<String>> {
        match &self.phase {
            Phase::Ready(properties) => Some(properties.columns.iter().map(|column| column.name.clone()).collect()),
            _ => None,
        }
    }
}

fn key_flag(text: &'static str, color: gpui::Rgba) -> gpui::AnyElement {
    div().w(px(16.0)).flex_shrink_0().text_size(px(9.0)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(color).child(text).into_any_element()
}

/// The card's frame: width, padding, border and shadow, the same for every kind.
fn frame() -> gpui::Div {
    div()
        .debug_selector(|| "quick-preview".into())
        .w(px(CARD_WIDTH))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(px(10.0))
        .bg(theme::background())
        .border_1()
        .border_color(theme::border())
        .rounded(px(6.0))
        .shadow_md()
        .text_size(px(12.0))
        .text_color(theme::text())
}

fn name_line(name: String) -> gpui::Div {
    div().debug_selector({ let name = name.clone(); move || format!("sidebar-tooltip-name {name}") }).min_w_0().truncate().font_weight(gpui::FontWeight::SEMIBOLD).child(name)
}

/// The card of a connection, a collection or a key: its name (and the logo of a connection's type), the facts, the list, the notes.
fn render_facts(facts: &Facts) -> gpui::AnyElement {
    let logo = facts.kind.and_then(super::navigator_ui::connection_brand_asset).map(|asset| crate::brand_logo::brand_logo(asset, 16.0));
    let header = div().flex().items_center().gap(px(6.0)).children(logo).child(name_line(facts.title.clone()));
    let rows = facts.rows.iter().map(|row| {
        let selector = format!("quick-preview-fact {}", row.label);
        div()
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .gap(px(8.0))
            .h(px(18.0))
            .child(div().w(px(130.0)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(row.label.clone()))
            .children(row.tag.as_ref().map(|ty| super::connection_policy::type_badge(ty, "quick-preview-type-badge".into())))
            .child(div().flex_1().min_w_0().truncate().child(row.value.clone()))
    });
    let list = facts.list_heading.as_ref().map(|heading| {
        div()
            .debug_selector(|| "quick-preview-list".into())
            .flex()
            .flex_col()
            .text_size(px(11.5))
            .child(div().h(px(18.0)).text_color(theme::text_muted()).child(heading.clone()))
            .children(facts.list.iter().map(|item| {
                let detail = std::iter::once(&item.detail).chain(&item.marks).cloned().collect::<Vec<_>>().join(" \u{00B7} ");
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(18.0))
                    .child(div().w(px(150.0)).flex_shrink_0().truncate().child(item.name.clone()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(11.0)).text_color(theme::text_faint()).child(detail))
            }))
            .children(facts.list_more.as_ref().map(|more| div().text_size(px(11.0)).text_color(theme::text_faint()).child(more.clone())))
    });
    div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(header)
        .child(div().debug_selector(|| "quick-preview-facts".into()).flex().flex_col().text_size(px(11.5)).children(rows))
        .children(list)
        .children(facts.notes.iter().map(|note| div().debug_selector(|| "quick-preview-note".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(note.clone())))
        .into_any_element()
}

impl Render for QuickPreviewCard {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Phase::Facts(facts) = &self.phase {
            return frame().child(render_facts(facts));
        }
        let table = matches!(self.id, NavigatorNodeId::Object { .. });
        let name = self.root.read_with(&*cx, |root, _| root.quick_preview_title(&self.id)).unwrap_or_default();
        let stats_lines = self.root.read_with(&*cx, |root, _| root.table_stats_of(&self.id)).ok().flatten().map(|stats| stats.tooltip_lines()).unwrap_or_default();
        let header = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(name_line(name))
            .children(stats_lines.into_iter().map(|line| div().text_size(px(11.0)).text_color(theme::text_muted()).child(line)));
        let body: gpui::AnyElement = match &self.phase {
            Phase::Loading | Phase::Facts(_) => {
                let text = if table { t!("quick_preview.loading") } else { t!("quick_preview.loading_facts") };
                div().debug_selector(|| "quick-preview-loading".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(text).into_any_element()
            }
            Phase::Failed(error) => div().debug_selector(|| "quick-preview-error".into()).text_size(px(11.0)).text_color(theme::danger()).child(error.clone()).into_any_element(),
            Phase::Ready(properties) => {
                let foreign: std::collections::HashSet<&str> = properties.foreign_keys.iter().flatten().flat_map(|key| key.columns.iter().map(String::as_str)).collect();
                let shown = properties.columns.len().min(MAX_COLUMNS);
                let rows = properties.columns[..shown].iter().map(|column| {
                    let key = if column.primary_key {
                        key_flag("PK", theme::accent())
                    } else if foreign.contains(column.name.as_str()) {
                        key_flag("FK", theme::text_muted())
                    } else {
                        key_flag("", theme::text_muted())
                    };
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .h(px(18.0))
                        .child(key)
                        .child(div().w(px(130.0)).flex_shrink_0().truncate().child(column.name.clone()))
                        .child(div().w(px(120.0)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(column.data_type.clone()))
                        .child(div().w(px(54.0)).flex_shrink_0().text_size(px(10.0)).text_color(theme::text_faint()).child(if column.nullable { "NULL" } else { "NOT NULL" }))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(11.0)).text_color(theme::text_faint()).child(column.comment.clone().unwrap_or_default()))
                });
                let keys_only = self.root.read_with(&*cx, |root, _| root.keys_only_preview(&self.id)).unwrap_or_default();
                div()
                    .debug_selector(|| "quick-preview-columns".into())
                    .flex()
                    .flex_col()
                    .text_size(px(11.5))
                    .children(rows)
                    .when(keys_only, |this| {
                        this.child(div().debug_selector(|| "quick-preview-keys-only".into()).text_size(px(11.0)).text_color(theme::text_faint()).child(t!("quick_preview.keys_only")))
                    })
                    .when(properties.columns.len() > shown, |this| {
                        this.child(div().text_size(px(11.0)).text_color(theme::text_faint()).child(t!("quick_preview.more_columns", count = properties.columns.len() - shown)))
                    })
                    .when(properties.columns.is_empty(), |this| this.child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("quick_preview.no_columns"))))
                    .into_any_element()
            }
        };
        frame().child(header).child(body)
    }
}

#[cfg(test)]
impl AppRoot {
    pub(in crate::app) fn quick_preview_pinned(&self) -> Option<Entity<QuickPreviewCard>> {
        self.quick_preview.pinned.as_ref().map(|(_, card)| card.clone())
    }

    pub(in crate::app) fn quick_preview_pinned_row(&self) -> Option<NavigatorNodeId> {
        self.quick_preview.pinned_row().cloned()
    }

    pub(in crate::app) fn quick_preview_reads(&self) -> usize {
        self.quick_preview.reads
    }
}

impl AppRoot {
    /// Whether the row `id` is one that shows a card: a table, view or materialized view of a SQL connection, a connection, a MongoDB
    /// collection or view, a Redis key. What the tree draws reads only this (the tree and the connections: what it asks is watched); a
    /// driver that cannot describe a table says so in the card.
    pub(in crate::app) fn quick_preview_row(&self, id: &NavigatorNodeId) -> bool {
        match id {
            NavigatorNodeId::Object { connection, .. } => {
                // DynamoDB has no DDL dialect, and its driver describes its tables.
                ObjectKind::of(self.navigator.object_kind(id)).is_some() && self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| crate::sql_ddl::dialect_for(saved.kind).is_some() || saved.kind == ConnectionKind::Dynamodb)
            }
            NavigatorNodeId::Connection { connection } => self.saved_connections.iter().any(|saved| saved.matches_id(connection)),
            NavigatorNodeId::Provider { .. } => self.mongo_node_target(id).is_some_and(|target| target.collection.is_some()) || matches!(self.redis_node_target(id), Some(RedisTarget::Key { .. })),
            _ => false,
        }
    }

    /// [`Self::quick_preview_row`] on a connection whose driver describes tables: what Space (and a test) asks.
    pub(in crate::app) fn quick_preview_supported(&self, id: &NavigatorNodeId) -> bool {
        match id {
            NavigatorNodeId::Object { connection, .. } => self.quick_preview_row(id) && self.sql_describe_supported(connection),
            _ => self.quick_preview_row(id),
        }
    }

    /// The name the card of the row `id` leads with: `schema.table`, a connection's name, `database.collection`, a key.
    pub(in crate::app) fn quick_preview_title(&self, id: &NavigatorNodeId) -> String {
        match id {
            NavigatorNodeId::Object { schema, object, .. } if !schema.is_empty() => format!("{schema}.{object}"),
            NavigatorNodeId::Object { object, .. } => object.clone(),
            NavigatorNodeId::Connection { connection } => self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(|saved| saved.name.clone()).unwrap_or_default(),
            NavigatorNodeId::Provider { .. } => match (self.mongo_node_target(id), self.redis_node_target(id)) {
                (Some(MongoNodeTarget { database, collection: Some(collection), .. }), _) => format!("{database}.{collection}"),
                (_, Some(RedisTarget::Key { display, .. })) => display,
                _ => String::new(),
            },
            _ => String::new(),
        }
    }

    /// Starts the read of the row `id` for `card`: a table's columns from what is loaded when there is any, else on the driver's session;
    /// a connection's facts at once; a collection's or a key's off the UI thread. `None`: the row has no card.
    fn quick_preview_read(&mut self, id: NavigatorNodeId, card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Option<Started> {
        match &id {
            NavigatorNodeId::Object { .. } => self.table_preview_read(id, card, cx),
            NavigatorNodeId::Connection { connection } => self.connection_facts(connection).map(|facts| Started::Facts(Arc::new(facts))),
            NavigatorNodeId::Provider { .. } => {
                if let Some(target) = self.mongo_node_target(&id).filter(|target| target.collection.is_some()) {
                    return Some(self.mongo_preview_read(id, target, card, cx));
                }
                let Some(RedisTarget::Key { connection, db, key_raw, display, .. }) = self.redis_node_target(&id) else { return None };
                Some(self.redis_preview_read(id, (connection, db, key_raw, display), card, cx))
            }
            _ => None,
        }
    }

    /// The session the facts of `id` are read on (a reconnect makes a new one, so what was read on the old is not shown again).
    fn facts_key(&self, id: &NavigatorNodeId, connection: &str) -> FactsKey {
        FactsKey { id: id.clone(), session: self.driver_runtime.connection_ids.get(connection).copied().unwrap_or(0) }
    }

    /// Reads for the card with `work`; the answer is cached when it is good and applied only while the card lives (it owns the task).
    fn spawn_facts(&mut self, key: FactsKey, work: Task<Result<Facts, String>>, card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Started {
        #[cfg(test)]
        {
            self.quick_preview.reads += 1;
        }
        Started::Pending(cx.spawn(async move |this, cx| {
            let result = work.await.map(Arc::new);
            let _ = this.update(cx, |this, cx| {
                if let Ok(facts) = &result {
                    lru_put(&mut this.quick_preview.facts, key, Arc::clone(facts));
                }
                let _ = card.update(cx, |card, cx| card.finish_facts(result, cx));
            });
        }))
    }

    /// The card of a MongoDB collection or view: `listCollections`, `collStats` and the indexes, on the connection's session.
    fn mongo_preview_read(&mut self, id: NavigatorNodeId, target: MongoNodeTarget, card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Started {
        let key = self.facts_key(&id, &target.connection);
        if let Some(facts) = lru_get(&mut self.quick_preview.facts, &key) {
            return Started::Facts(facts);
        }
        let (database, collection) = (target.database.clone(), target.collection.clone().unwrap_or_default());
        let mut source = match self.mongo_preview_source(&target, &collection) {
            Ok(source) => source,
            Err(error) => return Started::Failed(error),
        };
        let work = cx.background_executor().spawn(async move { smol::unblock(move || quick_facts::read_collection(&mut *source, &database, &collection)).await });
        self.spawn_facts(key, work, card, cx)
    }

    fn mongo_preview_source(&self, target: &MongoNodeTarget, collection: &str) -> Result<Box<dyn MongoSource>, String> {
        #[cfg(test)]
        if let Some(make) = &self.quick_preview.mongo_source {
            return Ok(make());
        }
        if let Some(service) = self.scenario_ui.service.as_ref() {
            let indexes = service.fixture().list_mongo_indexes(&target.connection, &target.database, collection);
            return Ok(Box::new(quick_facts::FixtureMongo { indexes }));
        }
        let session = self.driver_runtime.sessions.get(&target.connection).cloned().ok_or_else(|| t!("app_dialogs.the_mongodb_connection_is_not").into_owned())?;
        Ok(Box::new(SessionMongo::new(session, target.database.clone(), None)))
    }

    /// The card of a Redis key: the `redis.key_info` read of the key tab (never the value), on the connection's session.
    fn redis_preview_read(&mut self, id: NavigatorNodeId, (connection, db, key_raw, display): (String, String, String, String), card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Started {
        let key = self.facts_key(&id, &connection);
        if let Some(facts) = lru_get(&mut self.quick_preview.facts, &key) {
            return Started::Facts(facts);
        }
        let no_key = || t!("redis.the_server_returned_no_key").into_owned();
        #[cfg(test)]
        if let Some(read) = self.quick_preview.redis_info.clone() {
            let work = cx.background_executor().spawn(async move { read(&key_raw).and_then(|info| info.ok_or_else(no_key)).map(|info| quick_facts::redis_facts(&display, &db, &info)) });
            return self.spawn_facts(key, work, card, cx);
        }
        if let Some(service) = self.scenario_ui.service.as_ref() {
            let name = crate::redis::decode_key(&key_raw).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default();
            return match service.fixture().redis().ok_or_else(no_key).and_then(|redis| redis.key_info(db.parse().unwrap_or(0), &name)) {
                Ok(info) => Started::Facts(Arc::new(quick_facts::redis_facts(&display, &db, &info))),
                Err(error) => Started::Failed(error),
            };
        }
        let prepared = match self.begin_driver_query(&connection) {
            Ok(prepared) => prepared,
            Err(error) => return Started::Failed(error.to_string()),
        };
        let request = engine_driver_api::QueryRequest {
            kind: crate::redis::KIND_KEY_INFO.into(),
            operation_id: prepared.runner.operation_id(),
            database: Some(db.clone()),
            object: None,
            offset: 0,
            limit: 0,
            payload: crate::redis::key_payload(&key_raw),
        };
        let request_json = serde_json::to_string(&request).expect("key info request serializes");
        let super::drivers::PreparedDriverQuery { session, runner, operation } = prepared;
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || match super::redis::read_key_info(session, runner, operation, &request_json) {
                Ok(Some(info)) => Ok(quick_facts::redis_facts(&display, &db, &info)),
                Ok(None) => Err(no_key()),
                Err(error) => Err(quick_facts::redis_error(&error)),
            })
            .await
        });
        self.spawn_facts(key, work, card, cx)
    }

    /// The columns of a table, view or materialized view (see [`Self::quick_preview_read`]).
    fn table_preview_read(&mut self, id: NavigatorNodeId, card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Option<Started> {
        let NavigatorNodeId::Object { connection, database, schema, object } = &id else { return None };
        let key = PropertiesKey {
            connection: connection.clone(),
            database: database.clone(),
            schema: schema.clone(),
            object: object.clone(),
            session: self.driver_runtime.connection_ids.get(connection).copied().unwrap_or(0),
        };
        // The estimates of the table's namespace (read once for all its tables) are asked for with the card.
        self.ensure_table_stats(&id, cx);
        // A hover must not scan a table DynamoDB bills by the item: its card lists the keys and index attributes only, and so
        // not what a table tab's Properties read from a sample.
        let read_items = !self.keys_only_preview(&id);
        if let Some(properties) = read_items.then(|| self.loaded_properties(&key)).flatten().or_else(|| self.quick_preview.cached(&key)) {
            return Some(Started::Ready(properties));
        }
        if let Some(service) = self.scenario_ui.service.as_ref() {
            return Some(match crate::ui_fixture_properties::table_properties(service.scenario().fixture, &key.connection, &key.schema, &key.object) {
                Ok(properties) => Started::Ready(Arc::new(properties)),
                Err(error) => Started::Failed(error),
            });
        }
        let work = match self.spawn_describe_reading(&key, read_items, cx) {
            Ok(work) => work,
            Err(error) => return Some(Started::Failed(error.to_string())),
        };
        #[cfg(test)]
        {
            self.quick_preview.reads += 1;
        }
        Some(Started::Pending(cx.spawn(async move |this, cx| {
            let result = work.await.map(Arc::new).map_err(|error| crate::sessions::redact_secrets(&error.to_string()));
            let _ = this.update(cx, |this, cx| {
                if let Ok(properties) = &result {
                    this.quick_preview.remember(key, Arc::clone(properties));
                }
                let _ = card.update(cx, |card, cx| card.finish(result, cx));
            });
        })))
    }

    /// Whether the card of `id` is read without the table's items (DynamoDB).
    fn keys_only_preview(&self, id: &NavigatorNodeId) -> bool {
        let NavigatorNodeId::Object { connection, .. } = id else { return false };
        self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == crate::connections::ConnectionKind::Dynamodb)
    }

    /// The columns of `key` as a table tab of this connection already read them (its Properties).
    fn loaded_properties(&self, key: &PropertiesKey) -> Option<Arc<TableProperties>> {
        self.workspace.tabs().iter().find_map(|tab| {
            let props = &self.workspace.runtime(tab.id)?.columns_panel.props;
            (props.key.as_ref() == Some(key) && props.status == crate::properties_model::LoadStatus::Loaded).then(|| props.data.clone()).flatten()
        })
    }

    /// Space on the selected row: shows the card next to the tree, or hides it when it is shown for that row. `false`: the row has none.
    pub(in crate::app) fn toggle_quick_preview(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.navigator.selected().cloned().filter(|id| self.quick_preview_supported(id)) else { return false };
        if self.quick_preview.pinned_row() == Some(&id) {
            self.quick_preview.pinned = None;
        } else {
            self.pin_quick_preview(id, cx);
        }
        cx.notify();
        true
    }

    fn pin_quick_preview(&mut self, id: NavigatorNodeId, cx: &mut Context<Self>) {
        let root = cx.weak_entity();
        let card = cx.new(|_| QuickPreviewCard::unstarted(root, id.clone()));
        let started = self.quick_preview_read(id.clone(), card.downgrade(), cx);
        let entity = cx.entity();
        if let Some(started) = started {
            card.update(cx, |card, cx| card.begin(started, Some(entity), cx));
        }
        self.quick_preview.pinned = Some((id, card));
    }

    /// Esc: closes the card Space opened. `false`: there was none.
    pub(in crate::app) fn close_quick_preview(&mut self, cx: &mut Context<Self>) -> bool {
        let closed = self.quick_preview.pinned.take().is_some();
        if closed {
            cx.notify();
        }
        closed
    }

    /// The selection moved (an arrow key): the card follows it to the next table, or goes when the row has none.
    pub(in crate::app) fn follow_quick_preview(&mut self, cx: &mut Context<Self>) {
        if self.quick_preview.pinned.is_none() {
            return;
        }
        match self.navigator.selected().cloned().filter(|id| self.quick_preview_supported(id)) {
            Some(id) if self.quick_preview.pinned_row() != Some(&id) => self.pin_quick_preview(id, cx),
            Some(_) => {}
            None => self.quick_preview.pinned = None,
        }
        cx.notify();
    }

    /// The card Space opened, placed right of the tree at the height of its row; part of the window's last layer.
    pub(in crate::app) fn render_quick_preview(&mut self, window: &Window) -> Option<gpui::AnyElement> {
        let (id, card) = self.quick_preview.pinned.as_ref()?;
        // Clicking another row (or anything that changes the selection) closes it.
        if self.navigator.selected() != Some(id) {
            self.quick_preview.pinned = None;
            return None;
        }
        let index = self.navigator.visible_index(id)?;
        let (list, offset) = {
            let handle = self.sidebar.scroll.0.borrow();
            (handle.base_handle.bounds(), handle.base_handle.offset())
        };
        if list.size.width <= px(0.0) {
            return None;
        }
        let top = (list.top() + offset.y + px(index as f32 * theme::SIDEBAR_ROW_HEIGHT)).max(list.top()).min(list.bottom());
        let margin = px(8.0);
        let _ = window;
        Some(
            gpui::deferred(gpui::anchored().position(gpui::point(list.right() + px(6.0), top)).snap_to_window_with_margin(margin).child(card.clone())).with_priority(3).into_any_element(),
        )
    }
}
