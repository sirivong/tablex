//! The app's end of the local channel from `tablex-mcp` (see `engine_connect::app_channel`): a
//! request is read and answered on background threads, handed to the UI through a channel, and
//! done here on the UI thread with the same code the sidebar and the Run button use, so every
//! rule of the app (confirmations, production and read-only connection types, smart commit)
//! applies. Nothing here runs a statement on its own.

use super::*;
use engine_connect::app_channel::{BindError, Handler, Listener, Reply, Request};
use std::path::Path;

/// How long a connection thread waits for the UI to take a request before it answers "no".
const UI_WAIT: Duration = Duration::from_secs(30);

type Pending = (Request, std::sync::mpsc::Sender<Reply>);

/// The listening socket and the task that carries requests to the UI.
#[derive(Default)]
pub(super) struct ChannelUi {
    listener: Option<Listener>,
    _task: Option<Task<()>>,
    _quit: Option<gpui::Subscription>,
}

impl ChannelUi {
    /// Stops listening and removes the socket file.
    pub(super) fn stop(&mut self) {
        self.listener.take();
        self._task.take();
    }
}

impl AppRoot {
    /// Starts listening on the channel of the app data dir (a socket, on Windows a named pipe). A
    /// second tablex leaves the first one's alone (and says so in the Error Log).
    #[cfg(not(test))]
    pub(super) fn start_app_channel(&mut self, cx: &mut Context<Self>) {
        let Some(path) = engine_connect::app_channel::socket_path() else {
            return;
        };
        // The socket and token of older versions sat in the data folder: they moved into `channel/`.
        engine_connect::app_channel::remove_legacy_files();
        if let Err(error) = self.listen_on_app_channel(&path, cx) {
            self.report_warning(
                Area::App,
                None,
                format!("The channel for AI agents is off: {error}"),
            );
        }
    }

    /// Listens on `path`; requests are done by [`Self::handle_channel_request`].
    pub(super) fn listen_on_app_channel(
        &mut self,
        path: &Path,
        cx: &mut Context<Self>,
    ) -> Result<(), BindError> {
        let (requests, inbox) = smol::channel::unbounded::<Pending>();
        // Runs on a connection thread: never the UI thread, so a request that waits for the UI
        // blocks nothing but its own connection.
        let handler: Handler = Arc::new(move |request| {
            // A question waits for the user, as long as they take (the channel ends the wait when
            // its client goes); everything else only for the UI to take it up.
            let waits_for_user = matches!(request, Request::Approval { .. });
            let (reply_to, reply) = std::sync::mpsc::channel();
            if requests.send_blocking((request, reply_to)).is_err() {
                return Reply::error("tablex is closing");
            }
            if waits_for_user {
                return reply
                    .recv()
                    .unwrap_or_else(|_| Reply::error("the question was withdrawn or tablex is closing"));
            }
            reply
                .recv_timeout(UI_WAIT)
                .unwrap_or_else(|_| Reply::error("tablex did not answer in time"))
        });
        self.app_channel.listener = Some(Listener::bind(path, handler)?);
        self.app_channel._task = Some(cx.spawn(async move |this, cx| {
            while let Ok((request, reply_to)) = inbox.recv().await {
                // A question keeps its sender until the user answers it.
                let mut reply_to = Some(reply_to);
                let done = this.update(cx, |this, cx| match request {
                    Request::Approval { ask, .. } => {
                        if let Some(reply_to) = reply_to.take() {
                            this.enqueue_approval(ask, reply_to, cx);
                        }
                        None
                    }
                    request => Some(this.handle_channel_request(request, cx)),
                });
                match done {
                    Ok(Some(reply)) => {
                        if let Some(reply_to) = reply_to.take() {
                            let _ = reply_to.send(reply);
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        if let Some(reply_to) = reply_to.take() {
                            let _ = reply_to.send(Reply::error("tablex is closing"));
                        }
                        break;
                    }
                }
            }
        }));
        // The socket file goes with a clean exit.
        self.app_channel._quit = Some(cx.on_app_quit(|this, _| {
            this.app_channel.stop();
            this.decline_approvals();
            async {}
        }));
        Ok(())
    }

    /// One request, on the UI thread. The reply says whether it was taken up: a table that is
    /// still loading in the sidebar, or a query that is running, is not waited for.
    pub(super) fn handle_channel_request(&mut self, request: Request, cx: &mut Context<Self>) -> Reply {
        // Only a `show_query` with `run` that the app put in the editor instead says why.
        let mut not_run = None;
        let result = match request {
            // The channel answers pings itself.
            Request::Ping { .. } => Ok(()),
            Request::ConnectionsChanged {} => self.channel_reload_connections(cx),
            // The client of a question went away (the channel says so).
            Request::Withdraw { id } => {
                self.withdraw_approval(&id, cx);
                Ok(())
            }
            // Questions are taken by `enqueue_approval`, from the channel's own task only.
            Request::Approval { .. } => Err("a question is not taken here".into()),
            Request::OpenObject {
                connection_id,
                database,
                schema,
                object,
                ..
            } => self.channel_open_object(&connection_id, database, schema, object, cx),
            Request::ShowQuery {
                connection_id,
                database,
                text,
                run,
                ..
            } => self
                .channel_show_query(&connection_id, database, text, run, cx)
                .map(|why| not_run = why),
        };
        match result {
            Ok(()) => Reply { not_run, ..Reply::ok() },
            Err(message) => Reply::error(message),
        }
    }

    fn channel_reload_connections(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        if self.scenario_ui.service.is_some() {
            return Err("this tablex is a UI scenario with no saved connections".into());
        }
        if self.refresh_saved_connections(cx) {
            Ok(())
        } else {
            Err("the saved connections could not be read (see the Error Log)".into())
        }
    }

    /// The saved connection, usable for a tab.
    fn channel_connection(&self, connection_id: &str) -> Result<SavedConnection, String> {
        let saved = self
            .saved_connections
            .iter()
            .find(|saved| saved.matches_id(connection_id))
            .ok_or_else(|| format!("no saved connection `{connection_id}` in tablex"))?;
        if saved.disabled {
            return Err(format!("the connection `{}` is disabled", saved.name));
        }
        Ok(saved.clone())
    }

    fn channel_open_object(
        &mut self,
        connection_id: &str,
        database: Option<String>,
        schema: Option<String>,
        object: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let saved = self.channel_connection(connection_id)?;
        let id = saved.id.to_string();
        let Some(database) = database.filter(|database| !database.is_empty()) else {
            return Err("`database` is required to open an object".into());
        };
        let connection = NavigatorNodeId::Connection { connection: id.clone() };
        let (path, mongo) = if saved.kind == ConnectionKind::Mongodb {
            (vec![connection], Some((database, object)))
        } else if navigator::sql_driver::is_sql_kind(saved.kind) {
            // A driver without schemas has one schema named like its database.
            let schema = match schema.filter(|schema| !schema.is_empty()) {
                Some(schema) => schema,
                None if !self.sql_supports_schemas(&id) && self.schema_is_database_of(&id) => database.clone(),
                None if !self.sql_supports_schemas(&id) => String::new(),
                None => return Err("this connection has schemas: `schema` is required".into()),
            };
            (
                vec![
                    connection,
                    NavigatorNodeId::Database {
                        connection: id.clone(),
                        database: database.clone(),
                    },
                    NavigatorNodeId::Schema {
                        connection: id.clone(),
                        database: database.clone(),
                        schema: schema.clone(),
                    },
                    NavigatorNodeId::ObjectGroup {
                        connection: id.clone(),
                        database: database.clone(),
                        schema: schema.clone(),
                        group: ObjectGroup::Tables,
                    },
                    NavigatorNodeId::Object {
                        connection: id,
                        database,
                        schema,
                        object,
                    },
                ],
                None,
            )
        } else {
            return Err(format!(
                "a {:?} connection has no tables or collections to open",
                saved.kind
            ));
        };
        self.locate_and_open_in_sidebar(path, mongo, cx)?;
        self.bring_window_to_front(cx);
        Ok(())
    }

    fn channel_show_query(
        &mut self,
        connection_id: &str,
        database: Option<String>,
        text: String,
        run: bool,
        cx: &mut Context<Self>,
    ) -> Result<Option<String>, String> {
        let saved = self.channel_connection(connection_id)?;
        let id = saved.id.to_string();
        let database = database.unwrap_or_default();
        // The tool layer's rules, applied again here: the channel is also reachable by a program
        // that is not the MCP server, so the app does not rely on what the sender checked. A
        // connection the user has not opened to agents is not touched at all.
        let access = self.effective_for(&id).agent_access;
        if access < engine_agent::AgentAccess::Read {
            return Err(format!(
                "agent access to `{}` is `{access}`: the user can allow it in tablex (Settings > AI, or the connection's Overrides)",
                saved.name
            ));
        }
        // NATS has no query language: an agent reads and changes it with its own tools.
        if saved.kind == ConnectionKind::Nats {
            return Err("a NATS connection has no query editor: use nats_read and nats_write".into());
        }
        // With `run`, only one read goes through the Run button's path. DuckDB SQL reads and writes
        // files and URLs, and this tab runs on the instance of the user's own connection, with file
        // access on: a query from an MCP client is only put in the editor, whatever the client asked.
        let mut not_run = if !run {
            None
        } else if saved.kind == ConnectionKind::Duckdb {
            Some("DuckDB SQL can read and write files and the network".to_owned())
        } else {
            match engine_agent::ConnectionKind::from_driver_id(saved.kind.driver_id()) {
                Some(kind) => engine_agent::ToolLayer::check_runs_as_read(kind, access, &text)
                    .err()
                    .map(|error| error.to_string()),
                None => Some("this kind of connection is not run from an agent".to_owned()),
            }
        };
        // Exactly one aggregation call on one collection goes to the aggregation builder, with the
        // pipeline as written (comments included); any other MongoDB text stays a script.
        if saved.kind == ConnectionKind::Mongodb {
            if let Some(aggregate) = engine_agent::single_aggregate(&text) {
                let database = aggregate.database.clone().unwrap_or_else(|| database.clone());
                if !database.is_empty() && self.mongo_may_aggregate(&id) {
                    return Ok(self.channel_open_aggregate(&id, &database, &aggregate, run, not_run, cx));
                }
            }
        }
        let tab_id = match saved.kind {
            ConnectionKind::Mongodb => {
                self.open_mongo_script_tab(&id, &database, "");
                self.workspace.active_tab().map(|tab| tab.id)
            }
            ConnectionKind::Redis => {
                let target = NavigatorNodeId::Connection { connection: id.clone() };
                if database.is_empty() {
                    self.open_redis_console_for_node(&target)
                        .then(|| self.workspace.active_tab().map(|tab| tab.id))
                        .flatten()
                } else {
                    Some(self.open_redis_console_tab(&id, &database))
                }
            }
            _ => Some(self.workspace.open_query_tab_with_metadata(
                "Query",
                TabMetadata {
                    connection_id: id.clone(),
                    database,
                    ..Default::default()
                },
            )),
        };
        let Some(tab_id) = tab_id else {
            return Err("could not open a query tab for this connection".into());
        };
        // A SQL run goes to the server read-only (`payload.read_only`), which refuses a write the
        // checks missed (a stored function that writes): a driver that cannot do that (Trino) is judged
        // by the classifier and the blocked functions above, as the MCP tools do.
        let sql_run = !matches!(saved.kind, ConnectionKind::Mongodb | ConnectionKind::Redis);
        // Fail closed: a driver whose capabilities are not known yet (nothing connected on a fresh
        // launch) may ignore `payload.read_only`, so the query is only put in the editor.
        if run && sql_run && not_run.is_none() && !self.driver_capabilities_known(tab_id) {
            not_run = Some(
                "tablex has not confirmed that this connection's driver can run a query read-only (it is known once the connection is open)"
                    .to_owned(),
            );
        }
        let run = run && not_run.is_none();
        if let Some(tab) = self.workspace.tab_mut(tab_id) {
            tab.sql = text.clone();
        }
        if run && sql_run {
            if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                runtime.agent_read_only_text = Some(text);
            }
        }
        self.notify_chrome(cx);
        self.bring_window_to_front(cx);
        if run {
            // The Run button's own path: the app's rules decide whether it asks first or refuses.
            self.run_tab_query_explicit(tab_id, cx);
        }
        Ok(not_run)
    }

    /// Whether the aggregation builder may be opened on the connection: its driver is not known to lack
    /// `mongo_aggregate` (a connection that is not open yet is not known to, and the tab asks for the
    /// connection like any other).
    fn mongo_may_aggregate(&self, connection: &str) -> bool {
        self.scenario_ui.service.is_some()
            || self
                .driver_runtime
                .capabilities
                .get(connection)
                .is_none_or(|capabilities| capabilities.has(engine_driver_api::Capability::QueryMongoAggregate))
    }

    /// Opens an Aggregate tab on `database`.`collection` with a pipeline an agent sent. It is
    /// run only when the channel's checks passed (`not_run` empty), the pipeline parses and the
    /// pipeline does not write: a write stage always needs the user's confirmation in the tab.
    fn channel_open_aggregate(
        &mut self,
        connection: &str,
        database: &str,
        aggregate: &engine_agent::ScriptAggregate,
        run: bool,
        mut not_run: Option<String>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let mut draft = crate::aggregate::AggregateDraft::new();
        // The text is kept whether or not it parses: the tab shows the error.
        let _ = draft.apply_text(&aggregate.pipeline);
        if run && not_run.is_none() {
            not_run = super::aggregate::run::aggregate_run_blocker(&draft)
                .or_else(|| draft.final_write().map(|write| t!("aggregate.agent_write_not_run", operator = write.operator).into_owned()));
        }
        let tab_id = self.open_aggregate_tab(connection, database, &aggregate.collection, draft, cx);
        self.notify_chrome(cx);
        self.bring_window_to_front(cx);
        if run && not_run.is_none() {
            self.run_aggregate_confirmed(tab_id, false, cx);
        }
        not_run
    }

    /// The app and its window to the front (once the current update has finished: the window
    /// cannot be updated while this entity is). While a question of an MCP client is on screen or
    /// waiting, the window is not activated, only the system's attention is asked for (the dock
    /// icon bounces): a window that comes forward over what the user is typing would give a
    /// keystroke meant for something else to the approval dialog.
    fn bring_window_to_front(&self, cx: &mut Context<Self>) {
        let questioning = self.approvals.busy();
        if !questioning {
            cx.activate(true);
        }
        if let Some(window) = self.driver_runtime.window {
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, _| {
                    if questioning {
                        window.request_attention();
                    } else {
                        window.activate_window();
                    }
                });
            });
        }
    }
}
