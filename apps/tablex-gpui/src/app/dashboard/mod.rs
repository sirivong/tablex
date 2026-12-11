//! Server Dashboard: live charts of a server's load. "Server Dashboard" in a connection's menu and in the command palette opens one
//! tab per connection (PostgreSQL, MySQL, MariaDB, SQL Server, Oracle, Db2, Firebird, ClickHouse, Redis, MongoDB).
//!
//! * `series`: the arithmetic (rates, deltas, percentages, counter resets) and the bounded history of a chart, with no window;
//! * `engine`: per kind of server, as data: the charts, the statement that reads the counters, how its answer is parsed;
//! * `session`: the one read-only session of the tab's own it samples through, off the UI thread, with a timeout;
//! * `replication`: the Replication section (what the server says of its replication, read with every sample, read-only);
//! * `plot`: the line chart of a card (several series, gaps, a tooltip with the values at a time);
//! * `view`: the tab: one timer, the interval and pause controls, the cards.
//!
//! Safety. Every statement is a constant read. Nothing is persisted: the history lives in the tab and goes with it.

mod engine;
mod plot;
mod replication;
mod series;
mod session;
mod view;

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::*;
pub(in crate::app) use engine::Family;
#[cfg(test)]
pub(in crate::app) use engine::TopQuery;
#[cfg(all(test, feature = "bench"))]
pub(in crate::app) use engine::{Sample, Top};
#[cfg(test)]
pub(in crate::app) use plot::TOOLTIP;
#[cfg(test)]
pub(in crate::app) use replication::{Level, Replication, Status, Table};
#[cfg(all(test, feature = "bench"))]
pub(in crate::app) use replication::LAG_KEY;
#[cfg(all(test, feature = "bench"))]
pub(in crate::app) use series::Raw;
pub(in crate::app) use session::{cancel_off_thread, Cancel};
use session::SessionSource;
#[cfg(test)]
pub(in crate::app) use session::{DashSession, Injected};
pub(in crate::app) use view::DashboardView;
#[cfg(test)]
pub(in crate::app) use view::{ChartSnapshot, Snapshot};

/// The entity of each Server Dashboard tab.
pub(in crate::app) type DashboardViews = HashMap<u64, Entity<DashboardView>>;

impl AppRoot {
    fn dashboard_family(&self, connection: &str) -> Option<Family> {
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).and_then(Family::of)
    }

    /// Whether the connection's server has a dashboard.
    pub(in crate::app) fn dashboard_supported(&self, connection: &str) -> bool {
        self.dashboard_family(connection).is_some()
    }

    /// The connection is open (a fixture's has no driver session to look for: Redis reads its status, the others take it as open).
    fn dashboard_connected(&self, connection: &str, family: Family) -> bool {
        if family == Family::Redis { self.redis_panel_connected(connection) } else { self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection) }
    }

    /// Where the tab of `connection` gets its session: a second one of the connection (never a SQL tab's). A connection that is not
    /// open has none, so nothing is read through a tab after Disconnect.
    pub(super) fn dashboard_source(&self, connection: &str) -> Result<SessionSource, String> {
        let family = self.dashboard_family(connection).ok_or_else(|| t!("dashboard.this_connection_no_longer_exists").into_owned())?;
        if !self.dashboard_connected(connection, family) {
            return Err(t!("dashboard.connection_closed").into_owned());
        }
        #[cfg(test)]
        if let Some(injected) = &self.dashboard_injected {
            return Ok(SessionSource::Injected(std::sync::Arc::clone(injected)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or_else(|| t!("dashboard.this_connection_no_longer_exists").into_owned())?;
        let spec = match family {
            Family::Redis => self.secondary_session_spec_needing(&saved, connection, engine_driver_api::Capability::QueryRedisCommand, &t!("dashboard.redis_driver_too_old")),
            Family::Mongo => self.secondary_session_spec_needing(&saved, connection, engine_driver_api::Capability::MongoCommand, &t!("dashboard.mongo_driver_too_old")),
            _ => self.secondary_session_spec(&saved, connection),
        };
        spec.map(|spec| SessionSource::Driver { spec: Box::new(spec), family })
    }

    /// "Server Dashboard" of a connection: its tab (one per connection), sampling from the first moment.
    pub(in crate::app) fn open_dashboard(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.saved_connections.iter().any(|saved| saved.matches_id(connection)) {
            return self.dashboard_notice(tstatic!("dashboard.this_connection_no_longer_exists"), cx);
        }
        let Some(family) = self.dashboard_family(connection) else {
            return self.dashboard_notice(tstatic!("dashboard.not_supported"), cx);
        };
        if !self.dashboard_connected(connection, family) {
            return self.dashboard_notice(tstatic!("dashboard.open_the_connection_first"), cx);
        }
        let existing = self.workspace.tabs().iter().find(|tab| tab.kind == TabKind::Dashboard && tab.connection_id == connection).map(|tab| tab.id);
        if let Some(tab_id) = existing {
            return self.activate_tab_ui(tab_id, cx);
        }
        let tab_id = self.workspace.open_dashboard_tab(connection, tstatic!("dashboard.title"));
        let root = cx.entity().downgrade();
        let connection_id = connection.to_owned();
        let view = cx.new(|cx| DashboardView::new(root, tab_id, connection_id.clone(), family, window, cx));
        self.dashboards.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        let source = self.dashboard_source(&connection_id);
        view.update(cx, |view, cx| view.start(source, cx));
        cx.notify();
    }

    /// The connection's session is going (Disconnect, a lost or replaced session): each of its tabs lets go of its own session and
    /// stops its clock, and says so.
    pub(super) fn dashboard_connection_released(&mut self, connection: &str, cx: &mut Context<Self>) {
        for view in self.dashboard_views_of(connection) {
            view.update(cx, |view, cx| view.connection_released(cx));
        }
    }

    /// The connection is open again: its tabs read again and take their clock back.
    pub(super) fn dashboard_connection_reopened(&mut self, connection: &str, cx: &mut Context<Self>) {
        for view in self.dashboard_views_of(connection) {
            // Handed over: the view cannot ask the app while the app is being updated.
            let source = self.dashboard_source(connection);
            view.update(cx, |view, cx| view.connection_reopened(source, cx));
        }
    }

    fn dashboard_views_of(&self, connection: &str) -> Vec<Entity<DashboardView>> {
        self.workspace
            .tabs()
            .iter()
            .filter(|tab| tab.kind == TabKind::Dashboard && tab.connection_id == connection)
            .filter_map(|tab| self.dashboards.get(&tab.id).cloned())
            .collect()
    }

    fn dashboard_notice(&mut self, text: &str, cx: &mut Context<Self>) {
        self.sidebar.notice = Some(text.to_owned());
        cx.notify();
    }

    /// The command palette's: the active tab's connection, else the one selected in the navigator.
    pub(in crate::app) fn open_dashboard_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.accounts_connection_from_context() {
            Some(connection) => self.open_dashboard(&connection, window, cx),
            None => self.dashboard_notice(tstatic!("dashboard.select_a_connection_in_the_navigator"), cx),
        }
    }
}
