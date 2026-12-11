//! GridFS: the files of a MongoDB bucket. A bucket row of the navigator (a `<name>.files` collection with its `<name>.chunks`) opens one
//! tab per bucket; "Upload…" in the row's menu opens it and starts with the file picker.
//!
//! * `model`: what the tab knows without a window (the listing, the requests, the preview kinds, the selection);
//! * `session`: the session of the tab's own and the driver's `mongo.gridfs` operations it sends, each one cancellable;
//! * `view`: the tab.
//!
//! The collections `<name>.files` and `<name>.chunks` stay in the navigator and open as the collections they are.
//!
//! Safety. Reading and downloading are harmless; Upload, Rename and Delete change the bucket, so they go through a dialog that names the
//! connection, a read-only connection (Settings › Connection types) cannot do them, and a Production connection (or one that confirms
//! executions) wants its explicit confirmation ticked first, the same gates as the Process List's.
//!
//! Needs the MongoDB driver that has the `mongo.gridfs` capability (`DRIVER_VERSION`); an older one gets a tab that says so.

mod model;
mod session;
mod view;

use std::collections::HashMap;

use engine_driver_api::Capability;
use gpui::{Context, Entity, Window};
use gpui_component::menu::PopupMenu;

use super::process_list::{ActionGate, GateCache};
use super::*;
#[cfg(test)]
pub(in crate::app) use model::{GridFile, ListQuery, Listing, SortKey, PAGE_SIZE};
pub(in crate::app) use model::DRIVER_VERSION;
#[cfg(test)]
pub(in crate::app) use session::{DeleteReport, Downloaded, GridError, GridFsApi, InjectedGridFs, Transfer};
use session::Source;
pub(in crate::app) use view::GridFsView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot;

/// The entity of each GridFS tab.
pub(in crate::app) type GridFsViews = HashMap<u64, Entity<GridFsView>>;

/// What a bucket row does when it is opened.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::app) enum Start {
    Browse,
    /// Open the file picker for an upload.
    Upload,
}

/// A bucket row of the navigator: its connection, database and bucket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct BucketTarget {
    pub(in crate::app) connection: String,
    pub(in crate::app) database: String,
    pub(in crate::app) bucket: String,
}

impl AppRoot {
    /// The bucket a navigator row is, if it is one.
    pub(in crate::app) fn gridfs_bucket_target(&self, id: &NavigatorNodeId) -> Option<BucketTarget> {
        let NavigatorNodeId::Provider { connection, .. } = id else { return None };
        let node = self.navigator.provider_node(id).filter(|node| node.kind == "bucket")?;
        let text = |key: &str| node.payload.get(key).and_then(serde_json::Value::as_str).map(str::to_owned);
        Some(BucketTarget { connection: connection.clone(), database: text("database")?, bucket: text("bucket")? })
    }

    fn gridfs_is_mongo(&self, connection: &str) -> bool {
        self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == ConnectionKind::Mongodb)
    }

    /// The connection is open (a fixture's has no driver session to look for).
    fn gridfs_connected(&self, connection: &str) -> bool {
        self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection)
    }

    /// The driver of the connection has no GridFS operations (a test double stands in for them where one is injected).
    fn gridfs_driver_too_old(&self, connection: &str) -> bool {
        #[cfg(test)]
        if self.gridfs_injected.is_some() {
            return false;
        }
        !self.driver_capabilities(connection, ConnectionKind::Mongodb.driver_id()).is_some_and(|capabilities| capabilities.has(Capability::MongoGridfs))
    }

    /// Where the tab of a bucket gets its session: a second one of the connection (never a query tab's). A connection that is not open
    /// has none, so nothing is read or changed through a tab after Disconnect.
    pub(super) fn gridfs_source(&self, connection: &str, database: &str, bucket: &str) -> Result<Source, String> {
        if !self.gridfs_connected(connection) {
            return Err(t!("gridfs.connection_closed").into_owned());
        }
        #[cfg(test)]
        if let Some(make) = &self.gridfs_injected {
            return Ok(Source::Injected(std::sync::Arc::clone(make)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or_else(|| t!("gridfs.connection_gone").into_owned())?;
        self.secondary_session_spec_needing(&saved, connection, Capability::MongoGridfs, &t!("gridfs.needs_driver", version = DRIVER_VERSION))
            .map(|spec| Source::Driver(Box::new(spec), database.to_owned(), bucket.to_owned()))
    }

    /// What the connection's settings say about changing files, as they are now.
    pub(super) fn gridfs_gate_cache(&self, connection: &str) -> GateCache {
        self.connection_gate_cache(connection, &t!("gridfs.changing_is"))
    }

    /// The gate for the tests and the menus: read-only refuses, Production asks for its confirmation.
    #[allow(dead_code)]
    pub(super) fn gridfs_action_gate(&self, connection: &str) -> ActionGate {
        self.connection_action_gate(connection, &t!("gridfs.changing_is"))
    }

    /// "GridFS" of a bucket: its tab (one per bucket), read from the server.
    pub(in crate::app) fn open_gridfs(&mut self, target: &BucketTarget, start: Start, window: &mut Window, cx: &mut Context<Self>) {
        let BucketTarget { connection, database, bucket } = target;
        if !self.gridfs_is_mongo(connection) {
            return self.gridfs_notice(tstatic!("gridfs.select_a_bucket"), cx);
        }
        if !self.gridfs_connected(connection) {
            return self.gridfs_notice(tstatic!("gridfs.open_the_connection_first"), cx);
        }
        let existing = self.workspace.tabs().iter().find(|tab| tab.kind == TabKind::GridFs && tab.connection_id == *connection && tab.database == *database && tab.collection == *bucket).map(|tab| tab.id);
        if let Some(tab_id) = existing {
            self.activate_tab_ui(tab_id, cx);
            if start == Start::Upload {
                if let Some(view) = self.gridfs_views.get(&tab_id).cloned() {
                    self.gridfs_upload_later(view, cx);
                }
            }
            return;
        }
        let title = t!("gridfs.tab_title", bucket = bucket).into_owned();
        let tab_id = self.workspace.open_gridfs_tab(connection, database, bucket, &title);
        let root = cx.entity().downgrade();
        let too_old = self.gridfs_driver_too_old(connection);
        let view = cx.new(|cx| GridFsView::new(root, tab_id, target.clone(), too_old, window, cx));
        self.gridfs_views.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        let source = self.gridfs_source(connection, database, bucket);
        view.update(cx, |view, cx| view.start(source, cx));
        if start == Start::Upload {
            self.gridfs_upload_later(view, cx);
        }
        cx.notify();
    }

    /// Starts the tab's Upload (its file picker) once the app is no longer being updated: the tab asks the app for the connection's
    /// rules, which it cannot while this update runs.
    fn gridfs_upload_later(&mut self, view: Entity<GridFsView>, cx: &mut Context<Self>) {
        let Some(handle) = self.driver_runtime.window else { return };
        cx.spawn(async move |_, cx| {
            let _ = cx.update_window(handle, |_, window, cx| view.update(cx, |view, cx| view.upload_prompt(window, cx)));
        })
        .detach();
    }

    /// [`Self::open_gridfs`] from a place that has no window at hand (a click on a navigator row): the open follows on the window.
    pub(in crate::app) fn open_gridfs_deferred(&mut self, target: BucketTarget, start: Start, cx: &mut Context<Self>) {
        let Some(handle) = self.driver_runtime.window else { return };
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |this, cx| this.open_gridfs(&target, start, window, cx));
            });
        })
        .detach();
    }

    /// The connection's session is going (Disconnect, a lost or replaced session): each of its tabs lets go of its own session and says so.
    pub(super) fn gridfs_connection_released(&mut self, connection: &str, cx: &mut Context<Self>) {
        for view in self.gridfs_views_of(connection) {
            view.update(cx, |view, cx| view.connection_released(cx));
        }
    }

    /// The connection is open again: its tabs read again.
    pub(super) fn gridfs_connection_reopened(&mut self, connection: &str, cx: &mut Context<Self>) {
        let too_old = self.gridfs_driver_too_old(connection);
        for (view, database, bucket) in self.gridfs_views_with_bucket(connection) {
            // Handed over: the view cannot ask the app while the app is being updated.
            let source = self.gridfs_source(connection, &database, &bucket);
            view.update(cx, |view, cx| view.connection_reopened(source, too_old, cx));
        }
    }

    fn gridfs_views_of(&self, connection: &str) -> Vec<Entity<GridFsView>> {
        self.gridfs_views_with_bucket(connection).into_iter().map(|(view, _, _)| view).collect()
    }

    fn gridfs_views_with_bucket(&self, connection: &str) -> Vec<(Entity<GridFsView>, String, String)> {
        self.workspace
            .tabs()
            .iter()
            .filter(|tab| tab.kind == TabKind::GridFs && tab.connection_id == connection)
            .filter_map(|tab| self.gridfs_views.get(&tab.id).cloned().map(|view| (view, tab.database.clone(), tab.collection.clone())))
            .collect()
    }

    fn gridfs_notice(&mut self, text: &str, cx: &mut Context<Self>) {
        self.sidebar.notice = Some(text.to_owned());
        cx.notify();
    }
}

/// The context menu of a bucket row: Open, Upload…, Refresh, Copy Name.
pub(super) fn build_bucket_menu(menu: PopupMenu, root: gpui::WeakEntity<AppRoot>, target: BucketTarget) -> PopupMenu {
    let item = |label: std::borrow::Cow<'static, str>, selector: &'static str, icon: Lucide, run: fn(&mut AppRoot, &BucketTarget, &mut Window, &mut Context<AppRoot>)| {
        let (root, target) = (root.clone(), target.clone());
        PopupMenuItem::element(move |_, _| div().id(selector).debug_selector(move || selector.to_string()).child(label.clone())).icon(menu_icon(icon)).on_click(move |_, window, app| {
            let _ = root.update(app, |this, cx| run(this, &target, window, cx));
        })
    };
    let copy = {
        let name = target.bucket.clone();
        PopupMenuItem::element(move |_, _| div().id("gridfs-menu-copy-name").debug_selector(|| "gridfs-menu-copy-name".to_string()).child(t!("menu.copy_name"))).icon(menu_icon(Lucide::Copy)).on_click(move |_, _, app| app.write_to_clipboard(gpui::ClipboardItem::new_string(name.clone())))
    };
    menu.item(item(t!("sidebar.open"), "gridfs-menu-open", Lucide::FolderOpen, |this, target, window, cx| this.open_gridfs(target, Start::Browse, window, cx)))
        .item(item(t!("gridfs.upload_menu"), "gridfs-menu-upload", Lucide::Upload, |this, target, window, cx| this.open_gridfs(target, Start::Upload, window, cx)))
        .item(item(t!("process_list.refresh"), "gridfs-menu-refresh", Lucide::RefreshCw, |this, target, window, cx| {
            let find = |this: &AppRoot| this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::GridFs && tab.connection_id == target.connection && tab.database == target.database && tab.collection == target.bucket).map(|tab| tab.id);
            // A tab that is open is read again; one that is opened now has just read.
            let open = find(this).and_then(|tab| this.gridfs_views.get(&tab).cloned());
            this.open_gridfs(target, Start::Browse, window, cx);
            if let Some(view) = open {
                let source = this.gridfs_source(&target.connection, &target.database, &target.bucket);
                view.update(cx, |view, cx| view.start(source, cx));
            }
        }))
        .separator()
        .item(copy)
}
