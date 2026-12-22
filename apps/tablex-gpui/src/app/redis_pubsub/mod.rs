//! Redis Pub/Sub: live messages of the channels and patterns a tab subscribes to, and a box to publish. "Redis Pub/Sub" in a Redis
//! database's menu, in the connection's menu and in the command palette opens one tab per connection.
//!
//! * `log`: the messages the tab holds, bounded, filterable and pausable, without a window;
//! * `view`: the tab: the subscriptions, the live list, the selected message, and Publish;
//! * the session it reads through is `redis_session`'s: a second one of the connection that the tab polls in a loop (the driver waits up
//!   to half a second for a message and answers as soon as one is buffered), off the UI thread, so the key browser and the console of the
//!   connection are never blocked. Closing the tab, or the connection, ends the subscriptions.
//!
//! Safety. Reading is harmless. Publishing sends something to other clients, which the driver's console classifier calls harmless, so
//! the tab enforces the connection's settings itself: a read-only connection cannot publish, and a Production connection (or one that
//! confirms executions) wants its explicit confirmation ticked first.

mod log;
mod view;

pub(in crate::app) use log::{contains_ci, LogMessage, MessageLog, MAX_BYTES};

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::*;
use engine_driver_api::Capability;
pub(in crate::app) use view::PubSubView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot;

/// The entity of each Pub/Sub tab.
pub(in crate::app) type PubSubViews = HashMap<u64, Entity<PubSubView>>;

impl AppRoot {
    /// "Redis Pub/Sub" of a connection: its tab (one per connection).
    pub(in crate::app) fn open_redis_pubsub(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.redis_panels_supported(connection) {
            self.sidebar.notice = Some(t!("redis.select_a_redis_connection").into_owned());
            return cx.notify();
        }
        if !self.redis_panel_connected(connection) {
            self.sidebar.notice = Some(t!("redis.open_the_connection_first").into_owned());
            return cx.notify();
        }
        let existing = self.workspace.tabs().iter().find(|tab| tab.kind == TabKind::RedisPubSub && tab.connection_id == connection).map(|tab| tab.id);
        if let Some(tab_id) = existing {
            return self.activate_tab_ui(tab_id, cx);
        }
        let tab_id = self.workspace.open_redis_panel_tab(TabKind::RedisPubSub, connection, tstatic!("redis.pubsub"));
        let root = cx.entity().downgrade();
        let connection_id = connection.to_owned();
        let driver = self.redis_panel_driver(connection, Capability::QueryRedisPubsub);
        let view = cx.new(|cx| PubSubView::new(root, tab_id, connection_id, driver, window, cx));
        self.redis_pubsubs.insert(tab_id, view);
        self.activate_tab_ui(tab_id, cx);
        cx.notify();
    }

    /// The command palette's.
    pub(in crate::app) fn open_redis_pubsub_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(connection) = self.redis_panel_connection_from_context(cx) {
            self.open_redis_pubsub(&connection, window, cx);
        }
    }

    pub(super) fn redis_pubsub_views_of(&self, connection: &str) -> Vec<Entity<PubSubView>> {
        self.workspace
            .tabs()
            .iter()
            .filter(|tab| tab.kind == TabKind::RedisPubSub && tab.connection_id == connection)
            .filter_map(|tab| self.redis_pubsubs.get(&tab.id).cloned())
            .collect()
    }
}
