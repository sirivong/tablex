//! NATS in the app: the tab of a stream, a Key-Value bucket, an Object store or the server (`view`), the live subscription tab
//! (`subscribe`), and the dialogs that change something.
//!
//! * A row of the tree opens its tab (one per stream, bucket, store, and one for the server), read through a session of its own (see
//!   `session`). "Subscribe" opens the live tab of the connection (one per connection).
//! * Every change goes through [`AppRoot::nats_change`]: a read-only connection refuses it, a destructive one always asks first, and
//!   a Production connection (or one that confirms executions) wants its confirmation before anything else.
//! * The driver is `dbengine-nats`; its query kinds and mutations are listed in its module notes.

mod model;
pub(in crate::app) mod session;
mod subscribe;
mod view;

use std::collections::HashMap;
use std::rc::Rc;

use gpui::{Context, Entity, Window};
use gpui_component::menu::PopupMenu;

use super::redis::{FormField, FormOk};
use super::*;
use crate::navigator::NavigatorNodeId;
use model::{consumer_config, headers_of, new_stream_template, publish_subject, typed_stream_config};
pub(in crate::app) use model::Target;
pub(in crate::app) use session::Source;
pub(in crate::app) use subscribe::{SubscribeView, Subscription_};
pub(in crate::app) use view::{Action, NatsView};
#[cfg(test)]
pub(in crate::app) use view::Snapshot;
#[cfg(test)]
pub(in crate::app) use model::Pane;

/// How a form's values become a change: the driver's mutation kind, its object, its payload, and what to say when it is done.
type Build = Rc<dyn Fn(&[String]) -> Result<(&'static str, Option<String>, serde_json::Value, String), String>>;
/// What a menu item of the tree does.
type MenuAction = Box<dyn Fn(&mut AppRoot, &mut Window, &mut Context<AppRoot>)>;

/// The entity of each NATS tab.
#[derive(Clone)]
pub(in crate::app) enum NatsTab {
    Browse(Entity<NatsView>),
    Subscribe(Entity<SubscribeView>),
}

pub(in crate::app) type NatsTabs = HashMap<u64, NatsTab>;

/// What a row of the tree stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum NatsNode {
    /// The Streams, Key-Value and Object Stores groups: they expand.
    Group { connection: String, group: String },
    /// A stream, a bucket, a store or the server: it opens a tab.
    Item { connection: String, target: Target },
}

fn text(value: &serde_json::Value, key: &str) -> Option<String> {
    value.get(key).and_then(serde_json::Value::as_str).map(str::to_owned)
}

impl AppRoot {
    /// What a row of the tree stands for, when it is of a NATS connection.
    pub(in crate::app) fn nats_node(&self, id: &NavigatorNodeId) -> Option<NatsNode> {
        let NavigatorNodeId::Provider { connection, .. } = id else { return None };
        let node = self.navigator.provider_node(id)?;
        Some(match node.kind.as_str() {
            "nats_group" => NatsNode::Group { connection: connection.clone(), group: text(&node.payload, "group")? },
            kind => NatsNode::Item { connection: connection.clone(), target: Target::of_node(kind, &node.payload)? },
        })
    }

    /// A click on a row that opens a tab; `false` for any other row.
    pub(in crate::app) fn open_nats_node(&mut self, id: &NavigatorNodeId, cx: &mut Context<Self>) -> bool {
        let Some(NatsNode::Item { connection, target }) = self.nats_node(id) else { return false };
        self.open_nats_deferred(connection, target, cx);
        true
    }

    /// [`Self::open_nats`] from a place that has no window at hand (a click on a navigator row): the open follows on the window.
    pub(in crate::app) fn open_nats_deferred(&mut self, connection: String, target: Target, cx: &mut Context<Self>) {
        let Some(handle) = self.driver_runtime.window else { return };
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |this, cx| this.open_nats(&connection, target, window, cx));
            });
        })
        .detach();
    }

    pub(in crate::app) fn nats_supported(&self, connection: &str) -> bool {
        self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == ConnectionKind::Nats)
    }

    /// The connection is open (a fixture's has no driver session to look for: its status says).
    fn nats_connected(&self, connection: &str) -> bool {
        if self.scenario_ui.service.is_some() {
            self.sessions.is_connected(connection)
        } else {
            self.driver_runtime.sessions.contains_key(connection)
        }
    }

    /// Where a tab gets its session: a second one of the connection (never a query tab's). A connection that is not open has none, so
    /// nothing is read or changed through a tab after Disconnect.
    pub(in crate::app) fn nats_source(&self, connection: &str) -> Result<Source, String> {
        if !self.nats_connected(connection) {
            return Err(t!("nats.connection_closed").into_owned());
        }
        #[cfg(test)]
        if let Some(make) = &self.nats_injected {
            return Ok(Source::Injected(std::sync::Arc::clone(make)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or_else(|| t!("nats.connection_gone").into_owned())?;
        self.secondary_session_spec_needing(&saved, connection, Capability::QueryNats, &t!("nats.needs_driver"))
            .map(|spec| Source::Driver(Box::new(spec)))
    }

    /// Updates a NATS tab from the app: the tab is handed its source, which it cannot ask the app for while the app is being updated.
    fn nats_update<R>(&self, view: &Entity<NatsView>, cx: &mut gpui::App, work: impl FnOnce(&mut NatsView, &mut Context<NatsView>) -> R) -> R {
        let source = self.nats_source(view.read(cx).connection());
        view.update(cx, |view, cx| {
            view.hand(source);
            work(view, cx)
        })
    }

    fn nats_notice(&mut self, text: &'static str, cx: &mut Context<Self>) {
        self.sidebar.notice = Some(text.to_owned());
        cx.notify();
    }

    /// The tab of a stream, bucket, store or the server: one each, read from the server.
    pub(in crate::app) fn open_nats(&mut self, connection: &str, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if !self.nats_supported(connection) {
            return self.nats_notice(tstatic!("nats.select_a_nats_connection"), cx);
        }
        if !self.nats_connected(connection) {
            return self.nats_notice(tstatic!("nats.open_the_connection_first"), cx);
        }
        let key = format!("{}:{}", target_tag(&target), target.name());
        let existing = self.workspace.tabs().iter().find(|tab| tab.kind == TabKind::Nats && tab.connection_id == connection && tab.collection == key).map(|tab| tab.id);
        if let Some(tab_id) = existing {
            return self.activate_tab_ui(tab_id, cx);
        }
        let title = match &target {
            Target::Server => t!("nats.tab_server").into_owned(),
            other => other.name().to_owned(),
        };
        let tab_id = self.workspace.open_nats_tab(connection, &key, &title);
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| NatsView::new(root, tab_id, connection.to_owned(), target, window, cx));
        self.nats_tabs.insert(tab_id, NatsTab::Browse(view.clone()));
        self.activate_tab_ui(tab_id, cx);
        let source = self.nats_source(connection);
        let server = self.nats_server(connection);
        view.update(cx, |view, cx| {
            view.on_server(server);
            view.start(source, cx);
        });
        cx.notify();
    }

    /// "Subscribe" of a connection: its live tab (one per connection).
    pub(in crate::app) fn open_nats_subscribe(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.nats_supported(connection) {
            return self.nats_notice(tstatic!("nats.select_a_nats_connection"), cx);
        }
        if !self.nats_connected(connection) {
            return self.nats_notice(tstatic!("nats.open_the_connection_first"), cx);
        }
        let existing = self.workspace.tabs().iter().find(|tab| tab.kind == TabKind::Nats && tab.connection_id == connection && tab.collection == "subscribe:").map(|tab| tab.id);
        if let Some(tab_id) = existing {
            return self.activate_tab_ui(tab_id, cx);
        }
        let tab_id = self.workspace.open_nats_tab(connection, "subscribe:", tstatic!("nats.tab_subscribe"));
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| SubscribeView::new(root, tab_id, connection.to_owned(), window, cx));
        self.nats_tabs.insert(tab_id, NatsTab::Subscribe(view));
        self.activate_tab_ui(tab_id, cx);
        cx.notify();
    }

    /// The command palette's: the connection of the active tab or the one selected in the tree.
    pub(in crate::app) fn open_nats_subscribe_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let connection = self.accounts_connection_from_context().filter(|connection| self.nats_supported(connection));
        match connection {
            Some(connection) => self.open_nats_subscribe(&connection, window, cx),
            None => self.nats_notice(tstatic!("nats.select_a_nats_connection"), cx),
        }
    }

    /// Reads the tree of the connection again (a stream, a bucket or a store came or went).
    pub(in crate::app) fn nats_reload_tree(&mut self, connection: &str, cx: &mut Context<Self>) {
        let node = NavigatorNodeId::Connection { connection: connection.to_owned() };
        let was_open = self.navigator.visible_index(&node).is_some();
        self.navigator.reset_node(&node);
        if was_open {
            if let Some(row) = self.navigator.visible_index(&node).and_then(|index| self.navigator.visible_row_at(index)) {
                self.handle_navigator_disclosure(&row, cx);
            }
        }
        self.navigator_ui.generation = self.navigator.generation();
        self.notify_chrome(cx);
    }

    pub(in crate::app) fn nats_views_of(&self, connection: &str) -> Vec<NatsTab> {
        self.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::Nats && tab.connection_id == connection).filter_map(|tab| self.nats_tabs.get(&tab.id).cloned()).collect()
    }

    /// The connection's session is going (Disconnect, a lost or replaced session): its tabs let go of their sessions, which ends a
    /// subscription, and say so.
    pub(in crate::app) fn nats_connection_released(&mut self, connection: &str, cx: &mut Context<Self>) {
        for tab in self.nats_views_of(connection) {
            match tab {
                NatsTab::Browse(view) => view.update(cx, |view, cx| view.connection_released(cx)),
                NatsTab::Subscribe(view) => view.update(cx, |view, cx| view.connection_released(cx)),
            }
        }
    }

    /// The connection is open again: its tabs read again.
    /// Where the connection leads, as saved: its URI (no password in it) and whether a tunnel carries it.
    fn nats_server(&self, connection: &str) -> String {
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(|saved| format!("{} {}", saved.uri, saved.ssh_tunnel)).unwrap_or_default()
    }

    pub(in crate::app) fn nats_connection_reopened(&mut self, connection: &str, cx: &mut Context<Self>) {
        for tab in self.nats_views_of(connection) {
            // Handed over: a view cannot ask the app while the app is being updated.
            let source = self.nats_source(connection);
            match tab {
                NatsTab::Browse(view) => {
                    let server = self.nats_server(connection);
                    view.update(cx, |view, cx| {
                        view.on_server(server);
                        view.connection_reopened(source, cx);
                    });
                }
                NatsTab::Subscribe(view) => {
                    for subscription in view.update(cx, |view, cx| view.connection_reopened(source, cx)) {
                        self.nats_queue_subscribe_later(view.clone(), subscription, cx);
                    }
                }
            }
        }
    }

    /// [`Self::nats_queue_subscribe`] from a place that has no window at hand (a reconnect): it follows on the window.
    fn nats_queue_subscribe_later(&mut self, view: Entity<SubscribeView>, subscription: Subscription_, cx: &mut Context<Self>) {
        let Some(handle) = self.driver_runtime.window else { return };
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |this, cx| this.nats_queue_subscribe(view, subscription, window, cx));
            });
        })
        .detach();
    }

    // ---- changes ---------------------------------------------------------------------------------------------------------

    /// Applies the connection's rules to a change and runs `run` when they allow it: a read-only connection refuses (the tab says
    /// so), `confirm` (what a destructive change says it will do) always asks, a Production connection asks for `what`.
    #[allow(clippy::too_many_arguments)]
    fn nats_change(&mut self, view: &Entity<NatsView>, what: String, confirm: Option<String>, ok_text: &'static str, run: FormOk, window: &mut Window, cx: &mut Context<Self>) {
        let connection = view.read(cx).connection().to_owned();
        let gate = self.connection_action_gate(&connection, tstatic!("nats.changing_is"));
        if let Some(reason) = gate.read_only {
            view.update(cx, |view, cx| view.say(reason, true, cx));
            return;
        }
        // A question left open may be answered after the connection went, or after it became read-only.
        let run: FormOk = {
            let (view, asked) = (view.clone(), view.read(cx).released());
            Rc::new(move |this, values, cx| {
                let refused = if view.read(cx).released() != asked {
                    Some(t!("nats.connection_closed").into_owned())
                } else {
                    this.connection_action_gate(&connection, tstatic!("nats.changing_is")).read_only
                };
                match refused {
                    Some(reason) => view.update(cx, |view, cx| view.say(reason, true, cx)),
                    None => run(this, values, cx)?,
                }
                Ok(())
            })
        };
        let message = match (&confirm, gate.needs_ack) {
            (Some(confirm), true) => Some(format!("{confirm}\n\n{}", t!("nats.on_connection", subject = gate.subject.as_str()))),
            (Some(confirm), false) => Some(confirm.clone()),
            (None, true) => Some(t!("nats.will_run_on", what = what.as_str(), subject = gate.subject.as_str()).into_owned()),
            (None, false) => None,
        };
        match message {
            Some(message) => {
                let title = if confirm.is_some() { t!("nats.are_you_sure") } else { t!("nats.apply_this_change") };
                self.confirm_redis(title.into_owned(), message, ok_text, run, window, cx);
            }
            None => {
                let _ = run(self, Vec::new(), cx);
            }
        }
    }

}

/// A form or a file prompt left open over a disconnect is answered for a connection that may be another server's: refused.
/// `asked` is the tab's release count when it opened.
fn same_connection(view: &Entity<NatsView>, asked: u64, cx: &gpui::App) -> Result<(), String> {
    if view.read(cx).released() == asked {
        Ok(())
    } else {
        Err(t!("nats.connection_closed").into_owned())
    }
}

fn target_tag(target: &Target) -> &'static str {
    match target {
        Target::Stream(_) => "stream",
        Target::Bucket(_) => "bucket",
        Target::Store(_) => "store",
        Target::Server => "server",
    }
}

impl AppRoot {
    /// What a button of a NATS tab asks for: the dialog of the change, or the change at once.
    pub(in crate::app) fn nats_action(&mut self, view: Entity<NatsView>, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let (connection, target) = {
            let view = view.read(cx);
            (view.connection().to_owned(), view.target().clone())
        };
        let name = target.name().to_owned();
        let asked = view.read(cx).released();
        let selected = |column: &str, cx: &gpui::App| view.read(cx).selected_text(column);
        let direct = |this: &mut Self, view: &Entity<NatsView>, what: String, confirm: Option<String>, ok: &'static str, kind: &'static str, object: Option<String>, payload: serde_json::Value, done: String, window: &mut Window, cx: &mut Context<Self>| {
            let view_for_run = view.clone();
            let run: FormOk = Rc::new(move |this, _, cx| {
                let (object, payload, done) = (object.clone(), payload.clone(), done.clone());
                this.nats_update(&view_for_run, cx, |view, cx| view.mutate(kind, object, payload, done, cx));
                Ok(())
            });
            this.nats_change(view, what, confirm, ok, run, window, cx);
        };
        // A form whose accepted values make the change.
        let form = |this: &mut Self,
                    view: &Entity<NatsView>,
                    title: String,
                    ok: &'static str,
                    fields: Vec<FormField>,
                    build: Build,
                    window: &mut Window,
                    cx: &mut Context<Self>| {
            let (view, title_for_what) = (view.clone(), title.clone());
            let on_ok: FormOk = Rc::new(move |this, values, cx| {
                same_connection(&view, asked, cx)?;
                let (kind, object, payload, done) = build(&values)?;
                // The confirmation of the connection's rules needs a window: it follows this dialog's closing.
                this.nats_gate_later(view.clone(), kind, object, payload, done, title_for_what.clone(), cx);
                Ok(())
            });
            this.open_redis_form(title, None, ok, false, fields, on_ok, window, cx);
        };
        match action {
            Action::Subscribe => self.open_nats_subscribe(&connection, window, cx),
            Action::History => {
                if let Some(key) = view.read(cx).selected_key() {
                    self.nats_update(&view, cx, |view, cx| view.show_history(key, cx));
                }
            }
            Action::Export => self.nats_export(view, window, cx),
            Action::Publish => {
                let fields = vec![
                    FormField::line(tstatic!("nats.field_subject"), "", tstatic!("nats.subject_placeholder")),
                    FormField::text(tstatic!("nats.field_headers"), "", tstatic!("nats.headers_placeholder")),
                    FormField::text(tstatic!("nats.field_payload"), "", tstatic!("nats.payload_placeholder")),
                    FormField::line(tstatic!("nats.field_reply"), "", tstatic!("nats.subject_placeholder")),
                    FormField::choice(tstatic!("nats.field_delivery"), &[tstatic!("nats.delivery_core"), tstatic!("nats.delivery_jetstream")]),
                ];
                let build: Build = Rc::new(|values| {
                    let subject = publish_subject(&values[0])?;
                    let headers = headers_of(&values[1])?;
                    let jetstream = values[4] == t!("nats.delivery_jetstream");
                    let mut payload = serde_json::json!({"subject": subject, "data": values[2], "jetstream": jetstream});
                    if let Some(headers) = headers {
                        payload["headers"] = headers;
                    }
                    let reply = values[3].trim();
                    if !reply.is_empty() {
                        if jetstream {
                            return Err(t!("nats.reply_needs_core").into_owned());
                        }
                        payload["reply"] = serde_json::json!(publish_subject(reply)?);
                    }
                    Ok(("publish", None, payload, t!("nats.published", subject = subject.as_str()).into_owned()))
                });
                form(self, &view, t!("nats.publish").into_owned(), tstatic!("nats.publish"), fields, build, window, cx);
            }
            Action::Request => {
                let fields = vec![
                    FormField::line(tstatic!("nats.field_subject"), "", tstatic!("nats.subject_placeholder")),
                    FormField::text(tstatic!("nats.field_headers"), "", tstatic!("nats.headers_placeholder")),
                    FormField::text(tstatic!("nats.field_payload"), "", tstatic!("nats.payload_placeholder")),
                    FormField::line(tstatic!("nats.field_timeout"), "5000", ""),
                ];
                let on_ok: FormOk = {
                    let view = view.clone();
                    Rc::new(move |this, values, cx| {
                        same_connection(&view, asked, cx)?;
                        let subject = publish_subject(&values[0])?;
                        let timeout: u64 = values[3].trim().parse().map_err(|_| t!("nats.timeout_invalid").into_owned())?;
                        let mut payload = serde_json::json!({"subject": subject, "data": values[2], "timeout_ms": timeout});
                        if let Some(headers) = headers_of(&values[1])? {
                            payload["headers"] = headers;
                        }
                        // A request is a message to whoever listens on the subject, which may act on it: a change, after the rules.
                        this.nats_request_later(view.clone(), payload, cx);
                        Ok(())
                    })
                };
                self.open_redis_form(t!("nats.request").into_owned(), Some(t!("nats.request_intro").into_owned()), tstatic!("nats.send"), false, fields, on_ok, window, cx);
            }
            Action::SendAgain => {
                if let Some(payload) = view.read(cx).last_request() {
                    self.nats_request_now(view, payload, window, cx);
                }
            }
            Action::Purge => {
                let fields = vec![FormField::line(tstatic!("nats.field_purge_subject"), "", tstatic!("nats.purge_subject_placeholder"))];
                let stream = name.clone();
                let on_ok: FormOk = {
                    let view = view.clone();
                    Rc::new(move |this, values, cx| {
                        same_connection(&view, asked, cx)?;
                        let subject = values[0].trim().to_owned();
                        let payload = if subject.is_empty() { serde_json::json!({}) } else { serde_json::json!({"subject": subject}) };
                        let done = if subject.is_empty() { t!("nats.purged_all", stream = stream.as_str()).into_owned() } else { t!("nats.purged_subject", subject = subject.as_str()).into_owned() };
                        let confirm = if subject.is_empty() { t!("nats.confirm_purge_all", stream = stream.as_str()).into_owned() } else { t!("nats.confirm_purge_subject", subject = subject.as_str(), stream = stream.as_str()).into_owned() };
                        let (view, stream) = (view.clone(), stream.clone());
                        this.nats_confirm_later(view, "stream_purge", Some(stream), payload, done, confirm, tstatic!("nats.purge"), cx);
                        Ok(())
                    })
                };
                self.open_redis_form(t!("nats.purge").into_owned(), Some(t!("nats.purge_intro", stream = name.as_str()).into_owned()), tstatic!("nats.next"), true, fields, on_ok, window, cx);
            }
            Action::DeleteMessage => {
                let (Some(seq), Some(subject)) = (view.read(cx).selected_number("seq"), selected("subject", cx)) else { return };
                direct(self, &view, t!("nats.delete_message").into_owned(), Some(t!("nats.confirm_delete_message", seq = seq, stream = name.as_str(), subject = subject.as_str()).into_owned()), tstatic!("nats.delete"), "stream_delete_message", Some(name.clone()), serde_json::json!({"seq": seq}), t!("nats.message_deleted", seq = seq).into_owned(), window, cx);
            }
            Action::DeleteStream => {
                direct(self, &view, t!("nats.delete_stream").into_owned(), Some(t!("nats.confirm_delete_stream", stream = name.as_str()).into_owned()), tstatic!("nats.delete"), "stream_delete", Some(name.clone()), serde_json::json!({}), t!("nats.stream_deleted", stream = name.as_str()).into_owned(), window, cx);
            }
            Action::EditStream => {
                let Some(config) = view.read(cx).config() else { return };
                let fields = vec![FormField::text(tstatic!("nats.field_config"), serde_json::to_string_pretty(&config).unwrap_or_default(), "")];
                let stream = name.clone();
                let build: Build = Rc::new(move |values| {
                    let config = typed_stream_config(&values[0])?;
                    Ok(("stream_update", Some(stream.clone()), serde_json::json!({"config": config}), t!("nats.stream_updated", stream = stream.as_str()).into_owned()))
                });
                // Lowering a limit can discard messages for good: saving always says so (the confirmation follows the dialog).
                let confirm = t!("nats.confirm_edit_stream", stream = name.as_str()).into_owned();
                let (view_for_save, title) = (view.clone(), t!("nats.edit_stream").into_owned());
                let on_ok: FormOk = Rc::new(move |this, values, cx| {
                    same_connection(&view_for_save, asked, cx)?;
                    let (kind, object, payload, done) = build(&values)?;
                    this.nats_confirm_later(view_for_save.clone(), kind, object, payload, done, confirm.clone(), tstatic!("nats.save"), cx);
                    Ok(())
                });
                self.open_redis_form(title, None, tstatic!("nats.save"), false, fields, on_ok, window, cx);
            }
            Action::NewStream => {
                let fields = vec![FormField::text(tstatic!("nats.field_config"), new_stream_template(""), "")];
                let build: Build = Rc::new(|values| {
                    let config = typed_stream_config(&values[0])?;
                    let name = config.get("name").and_then(serde_json::Value::as_str).filter(|name| !name.is_empty()).ok_or_else(|| t!("nats.stream_name_needed").into_owned())?.to_owned();
                    Ok(("stream_create", Some(name.clone()), serde_json::json!({"config": config}), t!("nats.stream_created", stream = name.as_str()).into_owned()))
                });
                form(self, &view, t!("nats.new_stream").into_owned(), tstatic!("nats.create"), fields, build, window, cx);
            }
            Action::NewConsumer => {
                let fields = vec![
                    FormField::line(tstatic!("nats.field_consumer_name"), "", ""),
                    FormField::choice(tstatic!("nats.field_durable"), &[tstatic!("nats.yes"), tstatic!("nats.no")]),
                    FormField::line(tstatic!("nats.field_filter"), "", tstatic!("nats.filter_placeholder")),
                    FormField::choice(tstatic!("nats.field_deliver"), &["all", "last", "new", "last_per_subject"]),
                    FormField::choice(tstatic!("nats.field_ack"), &["explicit", "none", "all"]),
                ];
                let stream = name.clone();
                let build: Build = Rc::new(move |values| {
                    let config = consumer_config(&values[0], &values[2], &values[3], &values[4], values[1] == t!("nats.yes"))?;
                    Ok(("consumer_create", Some(stream.clone()), serde_json::json!({"config": config}), t!("nats.consumer_created", name = values[0].trim()).into_owned()))
                });
                form(self, &view, t!("nats.new_consumer").into_owned(), tstatic!("nats.create"), fields, build, window, cx);
            }
            Action::DeleteConsumer => {
                let Some(consumer) = selected("name", cx) else { return };
                direct(self, &view, t!("nats.delete_consumer").into_owned(), Some(t!("nats.confirm_delete_consumer", consumer = consumer.as_str(), stream = name.as_str()).into_owned()), tstatic!("nats.delete"), "consumer_delete", Some(name.clone()), serde_json::json!({"name": consumer}), t!("nats.consumer_deleted", name = consumer.as_str()).into_owned(), window, cx);
            }
            Action::NewBucket => {
                let fields = vec![
                    FormField::line(tstatic!("nats.field_bucket_name"), "", ""),
                    FormField::line(tstatic!("nats.field_history"), "1", tstatic!("nats.history_placeholder")),
                    FormField::line(tstatic!("nats.field_ttl"), "0", tstatic!("nats.ttl_placeholder")),
                    FormField::choice(tstatic!("nats.field_storage"), &["file", "memory"]),
                    FormField::line(tstatic!("nats.field_replicas"), "1", ""),
                ];
                let build: Build = Rc::new(|values| {
                    let number = |text: &str, label: String| text.trim().parse::<i64>().map_err(|_| t!("nats.number_invalid", field = label).into_owned());
                    let config = serde_json::json!({
                        "history": number(&values[1], t!("nats.field_history").into_owned())?,
                        "max_age_secs": number(&values[2], t!("nats.field_ttl").into_owned())?,
                        "storage": values[3],
                        "replicas": number(&values[4], t!("nats.field_replicas").into_owned())?,
                    });
                    let name = values[0].trim().to_owned();
                    if name.is_empty() {
                        return Err(t!("nats.bucket_name_needed").into_owned());
                    }
                    Ok(("kv_create_bucket", Some(name.clone()), serde_json::json!({"config": config}), t!("nats.bucket_created", bucket = name.as_str()).into_owned()))
                });
                form(self, &view, t!("nats.new_bucket").into_owned(), tstatic!("nats.create"), fields, build, window, cx);
            }
            Action::PutKey => {
                let fields = vec![FormField::line(tstatic!("nats.field_key"), "", tstatic!("nats.key_placeholder")), FormField::text(tstatic!("nats.field_value"), "", "")];
                let bucket = name.clone();
                let build: Build = Rc::new(move |values| {
                    let key = values[0].trim().to_owned();
                    if key.is_empty() {
                        return Err(t!("nats.key_needed").into_owned());
                    }
                    Ok(("kv_put", Some(bucket.clone()), serde_json::json!({"key": key, "data": values[1]}), t!("nats.value_saved", key = key.as_str()).into_owned()))
                });
                form(self, &view, t!("nats.put_key").into_owned(), tstatic!("nats.save"), fields, build, window, cx);
            }
            Action::SaveValue => {
                let Some((key, revision, text)) = view.read(cx).value_edit(cx) else { return };
                if view.read(cx).value_from_elsewhere() {
                    return view.update(cx, |view, cx| view.say(t!("nats.value_from_elsewhere", key = key.as_str()).into_owned(), true, cx));
                }
                let payload = serde_json::json!({"key": key, "data": text, "revision": revision});
                self.nats_gate_later(view.clone(), "kv_put", Some(name.clone()), payload, t!("nats.value_saved", key = key.as_str()).into_owned(), t!("nats.save_value").into_owned(), cx);
            }
            Action::DeleteKey | Action::PurgeKey => {
                let Some(key) = view.read(cx).selected_key() else { return };
                let purge = action == Action::PurgeKey;
                let (kind, title, ok, confirm) = if purge {
                    ("kv_purge", t!("nats.purge_key"), tstatic!("nats.purge"), t!("nats.confirm_purge_key", key = key.as_str(), bucket = name.as_str()))
                } else {
                    ("kv_delete", t!("nats.delete_key"), tstatic!("nats.delete"), t!("nats.confirm_delete_key", key = key.as_str(), bucket = name.as_str()))
                };
                direct(self, &view, title.into_owned(), Some(confirm.into_owned()), ok, kind, Some(name.clone()), serde_json::json!({"key": key}), (if purge { t!("nats.key_purged", key = key.as_str()) } else { t!("nats.key_deleted", key = key.as_str()) }).into_owned(), window, cx);
            }
            Action::DeleteBucket => {
                direct(self, &view, t!("nats.delete_bucket").into_owned(), Some(t!("nats.confirm_delete_bucket", bucket = name.as_str()).into_owned()), tstatic!("nats.delete"), "kv_delete_bucket", Some(name.clone()), serde_json::json!({}), t!("nats.bucket_deleted", bucket = name.as_str()).into_owned(), window, cx);
            }
            Action::NewStore => {
                let fields = vec![
                    FormField::line(tstatic!("nats.field_store_name"), "", ""),
                    FormField::line(tstatic!("nats.field_description"), "", ""),
                    FormField::choice(tstatic!("nats.field_storage"), &["file", "memory"]),
                    FormField::line(tstatic!("nats.field_replicas"), "1", ""),
                ];
                let build: Build = Rc::new(|values| {
                    let replicas = values[3].trim().parse::<i64>().map_err(|_| t!("nats.number_invalid", field = t!("nats.field_replicas").into_owned()).into_owned())?;
                    let name = values[0].trim().to_owned();
                    if name.is_empty() {
                        return Err(t!("nats.store_name_needed").into_owned());
                    }
                    let config = serde_json::json!({"description": values[1].trim(), "storage": values[2], "replicas": replicas});
                    Ok(("object_create_store", Some(name.clone()), serde_json::json!({"config": config}), t!("nats.store_created", store = name.as_str()).into_owned()))
                });
                form(self, &view, t!("nats.new_store").into_owned(), tstatic!("nats.create"), fields, build, window, cx);
            }
            Action::DeleteStore => {
                direct(self, &view, t!("nats.delete_store").into_owned(), Some(t!("nats.confirm_delete_store", store = name.as_str()).into_owned()), tstatic!("nats.delete"), "object_delete_store", Some(name.clone()), serde_json::json!({}), t!("nats.store_deleted", store = name.as_str()).into_owned(), window, cx);
            }
            Action::DeleteObject => {
                let Some(object) = selected("name", cx) else { return };
                direct(self, &view, t!("nats.delete_object").into_owned(), Some(t!("nats.confirm_delete_object", object = object.as_str(), store = name.as_str()).into_owned()), tstatic!("nats.delete"), "object_delete", Some(name.clone()), serde_json::json!({"name": object}), t!("nats.object_deleted", object = object.as_str()).into_owned(), window, cx);
            }
            Action::Upload => {
                let prompt = cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t!("nats.choose_file").into()) });
                let store = name.clone();
                let upload_view = view.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let Ok(Ok(Some(paths))) = prompt.await else { return };
                    let Some(path) = paths.into_iter().next() else { return };
                    let _ = this.update_in(cx, |this, window, cx| {
                        if let Err(closed) = same_connection(&upload_view, asked, cx) {
                            return upload_view.update(cx, |view, cx| view.say(closed, true, cx));
                        }
                        let file = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                        let fields = vec![FormField::line(tstatic!("nats.field_object_name"), file, ""), FormField::line(tstatic!("nats.field_description"), "", "")];
                        let source = path.to_string_lossy().into_owned();
                        let build: Build = Rc::new(move |values| {
                            let object = values[0].trim().to_owned();
                            if object.is_empty() {
                                return Err(t!("nats.object_name_needed").into_owned());
                            }
                            Ok(("object_put", Some(store.clone()), serde_json::json!({"name": object, "source": source, "description": values[1].trim()}), t!("nats.object_uploaded", object = object.as_str()).into_owned()))
                        });
                        let view = upload_view.clone();
                        let on_ok: FormOk = Rc::new(move |this, values, cx| {
                            same_connection(&view, asked, cx)?;
                            let (kind, object, payload, done) = build(&values)?;
                            this.nats_gate_later(view.clone(), kind, object, payload, done, t!("nats.upload").into_owned(), cx);
                            Ok(())
                        });
                        this.open_redis_form(t!("nats.upload").into_owned(), None, tstatic!("nats.upload"), false, fields, on_ok, window, cx);
                    });
                })
                .detach();
            }
            Action::Download => {
                let Some(object) = selected("name", cx) else { return };
                let directory = crate::platform::save_dialog_dir();
                let prompt = crate::platform::prompt_for_new_path(cx, &directory, &safe_name(&object));
                let view = view.clone();
                cx.spawn_in(window, async move |_, cx| {
                    let Ok(Ok(Some(path))) = prompt.await else { return };
                    view.update(cx, |view, cx| match view.released() == asked {
                        true => view.download(object, path.to_string_lossy().into_owned(), cx),
                        false => view.say(t!("nats.connection_closed").into_owned(), true, cx),
                    });
                })
                .detach();
            }
        }
    }

    /// A subscription in a queue group (the tab asks): it takes messages from the workers of the group, so it is a change. A read-only
    /// connection refuses; a Production one (or one that asks) confirms; then the tab joins the group.
    pub(in crate::app) fn nats_queue_subscribe(&mut self, view: Entity<SubscribeView>, subscription: Subscription_, window: &mut Window, cx: &mut Context<Self>) {
        let connection = self.nats_tab_connection(&view, cx);
        let gate = self.connection_action_gate(&connection, tstatic!("nats.changing_is"));
        if let Some(reason) = gate.read_only {
            view.update(cx, |view, cx| view.refuse(format!("{reason} ({})", t!("nats.queue_refused_read_only")), cx));
            return;
        }
        // A question left open may be answered after the connection went, or after it became read-only.
        let join: FormOk = {
            let (view, subscription, asked) = (view.clone(), subscription.clone(), view.read(cx).released());
            Rc::new(move |this, _, cx| {
                let connection = this.nats_tab_connection(&view, cx);
                let refused = if view.read(cx).released() != asked {
                    Some(t!("nats.connection_closed").into_owned())
                } else {
                    this.connection_action_gate(&connection, tstatic!("nats.changing_is")).read_only
                };
                match refused {
                    Some(reason) => view.update(cx, |view, cx| view.refuse(reason, cx)),
                    None => {
                        let source = this.nats_source(&connection);
                        view.update(cx, |view, cx| view.add_subscription(subscription.clone(), Some(source), cx));
                    }
                }
                Ok(())
            })
        };
        if gate.needs_ack {
            let message = format!(
                "{}\n\n{}",
                t!("nats.confirm_queue_subscribe", subject = subscription.subject.as_str(), queue = subscription.queue.as_deref().unwrap_or_default()),
                t!("nats.on_connection", subject = gate.subject.as_str())
            );
            self.confirm_redis(t!("nats.are_you_sure").into_owned(), message, tstatic!("nats.subscribe"), join, window, cx);
        } else {
            let _ = join(self, Vec::new(), cx);
        }
    }

    fn nats_tab_connection(&self, view: &Entity<SubscribeView>, cx: &gpui::App) -> String {
        view.read(cx).connection().to_owned()
    }

    /// A request asked for in a dialog: it is sent once the rules allow it (see [`Self::nats_request_now`]), on the window that follows
    /// the dialog's closing.
    fn nats_request_later(&mut self, view: Entity<NatsView>, payload: serde_json::Value, cx: &mut Context<Self>) {
        let Some(handle) = self.driver_runtime.window else { return };
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |this, cx| this.nats_request_now(view, payload, window, cx));
            });
        })
        .detach();
    }

    /// A request goes to whoever listens on the subject, which may act on it (a request to a service is a command): it is a change for
    /// the connection's rules. A read-only connection refuses, a Production one asks; the reply is then kept in the Reply pane.
    fn nats_request_now(&mut self, view: Entity<NatsView>, payload: serde_json::Value, window: &mut Window, cx: &mut Context<Self>) {
        let subject = payload.get("subject").and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
        let what = t!("nats.request_to", subject = subject.as_str()).into_owned();
        let view_for_run = view.clone();
        let run: FormOk = Rc::new(move |this, _, cx| {
            let payload = payload.clone();
            this.nats_update(&view_for_run, cx, |view, cx| view.request(payload, cx));
            Ok(())
        });
        self.nats_change(&view, what, None, tstatic!("nats.send"), run, window, cx);
    }

    /// Runs a change once the connection's rules allow it, on the window: a destructive change says what it will do first.
    #[allow(clippy::too_many_arguments)]
    fn nats_gate_later(&mut self, view: Entity<NatsView>, kind: &'static str, object: Option<String>, payload: serde_json::Value, done: String, what: String, cx: &mut Context<Self>) {
        let Some(handle) = self.driver_runtime.window else { return };
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    let view_for_run = view.clone();
                    let run: FormOk = Rc::new(move |this, _, cx| {
                        let (object, payload, done) = (object.clone(), payload.clone(), done.clone());
                        this.nats_update(&view_for_run, cx, |view, cx| view.mutate(kind, object, payload, done, cx));
                        Ok(())
                    });
                    this.nats_change(&view, what, None, tstatic!("nats.apply"), run, window, cx);
                });
            });
        })
        .detach();
    }

    /// [`Self::nats_gate_later`] for a destructive change: `confirm` says what it will do.
    #[allow(clippy::too_many_arguments)]
    fn nats_confirm_later(&mut self, view: Entity<NatsView>, kind: &'static str, object: Option<String>, payload: serde_json::Value, done: String, confirm: String, ok_text: &'static str, cx: &mut Context<Self>) {
        let Some(handle) = self.driver_runtime.window else { return };
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    let view_for_run = view.clone();
                    let run: FormOk = Rc::new(move |this, _, cx| {
                        let (object, payload, done) = (object.clone(), payload.clone(), done.clone());
                        this.nats_update(&view_for_run, cx, |view, cx| view.mutate(kind, object, payload, done, cx));
                        Ok(())
                    });
                    this.nats_change(&view, String::new(), Some(confirm), ok_text, run, window, cx);
                });
            });
        })
        .detach();
    }

    /// Writes the rows of the tab to a file the user names: CSV or JSON by its extension.
    fn nats_export(&mut self, view: Entity<NatsView>, window: &mut Window, cx: &mut Context<Self>) {
        let directory = crate::platform::save_dialog_dir();
        let stem = {
            let view = view.read(cx);
            safe_name(if view.target().name().is_empty() { "nats" } else { view.target().name() })
        };
        let prompt = crate::platform::prompt_for_new_path(cx, &directory, &format!("{stem}.csv"));
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(path))) = prompt.await else { return };
            view.update(cx, |view, cx| view.export_to(path, cx));
        })
        .detach();
    }
}

/// A file name for what the user opened: the characters a file name cannot hold become `_`.
fn safe_name(name: &str) -> String {
    name.chars().map(|ch| if matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control() { '_' } else { ch }).collect()
}

/// The context menu of a NATS row of the tree.
pub(in crate::app) fn build_nats_node_menu(menu: PopupMenu, root: gpui::WeakEntity<AppRoot>, node: NatsNode) -> PopupMenu {
    let item = |label: &'static str, icon: Icon, root: &gpui::WeakEntity<AppRoot>, action: MenuAction| {
        let root = root.clone();
        let action = Rc::new(action);
        PopupMenuItem::new(label).icon(icon).on_click(move |_, window, app| {
            let action = action.clone();
            let _ = root.update(app, |this, cx| action(this, window, cx));
        })
    };
    match node {
        NatsNode::Item { connection, target } => {
            let open = {
                let (connection, target) = (connection.clone(), target.clone());
                item(tstatic!("nats.open"), menu_icon(Lucide::FolderOpen), &root, Box::new(move |this, window, cx| this.open_nats(&connection, target.clone(), window, cx)))
            };
            let subscribe = {
                let connection = connection.clone();
                item(tstatic!("nats.subscribe"), menu_icon(Lucide::Radio), &root, Box::new(move |this, window, cx| this.open_nats_subscribe(&connection, window, cx)))
            };
            let copy = {
                let name = target.name().to_owned();
                item(tstatic!("nats.copy_name"), menu_icon(Lucide::Copy), &root, Box::new(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(name.clone()))))
            };
            let menu = menu.item(open).item(subscribe);
            if target.name().is_empty() { menu } else { menu.separator().item(copy) }
        }
        NatsNode::Group { connection, group } => {
            let (label, create): (&'static str, Action) = match group.as_str() {
                "kv" => (tstatic!("nats.new_bucket"), Action::NewBucket),
                "objects" => (tstatic!("nats.new_store"), Action::NewStore),
                _ => (tstatic!("nats.new_stream"), Action::NewStream),
            };
            let new = {
                let connection = connection.clone();
                item(label, menu_icon(Lucide::CirclePlus), &root, Box::new(move |this, window, cx| this.nats_create_from_tree(&connection, create, window, cx)))
            };
            let subscribe = item(tstatic!("nats.subscribe"), menu_icon(Lucide::Radio), &root, Box::new(move |this, window, cx| this.open_nats_subscribe(&connection, window, cx)));
            menu.item(new).item(subscribe)
        }
    }
}

impl AppRoot {
    /// A create of the tree's menu: the server tab of the connection opens (it is where the tab's dialogs run) and the dialog follows.
    pub(in crate::app) fn nats_create_from_tree(&mut self, connection: &str, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.open_nats(connection, Target::Server, window, cx);
        // This connection's server tab, or none: another connection's tab may be the active one when this one could not open.
        let Some(tab) = self.workspace.tabs().iter().find(|tab| tab.kind == TabKind::Nats && tab.connection_id == connection && tab.collection == "server:").map(|tab| tab.id) else { return };
        if let Some(NatsTab::Browse(view)) = self.nats_tabs.get(&tab).cloned() {
            self.nats_action(view, action, window, cx);
        }
    }
}

impl AppRoot {
    /// Reopens a closed NATS tab from what it remembered (`stream:orders`, `subscribe:`).
    pub(in crate::app) fn reopen_nats(&mut self, connection: &str, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (tag, name) = key.split_once(':').unwrap_or(("server", ""));
        match tag {
            "subscribe" => self.open_nats_subscribe(connection, window, cx),
            "stream" => self.open_nats(connection, Target::Stream(name.to_owned()), window, cx),
            "bucket" => self.open_nats(connection, Target::Bucket(name.to_owned()), window, cx),
            "store" => self.open_nats(connection, Target::Store(name.to_owned()), window, cx),
            _ => self.open_nats(connection, Target::Server, window, cx),
        }
    }
}
