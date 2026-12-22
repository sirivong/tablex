//! The NATS tab: what a stream, a Key-Value bucket, an Object store or the server holds, and what can be done with it.
//!
//! The rows are the driver's pages (`dbengine-nats`) drawn by a `gpui-component` `DataTable`, which builds only the rows in view; a row
//! is cells of text with no entity or timer of its own. The detail of the selected row (a message's headers and data, pretty-printed
//! when it is JSON; a key's value, which can be edited) is a panel at the side. Every request runs on the tab's own session off the UI
//! thread; a newer read replaces the one in flight (its answer is dropped).
//!
//! Browsing reads through an ephemeral consumer the driver deletes again: it leaves nothing on the server. A change (publish, put,
//! purge, delete, create) goes through a dialog that names the connection; a read-only connection refuses it, and a destructive one
//! always asks first.

use std::sync::Arc;

use gpui::{ClipboardItem, Entity, SharedString, Subscription, WeakEntity};
use gpui_component::input::{InputEvent, InputState, Textarea, TextareaState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_component::IndexPath;

use super::super::*;
use super::model::{detail_of, messages_payload, stream_config, Detail, Grid, Pane, Start, Target};
use super::session::{release, with_api, Reply, Slot, Source};

/// The rows one read asks for.
const PAGE_ROWS: u64 = 100;
/// The keys one page of a bucket lists.
const KEY_ROWS: u64 = 500;
/// The width of the detail panel.
const DETAIL_WIDTH: f32 = 380.0;
/// The widest and narrowest a column starts out.
const MIN_COLUMN: f32 = 70.0;
const MAX_COLUMN: f32 = 420.0;

/// The width a column starts with: wide for text, narrow for a number.
fn column_width(name: &str, number: bool) -> f32 {
    match name {
        "subjects" | "description" | "digest" => MAX_COLUMN,
        // What the row is about comes first and gets the room: the payload.
        "data" | "value" => 320.0,
        "headers" => 220.0,
        "subject" | "key" | "name" | "filter" => 200.0,
        "time" | "created" | "modified" | "received" => 170.0,
        "size" | "seq" | "revision" => 80.0,
        "truncated" | "format" => 90.0,
        _ if number => 90.0,
        _ => 120.0,
    }
    .clamp(MIN_COLUMN, MAX_COLUMN)
}

pub(super) struct GridDelegate {
    grid: Arc<Grid>,
    empty: SharedString,
}

impl TableDelegate for GridDelegate {
    fn columns_count(&self, _: &gpui::App) -> usize {
        self.grid.columns.len()
    }

    fn rows_count(&self, _: &gpui::App) -> usize {
        self.grid.rows.len()
    }

    fn column(&self, ix: usize, _: &gpui::App) -> Column {
        let column = &self.grid.columns[ix];
        let built = Column::new(column.name.clone(), column.name.clone()).width(px(column_width(&column.name, column.number))).movable(false);
        if column.number {
            built.text_right()
        } else {
            built
        }
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> gpui::Stateful<Div> {
        let row = div().id(("nats-row", row_ix));
        if row_ix < self.grid.rows.len() {
            row.debug_selector(move || format!("nats-row-{row_ix}"))
        } else {
            row
        }
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        if row_ix >= self.grid.rows.len() {
            return div().into_any_element();
        }
        let faint = self.grid.nulls[row_ix][col_ix];
        div()
            .size_full()
            .truncate()
            .text_size(px(12.0))
            .text_color(if faint { theme::text_faint() } else { theme::text() })
            .debug_selector(move || format!("nats-cell-{row_ix}-{col_ix}"))
            .child(self.grid.display(row_ix, col_ix))
            .into_any_element()
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        div().size_full().flex().items_center().justify_center().text_size(px(12.0)).text_color(theme::text_muted()).child(self.empty.clone())
    }
}

pub(in crate::app) struct NatsView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    connection: String,
    target: Target,
    pane: Pane,
    session: Slot,
    /// Counts the sessions let go of: the answer of a request made on one is not applied.
    released: u64,
    /// Numbers the reads: the answer of an older one is dropped.
    generation: u64,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    /// What the last change said, and whether it failed.
    notice: Option<(String, bool)>,
    disconnected: bool,
    table: Entity<TableState<GridDelegate>>,
    grid: Arc<Grid>,
    truncated: bool,
    total: Option<u64>,
    selected: Option<usize>,
    detail: Option<Detail>,
    detail_input: Entity<TextareaState>,
    /// The detail's text is a key's value that Save writes (the revision it was read at).
    editing: Option<(String, u64)>,
    /// The editor's text differs from the value it was filled with: there is something to save.
    edited: bool,
    /// The connection dropped with a value typed: the detail keeps it, its row gone or not, until another row is picked, the pane
    /// changes or it is saved.
    held: bool,
    /// The server the tab reads from (see [`Self::on_server`]), and the one a held value was read from.
    server: String,
    held_from: String,
    // The controls of the panes.
    start_select: Entity<SelectState<Vec<SharedString>>>,
    start: Start,
    start_value: Entity<InputState>,
    subject: Entity<InputState>,
    key_filter: Entity<InputState>,
    /// The first and the last sequence of the page, for the pages before and after it.
    first_seq: Option<u64>,
    last_seq: Option<u64>,
    before: Option<u64>,
    after: Option<u64>,
    /// A start was picked since Newer was pressed: its value is asked for, while the page shown stays the one after the last.
    start_picked: bool,
    /// The key whose history is shown.
    history_key: Option<String>,
    show_deleted: bool,
    /// The configuration of the stream, read with its Info (what Edit sends back).
    config: Option<serde_json::Value>,
    /// A reply of a request (the Reply pane): what was asked.
    request: Option<serde_json::Value>,
    /// The request is sent by the next read of the Reply pane (it was asked for just now), not by any other: a refresh or a reconnect
    /// shows the reply there is and never sends a request again.
    send_request: bool,
    /// Numbers the requests: the answer of an earlier one is dropped.
    request_number: u64,
    /// The last request has not been answered yet.
    awaiting_reply: bool,
    /// What the last request answered, or why it failed.
    reply: Option<Result<Grid, String>>,
    /// Keys: the revision the page after the one shown starts after.
    keys_after: Option<u64>,
    /// Keys: where an empty page that says there is more got to (the scan stopped over deleted keys): the next page starts after it.
    keys_cursor: Option<u64>,
    /// Tells whether the read of the whole value of the selected row is still wanted.
    full_generation: u64,
    /// Set when an export in progress should stop re-reading cut values (the tab read something else, or the connection went).
    export_cancel: Arc<std::sync::atomic::AtomicBool>,
    /// A source the app handed over for the next request.
    handed: Option<Result<Source, String>>,
    /// The text the detail's editor takes at the next draw (there is a window to set it with only then).
    pending_detail: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl NatsView {
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, connection: String, target: Target, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let delegate = GridDelegate { grid: Arc::new(Grid::default()), empty: t!("nats.reading").into_owned().into() };
        let table = cx.new(|cx| TableState::new(delegate, window, cx).col_resizable(true).col_movable(false).sortable(false).row_header(false));
        let start_select = cx.new(|cx| SelectState::new(Start::ALL.iter().map(|start| SharedString::from(start.label())).collect::<Vec<_>>(), Some(IndexPath::default().row(0)), window, cx));
        let start_value = cx.new(|cx| InputState::new(window, cx).placeholder(t!("nats.start_value_placeholder")));
        let subject = cx.new(|cx| InputState::new(window, cx).placeholder(t!("nats.subject_filter_placeholder")));
        let key_filter = cx.new(|cx| InputState::new(window, cx).placeholder(t!("nats.key_filter_placeholder")));
        let detail_input = cx.new(|cx| TextareaState::new(window, cx).soft_wrap(true).placeholder(t!("nats.detail_placeholder")));
        let pane = target.panes()[0];
        let subscriptions = vec![
            cx.subscribe(&detail_input, |this: &mut Self, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let edited = this.detail.as_ref().is_some_and(|detail| input.read(cx).value().as_ref() != detail.value);
                    if edited != this.edited {
                        this.edited = edited;
                        cx.notify();
                    }
                }
            }),
            cx.subscribe(&table, |this: &mut Self, _, event: &TableEvent, cx| match event {
                // `select` puts its own selection into the table too, which says so again: that one is not new.
                TableEvent::SelectRow(row) if this.selected != Some(*row) => this.select(Some(*row), cx),
                TableEvent::ClearSelection if this.selected.is_some() => this.select(None, cx),
                _ => {}
            }),
            cx.subscribe(&start_select, |this: &mut Self, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    if let Some(start) = Start::ALL.into_iter().find(|start| start.label() == label.as_ref()) {
                        this.start = start;
                        this.start_picked = true;
                        cx.notify();
                    }
                }
            }),
            cx.subscribe(&subject, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.reload(cx);
                }
            }),
            cx.subscribe(&start_value, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.reload(cx);
                }
            }),
            cx.subscribe(&key_filter, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.reload(cx);
                }
            }),
        ];
        Self {
            root,
            tab_id,
            connection,
            target,
            pane,
            session: Slot::default(),
            released: 0,
            generation: 0,
            loading: false,
            loaded: false,
            error: None,
            notice: None,
            disconnected: false,
            table,
            grid: Arc::new(Grid::default()),
            truncated: false,
            total: None,
            selected: None,
            detail: None,
            detail_input,
            editing: None,
            edited: false,
            held: false,
            server: String::new(),
            held_from: String::new(),
            start_select,
            start: Start::Newest,
            start_value,
            subject,
            key_filter,
            first_seq: None,
            last_seq: None,
            before: None,
            after: None,
            start_picked: false,
            history_key: None,
            show_deleted: false,
            config: None,
            request: None,
            send_request: false,
            request_number: 0,
            awaiting_reply: false,
            reply: None,
            keys_after: None,
            keys_cursor: None,
            full_generation: 0,
            export_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pending_detail: None,
            handed: None,
            _subscriptions: subscriptions,
        }
    }

    pub(in crate::app) fn target(&self) -> &Target {
        &self.target
    }

    pub(in crate::app) fn connection(&self) -> &str {
        &self.connection
    }

    /// Where a request gets its session: a second one of the connection. Not while the app is being updated: a reopen is handed its
    /// source instead.
    fn source(&mut self, cx: &gpui::App) -> Result<Source, String> {
        if let Some(handed) = self.handed.take() {
            return handed;
        }
        self.root.read_with(cx, |root, _| root.nats_source(&self.connection)).unwrap_or_else(|_| Err(t!("nats.window_closing").into_owned()))
    }

    /// The source for the next request, given by the app when it updates the tab (the tab cannot ask the app then).
    pub(in crate::app) fn hand(&mut self, source: Result<Source, String>) {
        self.handed = Some(source);
    }

    // ---- reading ---------------------------------------------------------------------------------------------------------

    pub(in crate::app) fn start(&mut self, source: Result<Source, String>, cx: &mut Context<Self>) {
        self.read_with(source, cx);
    }

    /// Reads the pane again with the controls as they are now.
    pub(in crate::app) fn reload(&mut self, cx: &mut Context<Self>) {
        self.before = None;
        self.after = None;
        self.keys_after = None;
        let source = self.source(cx);
        self.disconnected &= source.is_err();
        self.read_with(source, cx);
    }

    /// The query of the pane for the controls; `Err` is what is wrong with them.
    fn query(&self, cx: &gpui::App) -> Result<(&'static str, Option<String>, serde_json::Value, u64), String> {
        let name = self.target.name().to_owned();
        let object = (!name.is_empty()).then_some(name.clone());
        Ok(match self.pane {
            Pane::Messages => {
                let value = self.start_value.read(cx).value().to_string();
                let (start, value) = match self.after {
                    Some(after) => (Start::Sequence, after.to_string()),
                    None => (self.start, value),
                };
                let payload = messages_payload(start, &value, self.subject.read(cx).value().as_ref(), self.before.filter(|_| start == Start::Newest))?;
                ("nats.messages", object, payload, PAGE_ROWS)
            }
            Pane::Info | Pane::Consumers => (self.pane.kind(), self.target.server_stream(), serde_json::json!({}), 0),
            Pane::Keys => {
                let filter = self.key_filter.read(cx).value().trim().to_string();
                let mut payload = serde_json::Map::new();
                if !filter.is_empty() {
                    payload.insert("filter".into(), serde_json::json!(filter));
                }
                if self.show_deleted {
                    payload.insert("include_deleted".into(), serde_json::json!(true));
                }
                if let Some(after) = self.keys_after {
                    payload.insert("after_seq".into(), serde_json::json!(after));
                }
                ("nats.kv_keys", object, serde_json::Value::Object(payload), KEY_ROWS)
            }
            Pane::History => {
                let key = self.history_key.clone().ok_or_else(|| t!("nats.history_pick_a_key").into_owned())?;
                ("nats.kv_history", object, serde_json::json!({"key": key}), 1000)
            }
            Pane::Objects => ("nats.objects", object, serde_json::json!({}), 1000),
            Pane::Server => ("nats.info", None, serde_json::json!({}), 0),
            // Sent by `send`, never read.
            Pane::Reply => return Err(t!("nats.nothing_here").into_owned()),
        })
    }

    fn read_with(&mut self, source: Result<Source, String>, cx: &mut Context<Self>) {
        // Another page or pane: an export still reading the cut values of the one before stops.
        self.cancel_export();
        // The Reply pane shows the reply there is; only a request asked for just now (or Send again) goes to the server.
        if self.pane == Pane::Reply {
            return if std::mem::take(&mut self.send_request) { self.send(source, cx) } else { self.show_reply(cx) };
        }
        let (kind, object, payload, limit) = match self.query(cx) {
            Ok(query) => query,
            Err(message) => {
                self.error = Some(message);
                self.loaded = true;
                self.apply(Grid::default(), false, None, cx);
                return;
            }
        };
        self.generation += 1;
        let generation = self.generation;
        self.loading = true;
        self.error = None;
        cx.notify();
        let slot = Arc::clone(&self.session);
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || with_api(&slot, source, |api| api.query(kind, object.as_deref(), payload, limit))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.read_done(generation, result, cx));
        })
        .detach();
    }

    /// The Reply pane as it is now: the reply of the last request, or that one is still awaited.
    fn show_reply(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.loading = self.awaiting_reply;
        self.loaded = !self.awaiting_reply;
        let (grid, error) = match &self.reply {
            Some(Ok(grid)) => (grid.clone(), None),
            Some(Err(message)) => (Grid::default(), Some(message.clone())),
            None => (Grid::default(), None),
        };
        self.error = error;
        self.apply(grid, false, None, cx);
    }

    /// Sends the request. Its reply is kept whatever the tab shows when it arrives, so that nothing invites sending it again.
    fn send(&mut self, source: Result<Source, String>, cx: &mut Context<Self>) {
        let Some(payload) = self.request.clone() else { return self.show_reply(cx) };
        self.request_number += 1;
        self.awaiting_reply = true;
        self.reply = None;
        self.show_reply(cx);
        let (number, released) = (self.request_number, self.released);
        let slot = Arc::clone(&self.session);
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || with_api(&slot, source, |api| api.query("nats.request", None, payload, 0))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if number != this.request_number || released != this.released {
                    return;
                }
                this.awaiting_reply = false;
                this.reply = Some(result.map(|reply| Grid::of(&reply.batch)).map_err(|error| error.to_string()));
                if this.pane == Pane::Reply {
                    this.show_reply(cx);
                }
            });
        })
        .detach();
    }

    fn read_done(&mut self, generation: u64, result: Result<Reply, crate::sql_account::catalog::ReadError>, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        self.loading = false;
        self.loaded = true;
        match result {
            Ok(reply) => {
                let grid = Grid::of(&reply.batch);
                if self.pane == Pane::Info {
                    self.config = stream_config(&grid);
                }
                // A page of keys with no key that has more says, as its total, the sequence the listing got to.
                self.keys_cursor = if self.pane == Pane::Keys && grid.rows.is_empty() && reply.truncated { reply.total } else { None };
                self.apply(grid, reply.truncated, reply.total.filter(|_| self.keys_cursor.is_none()), cx);
            }
            Err(error) => {
                self.error = Some(error.to_string());
                self.apply(Grid::default(), false, None, cx);
            }
        }
    }

    fn apply(&mut self, grid: Grid, truncated: bool, total: Option<u64>, cx: &mut Context<Self>) {
        let seqs: Vec<u64> = (0..grid.rows.len()).filter_map(|row| grid.number(row, "seq")).collect();
        // An empty page (a filter with nothing before or after) keeps the way back: the page it was asked from.
        self.first_seq = seqs.first().copied().or(self.after);
        self.last_seq = seqs.last().copied().or(self.before.map(|before| before.saturating_sub(1)));
        self.truncated = truncated;
        self.total = total;
        self.grid = Arc::new(grid);
        let empty = match (&self.error, self.pane) {
            (Some(_), _) => t!("nats.could_not_read"),
            (None, Pane::History) if self.history_key.is_none() => t!("nats.history_pick_a_key"),
            (None, _) => t!("nats.nothing_here"),
        };
        let grid = Arc::clone(&self.grid);
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.grid = grid;
            delegate.empty = empty.into_owned().into();
            table.clear_selection(cx);
            table.refresh(cx);
            cx.notify();
        });
        if self.held {
            self.selected = None;
            self.full_generation += 1;
        } else {
            self.select(None, cx);
        }
        cx.notify();
    }

    // ---- selection and detail --------------------------------------------------------------------------------------------

    fn select(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        self.selected = row.filter(|row| *row < self.grid.rows.len());
        self.held = false;
        // The table draws the selection it holds: a selection made here (a read that ends, the app) is put there too.
        let at = self.selected;
        self.table.update(cx, |table, cx| match at {
            Some(at) if table.selected_row() != Some(at) => table.set_selected_row(at, cx),
            None if table.selected_row().is_some() => table.clear_selection(cx),
            _ => {}
        });
        self.detail = self.selected.and_then(|row| detail_of(self.pane, &self.grid, row));
        self.editing = None;
        self.edited = false;
        self.full_generation += 1;
        let truncated = self.selected.is_some_and(|row| self.grid.text(row, "truncated") == Some("true"));
        // A cut value is not edited (saving it would write the cut text): it is read whole first, and then it can be.
        if let (Pane::Keys, Some(row), false) = (self.pane, self.selected, truncated) {
            self.set_editing(row);
        }
        let text = self.detail.as_ref().map(|detail| detail.value.clone()).unwrap_or_default();
        self.pending_detail = Some(text);
        if let (true, Some(row)) = (truncated, self.selected) {
            self.load_whole(row, cx);
        }
        cx.notify();
    }

    fn set_editing(&mut self, row: usize) {
        // A binary value is shown as base64: saving that text would replace the bytes with it.
        if self.grid.text(row, "operation") == Some("PUT") && !self.detail.as_ref().is_some_and(|detail| detail.binary) {
            if let (Some(key), Some(revision)) = (self.grid.text(row, "key"), self.grid.number(row, "revision")) {
                self.editing = Some((key.to_owned(), revision));
            }
        }
    }

    /// The query that reads row `row` whole: a message by its sequence, a key by its name.
    fn whole_query(&self, row: usize) -> Option<(&'static str, String, serde_json::Value)> {
        let object = self.target.name().to_owned();
        match self.pane {
            Pane::Messages => Some(("nats.messages", object, serde_json::json!({"start": "seq", "seq": self.grid.number(row, "seq")?, "full": true}))),
            Pane::Keys => Some(("nats.kv_keys", object, serde_json::json!({"filter": self.grid.text(row, "key")?, "full": true}))),
            _ => None,
        }
    }

    /// The selected row has more than the grid holds: it is read whole, off the UI thread, and the detail shows it when it arrives (if
    /// the selection has not moved on).
    fn load_whole(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some((kind, object, payload)) = self.whole_query(row) else { return };
        let (generation, pane) = (self.full_generation, self.pane);
        let source = self.source(cx);
        let slot = Arc::clone(&self.session);
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || with_api(&slot, source, |api| api.query(kind, Some(&object), payload, 1))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.full_generation || pane != this.pane {
                    return;
                }
                match result {
                    Ok(reply) => {
                        let whole = Grid::of(&reply.batch);
                        // The message of that sequence, the key at that revision: not whatever the read found in its place.
                        if !this.selected.is_some_and(|row| is_the_row(pane, &this.grid, row, &whole)) {
                            this.notice = Some((t!("nats.whole_value_gone").into_owned(), true));
                        } else if let Some(detail) = detail_of(pane, &whole, 0) {
                            this.pending_detail = Some(detail.value.clone());
                            this.detail = Some(detail);
                            if let (Pane::Keys, Some(row)) = (pane, this.selected) {
                                this.set_editing(row);
                            }
                        }
                    }
                    Err(error) => this.notice = Some((t!("nats.whole_value_failed", error = error.to_string()).into_owned(), true)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The selected row's key (the Keys and History panes).
    pub(in crate::app) fn selected_key(&self) -> Option<String> {
        let row = self.selected?;
        matches!(self.pane, Pane::Keys | Pane::History).then(|| self.grid.text(row, "key").map(str::to_owned))?
    }

    pub(in crate::app) fn selected_text(&self, column: &str) -> Option<String> {
        self.grid.text(self.selected?, column).map(str::to_owned)
    }

    pub(in crate::app) fn selected_number(&self, column: &str) -> Option<u64> {
        self.grid.number(self.selected?, column)
    }

    pub(in crate::app) fn config(&self) -> Option<serde_json::Value> {
        self.config.clone()
    }

    // ---- panes and pages -------------------------------------------------------------------------------------------------

    pub(in crate::app) fn set_pane(&mut self, pane: Pane, cx: &mut Context<Self>) {
        if self.pane != pane {
            self.pane = pane;
            self.config = None;
            self.held = false;
        }
        self.reload(cx);
    }

    /// The history of a key.
    pub(in crate::app) fn show_history(&mut self, key: String, cx: &mut Context<Self>) {
        self.history_key = Some(key);
        self.set_pane(Pane::History, cx);
    }

    /// Keys: the page after this one (the listing goes on after the last revision shown).
    fn next_keys(&mut self, cx: &mut Context<Self>) {
        let last = (0..self.grid.rows.len()).filter_map(|row| self.grid.number(row, "revision")).max().or(self.keys_cursor);
        // Only ever forward: a busy bucket stays `truncated`, and a page that gets no further is not asked for again.
        if let Some(last) = last.filter(|last| self.keys_after.is_none_or(|after| *last > after)) {
            self.keys_after = Some(last);
            let source = self.source(cx);
            self.read_with(source, cx);
        }
    }

    fn older(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(first) = self.first_seq {
            self.before = Some(first);
            self.after = None;
            // Older reads back from the newest: the dropdown says so.
            self.start = Start::Newest;
            self.start_select.update(cx, |select, cx| select.set_selected_index(Some(IndexPath::default().row(0)), window, cx));
            let source = self.source(cx);
            self.read_with(source, cx);
        }
    }

    fn newer(&mut self, cx: &mut Context<Self>) {
        if let Some(last) = self.last_seq {
            self.after = Some(last + 1);
            self.start_picked = false;
            self.before = None;
            let source = self.source(cx);
            self.read_with(source, cx);
        }
    }

    // ---- changes ---------------------------------------------------------------------------------------------------------

    /// Runs one change on the tab's session, says what happened, then reads the pane again.
    pub(in crate::app) fn mutate(&mut self, kind: &'static str, object: Option<String>, payload: serde_json::Value, done: String, cx: &mut Context<Self>) {
        let source = self.source(cx);
        let slot = Arc::clone(&self.session);
        let released = self.released;
        self.notice = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || with_api(&slot, source, |api| api.mutate(kind, object.as_deref(), payload))).await });
            let result = work.await;
            let changed = this.update(cx, |this, cx| {
                if released != this.released {
                    return None;
                }
                cx.notify();
                match result {
                    Ok(changed) => {
                        // Nothing stored by a publish: the stream already had a message with its `Nats-Msg-Id`. A change made
                        // with something left over says that instead.
                        let said = if kind == "publish" && changed.affected == 0 { t!("nats.publish_duplicate").into_owned() } else { done };
                        this.notice = Some((changed.partial.unwrap_or(said), false));
                        this.config = None;
                        this.held &= kind != "kv_put";
                        Some((this.root.clone(), this.connection.clone(), this.tab_id))
                    }
                    Err(error) => {
                        this.notice = Some((error.to_string(), true));
                        None
                    }
                }
            });
            let Ok(Some((root, connection, tab_id))) = changed else { return };
            // What the app does about it runs after the view's update: reading the tree again can find the connection's session
            // stale and release it, which updates this view.
            // A stream, bucket or store that came or went changes the tree.
            if matches!(kind, "stream_create" | "stream_delete" | "kv_create_bucket" | "kv_delete_bucket" | "object_create_store" | "object_delete_store") {
                let _ = root.update(cx, |root, cx| root.nats_reload_tree(&connection, cx));
            }
            if matches!(kind, "stream_delete" | "kv_delete_bucket" | "object_delete_store") {
                let _ = root.update(cx, |root, cx| root.close_tab_unremembered(tab_id, cx));
                return;
            }
            let _ = this.update(cx, |this, cx| {
                // Released meanwhile: the reopen reads.
                if released == this.released {
                    this.reload(cx);
                }
            });
        })
        .detach();
    }

    /// Runs a request (the Reply pane). It is the app's to call once the connection's rules allowed it: what was asked is kept, and
    /// so is the reply, which Refresh, a reconnect and a return to the pane show again without asking the server a second time.
    pub(in crate::app) fn request(&mut self, payload: serde_json::Value, cx: &mut Context<Self>) {
        self.request = Some(payload);
        self.reply = None;
        self.send_request = true;
        self.pane = Pane::Reply;
        self.reload(cx);
    }

    /// What the Reply pane asked last (Send again sends it once more, after the rules).
    pub(in crate::app) fn last_request(&self) -> Option<serde_json::Value> {
        self.request.clone()
    }

    /// The key being edited, the revision it was read at and the text in the detail's editor.
    pub(in crate::app) fn value_edit(&self, cx: &gpui::App) -> Option<(String, u64, String)> {
        let (key, revision) = self.editing.clone()?;
        Some((key, revision, self.detail_input.read(cx).value().to_string()))
    }

    /// Which server the connection leads to now: told when the tab opens and at each reconnect, before anything is read.
    pub(in crate::app) fn on_server(&mut self, server: String) {
        self.server = server;
    }

    /// Whether the value in the editor was read from another server than the one the connection leads to now: its revision says
    /// nothing there, so writing it could overwrite a value nobody has seen.
    pub(in crate::app) fn value_from_elsewhere(&self) -> bool {
        self.held && self.held_from != self.server
    }

    /// Asks the app to do what a button says. After this update: the app reads and updates the tab, which is being updated now.
    fn ask_app(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let (root, view) = (self.root.clone(), cx.entity());
        window.defer(cx, move |window, cx| {
            let _ = root.update(cx, |root, cx| root.nats_action(view, action, window, cx));
        });
    }

    /// Says something in the tab (a refusal, a result).
    pub(in crate::app) fn say(&mut self, text: String, failed: bool, cx: &mut Context<Self>) {
        self.notice = Some((text, failed));
        cx.notify();
    }

    /// Copies the object `name` of the store into the file at `path`.
    pub(in crate::app) fn download(&mut self, name: String, path: String, cx: &mut Context<Self>) {
        let source = self.source(cx);
        let slot = Arc::clone(&self.session);
        let store = self.target.name().to_owned();
        let released = self.released;
        self.notice = Some((t!("nats.downloading", object = name.as_str()).into_owned(), false));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let payload = serde_json::json!({"name": name, "destination": path});
            let work = cx.background_executor().spawn(async move { smol::unblock(move || with_api(&slot, source, |api| api.query("nats.object_get", Some(&store), payload, 0))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if released != this.released {
                    return;
                }
                this.notice = Some(match result {
                    Ok(_) => (t!("nats.downloaded", object = name.as_str(), path = path.as_str()).into_owned(), false),
                    Err(error) => (error.to_string(), true),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Writes the rows to `path`: JSON when it ends in `.json`, CSV otherwise. A row whose value was cut at 64 KiB is read whole first
    /// (off the UI thread, up to [`EXPORT_WHOLE_MAX`] rows, until the tab reads something else or the connection goes); one that could
    /// not be, or is over the limit, stays cut and the notice says so.
    pub(in crate::app) fn export_to(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        let json = path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
        let grid = Arc::clone(&self.grid);
        let value_column = if self.pane == Pane::Messages { "data" } else { "value" };
        let cut_rows: Vec<usize> = (0..grid.rows.len()).filter(|row| grid.text(*row, "truncated") == Some("true")).collect();
        let queries: Vec<(usize, &'static str, String, serde_json::Value)> =
            cut_rows.iter().take(EXPORT_WHOLE_MAX).filter_map(|row| self.whole_query(*row).map(|(kind, object, payload)| (*row, kind, object, payload))).collect();
        let (source, slot, pane) = (self.source(cx), Arc::clone(&self.session), self.pane);
        self.cancel_export();
        let cancel = Arc::clone(&self.export_cancel);
        let rows = grid.rows.len();
        let cut_total = cut_rows.len();
        cx.spawn(async move |this, cx| {
            let shown = path.display().to_string();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut grid = (*grid).clone();
                    let mut read_whole = 0usize;
                    if !queries.is_empty() {
                        let fetched = smol::unblock(move || {
                            with_api(&slot, source, |api| {
                                let mut found: Vec<(usize, Grid)> = Vec::new();
                                for (row, kind, object, payload) in queries {
                                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                                        break;
                                    }
                                    if let Ok(reply) = api.query(kind, Some(&object), payload, 1) {
                                        found.push((row, Grid::of(&reply.batch)));
                                    }
                                }
                                Ok(found)
                            })
                        })
                        .await;
                        if let (Ok(found), Some(value_at), Some(flag)) = (fetched, grid.index(value_column), grid.index("truncated")) {
                            for (row, whole) in found {
                                if is_the_row(pane, &grid, row, &whole) {
                                    if let Some(text) = whole.rows.first().and_then(|cells| whole.index(value_column).and_then(|at| cells.get(at))) {
                                        grid.rows[row][value_at] = text.clone();
                                        grid.rows[row][flag] = "false".into();
                                        read_whole += 1;
                                    }
                                }
                            }
                        }
                    }
                    let text = if json { grid_json(&grid) } else { grid_csv(&grid) };
                    std::fs::write(&path, text).map(|()| cut_total - read_whole)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match result {
                    Ok(0) => (t!("nats.exported", count = rows, path = shown.as_str()).into_owned(), false),
                    Ok(still_cut) => (format!("{} {}", t!("nats.exported", count = rows, path = shown.as_str()), t!("nats.export_cut", count = still_cut)), false),
                    Err(error) => (t!("nats.export_failed", error = error.to_string()).into_owned(), true),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Ends the whole-value reads of an export in progress.
    fn cancel_export(&mut self) {
        self.export_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        self.export_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    }

    /// The connection is closing: the session goes and what is still on its way from it is dropped. The rows stay as they were read.
    pub(in crate::app) fn connection_released(&mut self, cx: &mut Context<Self>) {
        self.cancel_export();
        release(&mut self.session);
        self.released += 1;
        self.awaiting_reply = false;
        self.disconnected = true;
        self.generation += 1;
        self.loading = false;
        self.notice = None;
        self.config = None;
        // A value being typed is not thrown away by a dropped connection or a wake.
        if self.edited && !self.held {
            self.held = true;
            self.held_from = self.server.clone();
        }
        if !self.held {
            self.select(None, cx);
        }
        self.error = Some(t!("nats.connection_closed").into_owned());
        cx.notify();
    }

    /// How many sessions the tab has let go of: a change asked for before the last one is not run.
    pub(in crate::app) fn released(&self) -> u64 {
        self.released
    }

    pub(in crate::app) fn connection_reopened(&mut self, source: Result<Source, String>, cx: &mut Context<Self>) {
        self.disconnected = false;
        // So is where the paging had got to.
        (self.before, self.after, self.keys_after) = (None, None, None);
        // The rows are the old session's (another server's, when the connection was edited): none stays to act on.
        if self.pane != Pane::Reply {
            self.error = None;
            self.apply(Grid::default(), false, None, cx);
        }
        self.read_with(source, cx);
    }

    /// Selects a row as a click does (the sweep has no pointer; a test selects without one too).
    #[cfg(test)]
    pub(in crate::app) fn select_for_sweep(&mut self, row: usize, cx: &mut Context<Self>) {
        self.select(Some(row), cx);
    }

    /// The row the table draws as selected.
    #[cfg(test)]
    pub(in crate::app) fn highlighted(&self, cx: &gpui::App) -> Option<usize> {
        self.table.read(cx).selected_row()
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> Snapshot {
        Snapshot {
            pane: self.pane,
            columns: self.grid.columns.iter().map(|column| column.name.clone()).collect(),
            rows: self.grid.rows.iter().map(|row| row.iter().map(|cell| cell.to_string()).collect()).collect(),
            truncated: self.truncated,
            error: self.error.clone(),
            notice: self.notice.clone(),
            selected: self.selected,
            detail: self.detail.clone(),
            loading: self.loading,
        }
    }
}

/// What the tests read of a tab.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) pane: Pane,
    pub(in crate::app) columns: Vec<String>,
    pub(in crate::app) rows: Vec<Vec<String>>,
    pub(in crate::app) truncated: bool,
    pub(in crate::app) error: Option<String>,
    pub(in crate::app) notice: Option<(String, bool)>,
    pub(in crate::app) selected: Option<usize>,
    pub(in crate::app) detail: Option<Detail>,
    pub(in crate::app) loading: bool,
}

/// The rows as CSV text (what the grid shows, with the whole text of each cell).
fn grid_csv(grid: &Grid) -> String {
    let quote = |text: &str| {
        if text.contains(['"', ',', '\n', '\r']) {
            format!("\"{}\"", text.replace('"', "\"\""))
        } else {
            text.to_owned()
        }
    };
    let mut out = grid.columns.iter().map(|column| quote(&column.name)).collect::<Vec<_>>().join(",");
    out.push('\n');
    for row in &grid.rows {
        out.push_str(&row.iter().map(|cell| quote(cell)).collect::<Vec<_>>().join(","));
        out.push('\n');
    }
    out
}

/// The rows as a JSON array of objects.
fn grid_json(grid: &Grid) -> String {
    let rows: Vec<serde_json::Value> = grid
        .rows
        .iter()
        .enumerate()
        .map(|(row, cells)| {
            let mut object = serde_json::Map::new();
            for (column, cell) in grid.columns.iter().zip(cells) {
                let null = grid.nulls[row][grid.index(&column.name).unwrap_or(0)];
                object.insert(
                    column.name.clone(),
                    if null {
                        serde_json::Value::Null
                    } else if column.number {
                        cell.parse::<i64>().map_or_else(|_| serde_json::json!(cell.to_string()), |number| serde_json::json!(number))
                    } else {
                        serde_json::json!(cell.to_string())
                    },
                );
            }
            serde_json::Value::Object(object)
        })
        .collect();
    serde_json::to_string_pretty(&rows).unwrap_or_default()
}

/// Whether `whole`, read for row `row` of the grid, is that row: the message of the sequence, the key at the revision. Anything else is
/// not shown in its place (the next message is not this one).
fn is_the_row(pane: Pane, grid: &Grid, row: usize, whole: &Grid) -> bool {
    match pane {
        Pane::Messages => whole.number(0, "seq").is_some() && whole.number(0, "seq") == grid.number(row, "seq"),
        Pane::Keys => whole.text(0, "key").is_some() && whole.text(0, "key") == grid.text(row, "key") && whole.number(0, "revision") == grid.number(row, "revision"),
        _ => false,
    }
}

/// The rows an export re-reads whole, at most (the others stay cut, and the notice says how many).
const EXPORT_WHOLE_MAX: usize = 500;

impl Drop for NatsView {
    /// Closing the tab lets go of its session (off the UI thread).
    fn drop(&mut self) {
        self.export_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        release(&mut self.session);
    }
}

impl Render for NatsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The detail's text is put into its editor here, where there is a window to do it with.
        if let Some(text) = self.pending_detail.take() {
            let editable = self.editing.is_some();
            self.detail_input.update(cx, |input, cx| {
                input.set_value(text, window, cx);
                input.set_disabled(!editable, cx);
            });
            self.edited = false;
        }
        let tab_id = self.tab_id;
        let target = self.target.clone();
        let title = match &target {
            Target::Stream(name) => t!("nats.title_stream", name = name.as_str()).into_owned(),
            Target::Bucket(name) => t!("nats.title_bucket", name = name.as_str()).into_owned(),
            Target::Store(name) => t!("nats.title_store", name = name.as_str()).into_owned(),
            Target::Server => t!("nats.title_server").into_owned(),
        };
        let rows = self.grid.rows.len();
        let subtitle = if self.loading && !self.loaded {
            t!("nats.reading").into_owned()
        } else {
            let total = self.total.map_or(String::new(), |total| t!("nats.of_total", total = total).into_owned());
            let more = if self.truncated { t!("nats.more_exist").into_owned() } else { String::new() };
            format!("{}{}{}", t!("nats.rows_n", count = rows), total, more)
        };
        let reply_pane: &[Pane] = if self.request.is_some() && matches!(target, Target::Server) { &[Pane::Reply] } else { &[] };
        let panes: Vec<AnyElement> = target
            .panes()
            .iter()
            .chain(reply_pane)
            .map(|pane| {
                let pane = *pane;
                Button::new(("nats-pane", pane as usize + tab_id as usize * 16))
                    .debug_selector(move || format!("nats-pane-{}", pane.kind()))
                    .label(pane.label())
                    .compact()
                    .when(self.pane == pane, |button| button.selected(true))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_pane(pane, cx)))
                    .into_any_element()
            })
            .collect();
        let controls = self.render_controls(cx);
        let actions = self.render_actions(cx);
        // Both, when there are both: what the last change said is not to be hidden by a read that failed after it.
        let notice = self.notice.clone().map(|(text, failed)| (text, if failed && self.error.is_none() { "nats-error" } else { "nats-notice" }, failed));
        let banners = self.error.clone().map(|error| (error, "nats-error", true)).into_iter().chain(notice);
        let detail = self.render_detail(cx);
        div()
            .id(("nats-view", tab_id))
            .debug_selector(|| "nats-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(
                div()
                    .h(px(44.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .bg(theme::chrome())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Icon::empty().path("icons/nats.svg").size(px(16.0)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().debug_selector(|| "nats-title".into()).truncate().text_size(px(13.0)).child(title))
                            .child(div().debug_selector(|| "nats-subtitle".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(subtitle)),
                    )
                    .children(panes),
            )
            .child(div().flex_shrink_0().px(px(12.0)).py(px(6.0)).flex().items_center().gap(px(6.0)).flex_wrap().border_b_1().border_color(theme::border()).children(controls).children(actions))
            .children(banners.map(|(text, selector, failed)| {
                div()
                    .debug_selector(move || selector.into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(4.0))
                    .text_size(px(11.5))
                    .text_color(if failed { theme::danger() } else { theme::text_muted() })
                    .child(text)
            }))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(div().debug_selector(|| "nats-table".into()).flex_1().min_w_0().h_full().child(DataTable::new(&self.table).stripe(true)))
                    .child(detail),
            )
    }
}

impl NatsView {
    /// The inputs of the pane: where a read starts and its filters, or a key filter.
    fn render_controls(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut controls: Vec<AnyElement> = Vec::new();
        match self.pane {
            Pane::Messages => {
                controls.push(div().debug_selector(|| "nats-start".into()).w(px(130.0)).child(Select::new(&self.start_select).small()).into_any_element());
                if self.start.takes_value() && (self.after.is_none() || self.start_picked) {
                    controls.push(div().debug_selector(|| "nats-start-value".into()).w(px(170.0)).child(Input::new(&self.start_value).small()).into_any_element());
                }
                controls.push(div().debug_selector(|| "nats-subject".into()).w(px(190.0)).child(Input::new(&self.subject).small()).into_any_element());
                controls.push(
                    Button::new(("nats-refresh", self.tab_id))
                        .debug_selector(|| "nats-refresh".into())
                        .label(t!("nats.refresh"))
                        .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                        .compact()
                        .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                        .into_any_element(),
                );
                controls.push(
                    Button::new(("nats-older", self.tab_id))
                        .debug_selector(|| "nats-older".into())
                        .label(t!("nats.older"))
                        .compact()
                        .disabled(self.first_seq.is_none_or(|first| first <= 1))
                        .on_click(cx.listener(|this, _, window, cx| this.older(window, cx)))
                        .into_any_element(),
                );
                controls.push(
                    Button::new(("nats-newer", self.tab_id))
                        .debug_selector(|| "nats-newer".into())
                        .label(t!("nats.newer"))
                        .compact()
                        .disabled(self.last_seq.is_none() || (!self.truncated && self.after.is_none() && self.before.is_none() && self.start == Start::Newest))
                        .on_click(cx.listener(|this, _, _, cx| this.newer(cx)))
                        .into_any_element(),
                );
            }
            Pane::Keys => {
                controls.push(div().debug_selector(|| "nats-key-filter".into()).w(px(220.0)).child(Input::new(&self.key_filter).small()).into_any_element());
                controls.push(
                    div().debug_selector(|| "nats-show-deleted".into()).child(Checkbox::new(("nats-show-deleted", self.tab_id))
                        .label(ts!("nats.show_deleted"))
                        .checked(self.show_deleted)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.show_deleted = *checked;
                            this.reload(cx);
                        }))).into_any_element(),
                );
                controls.push(
                    Button::new(("nats-refresh", self.tab_id))
                        .debug_selector(|| "nats-refresh".into())
                        .label(t!("nats.refresh"))
                        .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                        .compact()
                        .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                        .into_any_element(),
                );
                controls.push(
                    Button::new(("nats-next-keys", self.tab_id))
                        .debug_selector(|| "nats-next-keys".into())
                        .label(t!("nats.next_keys"))
                        .compact()
                        .disabled(!self.truncated)
                        .on_click(cx.listener(|this, _, _, cx| this.next_keys(cx)))
                        .into_any_element(),
                );
            }
            _ => controls.push(
                Button::new(("nats-refresh", self.tab_id))
                    .debug_selector(|| "nats-refresh".into())
                    .label(t!("nats.refresh"))
                    .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                    .compact()
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                    .into_any_element(),
            ),
        }
        controls
    }

    /// The buttons of what can be done in the pane (each asks the app, which owns the dialogs and the rules of the connection): the
    /// ones used all the time as buttons, the rest (and every destructive one) behind "More".
    fn render_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let tab_id = self.tab_id;
        let selected = self.selected.is_some();
        let (main, mut more) = self.action_items(selected);
        more.insert(0, ("nats-subscribe", t!("nats.subscribe").into_owned(), false, true, Action::Subscribe));
        let mut actions: Vec<AnyElement> = main
            .into_iter()
            .map(|(id, label, enabled, what)| {
                Button::new((id, tab_id))
                    .debug_selector(move || id.to_owned())
                    .label(label)
                    .compact()
                    .disabled(!enabled)
                    .on_click(cx.listener(move |this, _, window, cx| this.ask_app(what, window, cx)))
                    .into_any_element()
            })
            .collect();
        actions.push(
            Button::new(("nats-export", tab_id))
                .debug_selector(|| "nats-export".into())
                .label(t!("nats.export"))
                .compact()
                .disabled(self.grid.rows.is_empty())
                .on_click(cx.listener(|this, _, window, cx| this.ask_app(Action::Export, window, cx)))
                .into_any_element(),
        );
        let view = cx.entity().downgrade();
        actions.push(
            Button::new(("nats-more", tab_id))
                .debug_selector(|| "nats-more".into())
                .label(t!("nats.more"))
                .compact()
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu;
                    let mut destructive_started = false;
                    for (id, label, danger, enabled, what) in more.clone() {
                        if danger && !destructive_started {
                            destructive_started = true;
                            menu = menu.separator();
                        }
                        let view = view.clone();
                        let item = PopupMenuItem::element(move |_, _| {
                            let text = div().debug_selector(move || id.to_owned()).child(label.clone());
                            if danger {
                                text.text_color(theme::danger())
                            } else {
                                text
                            }
                        })
                        .disabled(!enabled)
                        .on_click(move |_, window, app| {
                            if let Some(view) = view.upgrade() {
                                view.update(app, |this, cx| this.ask_app(what, window, cx));
                            }
                        });
                        menu = menu.item(item);
                    }
                    menu
                })
                .into_any_element(),
        );
        actions
    }

    /// What the pane offers: `(selector, label, enabled, action)` for the buttons and `(selector, label, destructive, enabled, action)`
    /// for the menu, the destructive ones last.
    #[allow(clippy::type_complexity)]
    fn action_items(&self, selected: bool) -> (Vec<(&'static str, String, bool, Action)>, Vec<(&'static str, String, bool, bool, Action)>) {
        let (mut main, mut more) = (Vec::new(), Vec::new());
        let mut button = |id: &'static str, label: std::borrow::Cow<'static, str>, enabled: bool, what: Action| main.push((id, label.into_owned(), enabled, what));
        let mut menu = |id: &'static str, label: std::borrow::Cow<'static, str>, danger: bool, enabled: bool, what: Action| more.push((id, label.into_owned(), danger, enabled, what));
        match (&self.target, self.pane) {
            (Target::Stream(_), Pane::Messages) => {
                button("nats-publish", t!("nats.publish"), true, Action::Publish);
                menu("nats-delete-message", t!("nats.delete_message"), true, selected, Action::DeleteMessage);
                menu("nats-purge", t!("nats.purge"), true, true, Action::Purge);
            }
            (Target::Stream(_), Pane::Info) => {
                button("nats-edit-stream", t!("nats.edit_stream"), self.config.is_some(), Action::EditStream);
                menu("nats-purge", t!("nats.purge"), true, true, Action::Purge);
                menu("nats-delete-stream", t!("nats.delete_stream"), true, true, Action::DeleteStream);
            }
            (Target::Stream(_), Pane::Consumers) => {
                button("nats-new-consumer", t!("nats.new_consumer"), true, Action::NewConsumer);
                menu("nats-delete-consumer", t!("nats.delete_consumer"), true, selected, Action::DeleteConsumer);
            }
            (Target::Bucket(_), Pane::Keys) => {
                button("nats-put-key", t!("nats.put_key"), true, Action::PutKey);
                button("nats-key-history", t!("nats.key_history"), selected, Action::History);
                menu("nats-delete-key", t!("nats.delete_key"), true, selected, Action::DeleteKey);
                menu("nats-purge-key", t!("nats.purge_key"), true, selected, Action::PurgeKey);
                menu("nats-delete-bucket", t!("nats.delete_bucket"), true, true, Action::DeleteBucket);
            }
            (Target::Bucket(_), _) => menu("nats-delete-bucket", t!("nats.delete_bucket"), true, true, Action::DeleteBucket),
            (Target::Store(_), Pane::Objects) => {
                button("nats-upload", t!("nats.upload"), true, Action::Upload);
                button("nats-download", t!("nats.download"), selected, Action::Download);
                menu("nats-delete-object", t!("nats.delete_object"), true, selected, Action::DeleteObject);
                menu("nats-delete-store", t!("nats.delete_store"), true, true, Action::DeleteStore);
            }
            (Target::Store(_), _) => menu("nats-delete-store", t!("nats.delete_store"), true, true, Action::DeleteStore),
            (Target::Server, Pane::Reply) => {
                button("nats-request", t!("nats.request"), true, Action::Request);
                button("nats-send-again", t!("nats.send_again"), self.request.is_some(), Action::SendAgain);
                menu("nats-publish", t!("nats.publish"), false, true, Action::Publish);
                menu("nats-new-stream", t!("nats.new_stream"), false, true, Action::NewStream);
                menu("nats-new-bucket", t!("nats.new_bucket"), false, true, Action::NewBucket);
                menu("nats-new-store", t!("nats.new_store"), false, true, Action::NewStore);
            }
            (Target::Server, _) => {
                button("nats-publish", t!("nats.publish"), true, Action::Publish);
                button("nats-request", t!("nats.request"), true, Action::Request);
                menu("nats-new-stream", t!("nats.new_stream"), false, true, Action::NewStream);
                menu("nats-new-bucket", t!("nats.new_bucket"), false, true, Action::NewBucket);
                menu("nats-new-store", t!("nats.new_store"), false, true, Action::NewStore);
            }
            _ => {}
        }
        (main, more)
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let tab_id = self.tab_id;
        let body: AnyElement = match &self.detail {
            None => div().flex_1().flex().items_center().justify_center().text_color(theme::text_muted()).child(t!("nats.select_a_row")).into_any_element(),
            Some(detail) => {
                let facts: Vec<AnyElement> = detail
                    .facts
                    .iter()
                    .map(|(name, value)| {
                        div()
                            .flex()
                            .gap(px(8.0))
                            .child(div().w(px(84.0)).flex_shrink_0().text_color(theme::text_muted()).child(name.clone()))
                            .child(div().flex_1().min_w_0().child(value.clone()))
                            .into_any_element()
                    })
                    .collect();
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(div().debug_selector(|| "nats-detail-title".into()).text_size(px(13.0)).truncate().child(detail.title.clone()))
                    .child(div().flex().flex_col().gap(px(3.0)).text_size(px(11.5)).children(facts))
                    .children(detail.binary.then(|| div().debug_selector(|| "nats-value-binary".into()).text_size(px(11.5)).text_color(theme::warning()).child(t!("nats.value_base64"))))
                    .child(div().debug_selector(|| "nats-detail-value".into()).flex_1().min_h_0().child(Textarea::new(&self.detail_input).size_full()))
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                Button::new(("nats-copy-value", tab_id))
                                    .debug_selector(|| "nats-copy-value".into())
                                    .label(t!("nats.copy_value"))
                                    .compact()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(detail) = &this.detail {
                                            cx.write_to_clipboard(ClipboardItem::new_string(detail.value.clone()));
                                        }
                                    })),
                            )
                            .children(self.editing.is_some().then(|| {
                                Button::new(("nats-save-value", tab_id))
                                    .debug_selector(|| "nats-save-value".into())
                                    .label(t!("nats.save_value"))
                                    .primary()
                                    .compact()
                                    .disabled(!self.edited)
                                    .on_click(cx.listener(|this, _, window, cx| this.ask_app(Action::SaveValue, window, cx)))
                            })),
                    )
                    .into_any_element()
            }
        };
        div()
            .debug_selector(|| "nats-detail".into())
            .w(px(DETAIL_WIDTH))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .p(px(10.0))
            .border_l_1()
            .border_color(theme::border())
            .child(body)
            .into_any_element()
    }
}

/// What a button of the tab asks the app to do (the app owns the dialogs and the rules of the connection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Action {
    Publish,
    Request,
    SendAgain,
    Subscribe,
    Purge,
    DeleteMessage,
    EditStream,
    DeleteStream,
    NewStream,
    NewConsumer,
    DeleteConsumer,
    NewBucket,
    PutKey,
    History,
    DeleteKey,
    PurgeKey,
    SaveValue,
    DeleteBucket,
    NewStore,
    Upload,
    Download,
    DeleteObject,
    DeleteStore,
    Export,
}
