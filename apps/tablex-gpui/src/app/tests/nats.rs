// NATS: the real tabs (a stream, a Key-Value bucket, the live subscription), opened and driven by clicks, against a scripted server (a
// fake session that answers by query kind and logs every request it is given). The Redis scenario's window stands in for the app; its
// connection is made a NATS one. The live checks of the driver itself are in `dbengine-nats`'s `live.rs`.

use crate::app::nats::session::{test_batch, Changed, Injected, NatsApi, Reply};
use crate::app::nats::NatsTab;
use crate::settings::connection::PRODUCTION;
use crate::sql_account::catalog::ReadError;

type Request = (String, Option<String>, serde_json::Value);

#[derive(Default)]
struct NatsServer {
    /// What a read of a kind answers (the batch is rebuilt for each read).
    pages: std::collections::HashMap<String, Vec<Vec<String>>>,
    columns: std::collections::HashMap<String, Vec<(&'static str, char)>>,
    truncated: bool,
    /// The total a page says (a page of keys with no key says where its scan got to).
    total: Option<u64>,
    reads: Vec<Request>,
    changes: Vec<Request>,
    fail: Option<String>,
    /// A read or a poll waits, in flight, until this is cleared.
    held: bool,
    /// A subject the account may not subscribe to.
    refused_subject: Option<String>,
    /// The rows a change says it affected, when not one.
    affected: Option<u64>,
    /// What a change fails with.
    change_error: Option<ReadError>,
    /// What a change that was made has left to say.
    partial: Option<String>,
    opened: usize,
    closed: usize,
    /// Messages the next `nats.subscribe` poll delivers, as rows of the subscribe columns.
    inbox: Vec<Vec<String>>,
    subscribed: std::collections::BTreeSet<String>,
    /// What a read that asks for the whole value (`full`) answers, by kind (when there is one; else the page).
    whole: std::collections::HashMap<String, Vec<Vec<String>>>,
}

type State = std::sync::Arc<std::sync::Mutex<NatsServer>>;

struct Session(State);

const MESSAGE_COLUMNS: [(&str, char); 8] = [("seq", 'i'), ("subject", 's'), ("data", 's'), ("time", 't'), ("size", 'i'), ("truncated", 'b'), ("format", 's'), ("headers", 's')];
const KEY_COLUMNS: [(&str, char); 8] = [("key", 's'), ("value", 's'), ("revision", 'i'), ("created", 't'), ("operation", 's'), ("size", 'i'), ("truncated", 'b'), ("format", 's')];
const SUBSCRIBE_COLUMNS: [(&str, char); 11] = [("seq", 'i'), ("received", 't'), ("subject", 's'), ("pattern", 's'), ("reply", 's'), ("headers", 's'), ("size", 'i'), ("format", 's'), ("data", 's'), ("truncated", 'b'), ("dropped", 'i')];

fn message(seq: u64, subject: &str, format: &str, data: &str) -> Vec<String> {
    vec![seq.to_string(), subject.into(), data.into(), (1_700_000_000_000_000 + seq).to_string(), data.len().to_string(), "false".into(), format.into(), String::new()]
}

impl NatsApi for Session {
    fn query(&mut self, kind: &str, object: Option<&str>, payload: serde_json::Value, _limit: u64) -> Result<Reply, ReadError> {
        self.0.lock().unwrap().reads.push((kind.to_owned(), object.map(str::to_owned), payload.clone()));
        while self.0.lock().unwrap().held {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut state = self.0.lock().unwrap();
        if let Some(message) = &state.fail {
            return Err(ReadError::from_server(message.clone()));
        }
        if kind == "nats.subscribe" {
            let subject_of = |item: &serde_json::Value| item.as_str().or_else(|| item["subject"].as_str()).unwrap_or_default().to_owned();
            if let Some(refused) = state.refused_subject.clone().filter(|refused| payload["subscribe"].as_array().into_iter().flatten().any(|item| subject_of(item) == *refused)) {
                return Err(ReadError::Denied(format!("permissions violation: the server does not allow this account to subscribe to `{refused}`")));
            }
            for item in payload["subscribe"].as_array().into_iter().flatten() {
                state.subscribed.insert(item.as_str().map(str::to_owned).unwrap_or_else(|| item["subject"].as_str().unwrap_or_default().to_owned()));
            }
            for key in payload["unsubscribe"].as_array().into_iter().flatten().filter_map(|key| key.as_str()) {
                state.subscribed.remove(key);
            }
            let rows: Vec<Vec<String>> = std::mem::take(&mut state.inbox);
            drop(state);
            if rows.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            return Ok(Reply { batch: test_batch(&SUBSCRIBE_COLUMNS, &rows), truncated: false, total: None });
        }
        let wanted_whole = payload.get("full").and_then(serde_json::Value::as_bool) == Some(true);
        let rows = match state.whole.get(kind).filter(|_| wanted_whole) {
            Some(rows) => rows.clone(),
            None => state.pages.get(kind).cloned().unwrap_or_default(),
        };
        let columns = state.columns.get(kind).cloned().unwrap_or_else(|| MESSAGE_COLUMNS.to_vec());
        Ok(Reply { batch: test_batch(&columns, &rows), truncated: state.truncated, total: state.total })
    }

    fn mutate(&mut self, kind: &str, object: Option<&str>, payload: serde_json::Value) -> Result<Changed, ReadError> {
        let mut state = self.0.lock().unwrap();
        state.changes.push((kind.to_owned(), object.map(str::to_owned), payload));
        match (&state.change_error, &state.fail) {
            (Some(error), _) => Err(error.clone()),
            (None, Some(message)) => Err(ReadError::from_server(message.clone())),
            (None, None) => Ok(Changed { affected: state.affected.unwrap_or(1), partial: state.partial.clone() }),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
}

/// A message of a poll, as a row of the subscribe columns.
fn sub_row(seq: u64, subject: &str, data: &str) -> Vec<String> {
    vec![seq.to_string(), (1_700_000_000_000_000 + seq).to_string(), subject.into(), "orders.*".into(), String::new(), String::new(), data.len().to_string(), "text".into(), data.into(), "false".into(), "0".into()]
}

fn nats_server() -> State {
    let mut server = NatsServer::default();
    server.pages.insert(
        "nats.messages".into(),
        vec![message(7, "orders.new", "json", r#"{"id":7,"items":[1,2]}"#), message(8, "orders.paid", "text", "plain\nbody"), message(9, "orders.new", "text", "third")],
    );
    server.pages.insert(
        "nats.kv_keys".into(),
        vec![
            vec!["app.name".into(), "tablex".into(), "4".into(), "1700000000000000".into(), "PUT".into(), "6".into(), "false".into(), "text".into()],
            vec!["app.theme".into(), "dark".into(), "9".into(), "1700000000000001".into(), "PUT".into(), "4".into(), "false".into(), "text".into()],
        ],
    );
    server.columns.insert("nats.kv_keys".into(), KEY_COLUMNS.to_vec());
    server.columns.insert("nats.kv_history".into(), KEY_COLUMNS.to_vec());
    std::sync::Arc::new(std::sync::Mutex::new(server))
}

struct NatsRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    server: State,
}

const NC: &str = crate::ui_fixture::REDIS_ID;

fn nats_rig(cx: &mut TestAppContext) -> NatsRig<'_> {
    cx.dispatcher.allow_parking();
    let (app, visual) = redis_scenario_app(cx);
    let server = nats_server();
    let wired = server.clone();
    app.update(visual, |this, _| {
        // The scenario's connection stands for a NATS server.
        for saved in this.saved_connections.iter_mut().filter(|saved| saved.matches_id(NC)) {
            saved.kind = ConnectionKind::Nats;
        }
        this.nats_injected = Some(std::sync::Arc::new(move || -> Box<dyn NatsApi> {
            wired.lock().unwrap().opened += 1;
            Box::new(Session(wired.clone()))
        }) as std::sync::Arc<Injected>);
    });
    NatsRig { app, visual, server }
}

impl NatsRig<'_> {
    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    fn type_into(&mut self, selector: &'static str, text: &str) {
        oa_type(self.visual, selector, text);
    }

    fn open(&mut self, target: crate::app::nats::Target) {
        self.visual.update(|window, cx| self.app.update(cx, |this, cx| this.open_nats(NC, target, window, cx)));
        settle(self.visual);
    }

    fn view(&self) -> gpui::Entity<crate::app::nats::NatsView> {
        self.app.read_with(self.visual, |this, _| {
            let tab = this.workspace.active_tab().unwrap().id;
            match this.nats_tabs.get(&tab) {
                Some(NatsTab::Browse(view)) => view.clone(),
                _ => panic!("the active tab is a NATS browser"),
            }
        })
    }

    fn subscribe_view(&self) -> gpui::Entity<crate::app::nats::SubscribeView> {
        self.app.read_with(self.visual, |this, _| {
            let tab = this.workspace.active_tab().unwrap().id;
            match this.nats_tabs.get(&tab) {
                Some(NatsTab::Subscribe(view)) => view.clone(),
                _ => panic!("the active tab is the NATS subscriber"),
            }
        })
    }

    fn snapshot(&self) -> crate::app::nats::Snapshot {
        self.view().read_with(self.visual, |view, _| view.snapshot())
    }

    fn wait_rows(&mut self, count: usize) {
        let view = self.view();
        wait_until(self.visual, "the rows to be listed", |visual| view.read_with(visual, |view, _| view.snapshot().rows.len() == count && !view.snapshot().loading));
        settle(self.visual);
    }

    fn reads(&self, kind: &str) -> Vec<Request> {
        self.server.lock().unwrap().reads.iter().filter(|read| read.0 == kind).cloned().collect()
    }

    /// Opens the "More" menu and clicks the item (every destructive action, and the rarely used ones, are in it).
    fn more(&mut self, item: &'static str) {
        self.click("nats-more");
        settle(self.visual);
        self.click(item);
    }

    fn highlighted(&self) -> Option<usize> {
        let view = self.view();
        view.read_with(self.visual, |view, cx| view.highlighted(cx))
    }

    fn dialog_open(&mut self, selector: &'static str) -> bool {
        self.visual.debug_bounds(selector).is_some()
    }

    /// Keeps the next read or poll of `server` in flight, and waits until one of `kind` is.
    fn hold(&mut self, server: &State, kind: &str, start: impl FnOnce(&mut Self)) {
        server.lock().unwrap().held = true;
        let before = server_reads(server, kind);
        start(self);
        wait_until(self.visual, "a read to be in flight", |_| server_reads(server, kind) > before);
    }

    fn disconnect(&mut self) {
        self.app.update(self.visual, |this, cx| this.disconnect_connection(NC, cx));
        settle(self.visual);
    }

    /// The connection is open again, on `server` (another one, when it was edited meanwhile).
    fn reconnect(&mut self, server: &State) {
        let wired = server.clone();
        self.app.update(self.visual, |this, cx| {
            this.nats_injected = Some(std::sync::Arc::new(move || -> Box<dyn NatsApi> {
                wired.lock().unwrap().opened += 1;
                Box::new(Session(wired.clone()))
            }) as std::sync::Arc<Injected>);
            let attempt = this.sessions.begin_connect(NC).expect("disconnected");
            this.sessions.finish_connect(NC, attempt, Ok(()));
            this.nats_connection_reopened(NC, cx);
        });
        self.server = server.clone();
        settle(self.visual);
    }

    fn publish(&mut self, subject: &str) {
        self.click("nats-publish");
        self.type_into("redis-field-0", subject);
        self.click("redis-form-ok");
        settle(self.visual);
    }
}

/// A server of one message, to tell it from the first.
fn other_server() -> State {
    let server = nats_server();
    server.lock().unwrap().pages.insert("nats.messages".into(), vec![message(1, "other.subject", "text", "from the other server")]);
    server
}

#[gpui::test]
fn a_stream_tab_reads_the_newest_page_and_shows_the_selected_message_pretty_printed(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    for selector in ["nats-view", "nats-title", "nats-subtitle", "nats-table", "nats-start", "nats-subject", "nats-refresh", "nats-older", "nats-newer", "nats-publish", "nats-more", "nats-export", "nats-detail", "nats-cell-0-1"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.pane, crate::app::nats::Pane::Messages);
    // The payload is in the grid (cut at 64 KiB by the driver), with its size, next to the subject and the time.
    assert_eq!(snapshot.columns, ["seq", "subject", "data", "time", "size", "truncated", "format", "headers"]);
    assert_eq!(snapshot.rows[1][2], "plain\nbody");
    assert_eq!((snapshot.rows[1][0].as_str(), snapshot.rows[1][1].as_str()), ("8", "orders.paid"));
    // The first read asks for the newest messages of the stream.
    assert_eq!(rig.reads("nats.messages"), [("nats.messages".to_owned(), Some("orders".to_owned()), serde_json::json!({"start": "last"}))]);
    assert!(!snapshot.truncated, "this page is the whole stream");
    // Asking again activates the same tab.
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::Nats).count()), 1);
    // A click on a row selects it; the detail pretty-prints JSON, and text stays as it is.
    rig.click("nats-cell-0-1");
    assert_eq!(rig.highlighted(), Some(0), "the table draws the selected row");
    let detail = rig.snapshot().detail.expect("a row is selected");
    assert_eq!((rig.snapshot().selected, detail.title.as_str(), detail.json), (Some(0), "#7 \u{00B7} orders.new", true));
    assert!(detail.value.contains("\n  \"items\": [\n    1,"), "{}", detail.value);
    rig.click("nats-cell-1-1");
    assert_eq!(rig.highlighted(), Some(1));
    let detail = rig.snapshot().detail.unwrap();
    assert_eq!((detail.json, detail.value.as_str()), (false, "plain\nbody"));
    // A selection made by the app (not a click) is drawn too.
    let view = rig.view();
    rig.visual.update(|_, cx| view.update(cx, |view, cx| view.select_for_sweep(2, cx)));
    assert_eq!(rig.highlighted(), Some(2));
    assert!(rig.visual.debug_bounds("nats-detail-value").is_some());
    rig.click("nats-copy-value");
    assert_eq!(rig.visual.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("third"));
}

#[gpui::test]
fn where_a_read_starts_is_a_dropdown_and_the_filter_and_paging_change_what_is_asked(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    // Open the dropdown and dismiss it with Escape: nothing changes.
    rig.click("nats-start");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    rig.click("nats-refresh");
    rig.wait_rows(3);
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "last"}));
    // One down is Oldest; Refresh asks from the first message.
    rig.click("nats-start");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    rig.click("nats-refresh");
    rig.wait_rows(3);
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "first"}));
    // Reopened it still holds Oldest; two more down is From time, which wants a value (a bad one is said, not sent).
    rig.click("nats-start");
    rig.visual.simulate_keystrokes("down down enter");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("nats-start-value").is_some(), "a start with a value shows its input");
    let before = rig.reads("nats.messages").len();
    rig.type_into("nats-start-value", "yesterday");
    rig.click("nats-refresh");
    assert_eq!(rig.reads("nats.messages").len(), before, "nothing is sent for a time that is not one");
    assert!(rig.snapshot().error.is_some_and(|text| text.contains("time")));
    rig.type_into("nats-start-value", "1700000000000");
    rig.type_into("nats-subject", "orders.*");
    rig.click("nats-refresh");
    rig.wait_rows(3);
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "time", "time": "2023-11-14T22:13:20.000Z", "subject": "orders.*"}));
    // A server that says there are more messages than the page holds says so in the tab.
    rig.server.lock().unwrap().truncated = true;
    rig.click("nats-refresh");
    rig.wait_rows(3);
    assert!(rig.snapshot().truncated);
    // Back to the newest: Older asks for the messages before the first one shown.
    rig.click("nats-start");
    rig.visual.simulate_keystrokes("up up up enter");
    settle(rig.visual);
    rig.click("nats-refresh");
    rig.wait_rows(3);
    rig.click("nats-older");
    rig.wait_rows(3);
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "last", "before_seq": 7, "subject": "orders.*"}));
}

#[gpui::test]
fn a_failed_read_says_why_and_a_destructive_change_asks_first_and_a_production_one_names_the_connection(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.server.lock().unwrap().fail = Some("stream not found (JetStream error 10059, status 404)".into());
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    let view = rig.view();
    wait_until(rig.visual, "the failure", |visual| view.read_with(visual, |view, _| view.snapshot().error.is_some()));
    settle(rig.visual);
    assert!(rig.snapshot().error.is_some_and(|text| text.contains("10059")));
    assert!(rig.visual.debug_bounds("nats-error").is_some());
    rig.server.lock().unwrap().fail = None;
    rig.click("nats-refresh");
    rig.wait_rows(3);
    assert!(rig.snapshot().error.is_none());
    // Delete Message is in the More menu, off with no row selected, then asks and does nothing until it is confirmed.
    rig.more("nats-delete-message");
    assert!(!rig.dialog_open("redis-confirm"), "no row: no dialog");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    rig.click("nats-cell-1-1");
    rig.more("nats-delete-message");
    assert!(rig.dialog_open("redis-confirm"));
    rig.click("redis-form-cancel");
    assert!(rig.server.lock().unwrap().changes.is_empty(), "Cancel changes nothing");
    rig.more("nats-delete-message");
    rig.click("redis-form-ok");
    let server = rig.server.clone();
    wait_until(rig.visual, "the change to reach the server", |_| !server.lock().unwrap().changes.is_empty());
    assert_eq!(rig.server.lock().unwrap().changes[0], ("stream_delete_message".to_owned(), Some("orders".to_owned()), serde_json::json!({"seq": 8})));
    // The page is read again after a change.
    wait_until(rig.visual, "the list to be read again", |_| server.lock().unwrap().reads.len() >= 3);
    // A Production connection puts its name in the question.
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    rig.wait_rows(3);
    rig.click("nats-cell-0-1");
    rig.more("nats-delete-message");
    assert!(rig.dialog_open("redis-confirm"));
    let text = rig.app.read_with(rig.visual, |this, _| this.connection_subject(NC, &this.effective_for(NC)));
    assert!(text.contains("Production"), "{text}");
    rig.click("redis-form-cancel");
}

#[gpui::test]
fn a_read_only_connection_refuses_a_change_and_says_so(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    rig.more("nats-purge");
    rig.click("redis-form-ok");
    settle(rig.visual);
    rig.click("nats-cell-0-1");
    rig.more("nats-delete-message");
    assert!(!rig.dialog_open("redis-confirm"), "a read-only connection does not ask");
    assert!(rig.snapshot().notice.is_some_and(|(text, failed)| failed && text.contains("read-only")));
    assert!(rig.server.lock().unwrap().changes.is_empty());
}

#[gpui::test]
fn a_bucket_lists_its_keys_and_a_selected_value_is_edited_and_saved_at_the_revision_it_was_read(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Bucket("cfg".into()));
    rig.wait_rows(2);
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.pane, snapshot.columns[0].as_str(), snapshot.rows[0][0].as_str()), (crate::app::nats::Pane::Keys, "key", "app.name"));
    assert_eq!(rig.reads("nats.kv_keys")[0].1.as_deref(), Some("cfg"));
    for selector in ["nats-put-key", "nats-key-history", "nats-more", "nats-next-keys", "nats-show-deleted"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    rig.click("nats-cell-1-0");
    assert!(rig.visual.debug_bounds("nats-save-value").is_some(), "a live value can be edited");
    // Nothing was typed: Save writes nothing. Typed and typed back, the same.
    rig.click("nats-save-value");
    settle(rig.visual);
    rig.type_into("nats-detail-value", "darker");
    rig.type_into("nats-detail-value", "dark");
    rig.click("nats-save-value");
    settle(rig.visual);
    assert!(rig.server.lock().unwrap().changes.is_empty(), "an unchanged value is not written");
    rig.type_into("nats-detail-value", "light");
    rig.click("nats-save-value");
    let server = rig.server.clone();
    wait_until(rig.visual, "the value to be written", |_| !server.lock().unwrap().changes.is_empty());
    assert_eq!(rig.server.lock().unwrap().changes[0], ("kv_put".to_owned(), Some("cfg".to_owned()), serde_json::json!({"key": "app.theme", "data": "light", "revision": 9})));
    // The history of a key is its own pane.
    rig.click("nats-cell-0-0");
    rig.click("nats-key-history");
    let view = rig.view();
    wait_until(rig.visual, "the history", |visual| view.read_with(visual, |view, _| view.snapshot().pane == crate::app::nats::Pane::History && !view.snapshot().loading));
    assert_eq!(rig.reads("nats.kv_history")[0].2, serde_json::json!({"key": "app.name"}));
}

#[gpui::test]
fn the_subscription_tab_streams_messages_pauses_filters_clears_and_ends_its_session_with_the_tab(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_nats_subscribe(NC, window, cx)));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("nats-subscribe-view").is_some() && rig.visual.debug_bounds("nats-sub-empty").is_some());
    rig.type_into("nats-sub-subject-input", "orders.*");
    rig.click("nats-sub-subscribe");
    let server = rig.server.clone();
    wait_until(rig.visual, "the subscription to reach the server", |_| server.lock().unwrap().subscribed.contains("orders.*"));
    rig.server.lock().unwrap().inbox.extend([sub_row(1, "orders.new", "first"), sub_row(2, "orders.paid", "second")]);
    let view = rig.subscribe_view();
    wait_until(rig.visual, "the messages", |visual| view.read_with(visual, |view, _| view.snapshot().shown.len() == 2));
    settle(rig.visual);
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().shown.iter().map(|row| row.1.clone()).collect::<Vec<_>>()), ["orders.new", "orders.paid"]);
    assert!(rig.visual.debug_bounds("nats-sub-row-0").is_some());
    let first = view.read_with(rig.visual, |view, _| view.snapshot());
    assert_eq!((first.subscriptions, first.paused, first.dropped, first.error), (vec!["orders.*".to_owned()], false, 0, None));
    // Paused: new messages are held back and counted, not shown.
    rig.click("nats-sub-pause");
    rig.server.lock().unwrap().inbox.push(sub_row(3, "orders.new", "third"));
    wait_until(rig.visual, "the held message", |visual| view.read_with(visual, |view, _| view.snapshot().held_back == 1));
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().shown.len()), 2);
    assert!(rig.visual.debug_bounds("nats-sub-held").is_some());
    assert!(view.read_with(rig.visual, |view, _| view.snapshot().paused));
    rig.click("nats-sub-pause");
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().shown.len()), 3);
    // The filter keeps the matching rows; Clear empties the list.
    rig.type_into("nats-sub-filter", "paid");
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().shown.len()), 1);
    rig.click("nats-sub-clear");
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().held), 0);
    // Removing the subscription tells the server; closing the tab lets go of the session.
    rig.click("nats-sub-remove-0");
    wait_until(rig.visual, "the unsubscribe", |_| server.lock().unwrap().subscribed.is_empty());
    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    rig.visual.update(|_, cx| rig.app.update(cx, |this, cx| this.close_tab_unremembered(tab, cx)));
    drop(view);
    settle(rig.visual);
    let closer = rig.server.clone();
    wait_until(rig.visual, "the session to be let go", |_| closer.lock().unwrap().closed >= 1);
}

#[gpui::test]
fn the_palette_and_the_connection_menu_open_the_subscriber_and_the_server_tab(cx: &mut TestAppContext) {
    let rig = nats_rig(cx);
    rig.app.update(rig.visual, |this, _| this.navigator.select(NavigatorNodeId::Connection { connection: NC.into() }));
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| crate::app::command_palette::StaticAction::NatsSubscribe.run(this, window, cx)));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("nats-subscribe-view").is_some());
    oa_menu_on(&rig.app, rig.visual, &NavigatorNodeId::Connection { connection: NC.into() }, "connection-menu-nats-server");
    assert!(rig.visual.debug_bounds("nats-view").is_some());
    // A connection that is not NATS says so.
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_nats_subscribe("no-such-connection", window, cx)));
    assert!(rig.app.read_with(rig.visual, |this, _| this.sidebar.notice.clone()).is_some_and(|text| text.contains("NATS")));
}

#[gpui::test]
fn the_publish_dialog_sends_a_message_with_its_headers_and_reply_subject_and_refuses_what_is_not_a_subject(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    rig.click("nats-publish");
    assert!(rig.dialog_open("redis-form"));
    // Nothing typed: the dialog says what is missing and stays.
    rig.click("redis-form-ok");
    assert!(rig.dialog_open("redis-form"), "no subject: the dialog stays");
    assert!(rig.server.lock().unwrap().changes.is_empty());
    rig.type_into("redis-field-0", "orders.created");
    rig.type_into("redis-field-1", "Content-Type: application/json");
    rig.type_into("redis-field-2", r#"{"id": 9}"#);
    rig.type_into("redis-field-3", "inbox.reply");
    rig.click("redis-form-ok");
    let server = rig.server.clone();
    wait_until(rig.visual, "the publish to reach the server", |_| !server.lock().unwrap().changes.is_empty());
    assert_eq!(
        rig.server.lock().unwrap().changes[0],
        (
            "publish".to_owned(),
            None,
            serde_json::json!({"subject": "orders.created", "data": r#"{"id": 9}"#, "jetstream": false, "headers": {"Content-Type": "application/json"}, "reply": "inbox.reply"})
        )
    );
    assert!(!rig.dialog_open("redis-form"), "the dialog closed");
    // A header with no colon is refused with the line named.
    rig.click("nats-publish");
    rig.type_into("redis-field-0", "orders.created");
    rig.type_into("redis-field-1", "not a header");
    rig.click("redis-form-ok");
    assert!(rig.dialog_open("redis-form"), "a bad header keeps the dialog open");
    assert_eq!(rig.server.lock().unwrap().changes.len(), 1);
    // A rollup header purges the stream's messages: that is Purge, not a publish (nor is a scheduled one).
    rig.type_into("redis-field-1", "Nats-Schedule-Rollup: sub");
    rig.click("redis-form-ok");
    assert!(rig.dialog_open("redis-form"), "a schedule rollup header keeps the dialog open");
    rig.type_into("redis-field-1", "Nats-Rollup: all");
    rig.click("redis-form-ok");
    assert!(rig.dialog_open("redis-form"), "a rollup header keeps the dialog open");
    assert_eq!(rig.server.lock().unwrap().changes.len(), 1);
}

fn reply_server(rig: &NatsRig<'_>) {
    let mut server = rig.server.lock().unwrap();
    server.columns.insert("nats.request".into(), vec![("subject", 's'), ("headers", 's'), ("size", 'i'), ("format", 's'), ("data", 's'), ("elapsed_ms", 'i')]);
    server.pages.insert("nats.request".into(), vec![vec!["_INBOX.x".into(), String::new(), "13".into(), "json".into(), r#"{"pong":true}"#.into(), "4".into()]]);
}

fn ask(rig: &mut NatsRig<'_>, subject: &str) {
    rig.click("nats-request");
    assert!(rig.dialog_open("redis-form"));
    rig.type_into("redis-field-0", subject);
    rig.type_into("redis-field-2", "ping");
    rig.click("redis-form-ok");
}

#[gpui::test]
fn a_request_shows_the_reply_in_its_own_pane_and_only_send_again_asks_the_server_again(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    reply_server(&rig);
    rig.open(crate::app::nats::Target::Server);
    let view = rig.view();
    wait_until(rig.visual, "the server tab", |visual| view.read_with(visual, |view, _| !view.snapshot().loading));
    ask(&mut rig, "svc.ping");
    wait_until(rig.visual, "the reply", |visual| view.read_with(visual, |view, _| view.snapshot().pane == crate::app::nats::Pane::Reply && view.snapshot().rows.len() == 1));
    settle(rig.visual);
    let asked = rig.reads("nats.request");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].2, serde_json::json!({"subject": "svc.ping", "data": "ping", "timeout_ms": 5000}));
    assert_eq!(rig.snapshot().rows[0][4], r#"{"pong":true}"#);
    rig.click("nats-cell-0-0");
    assert!(rig.snapshot().detail.is_some_and(|detail| detail.json && detail.value.contains("\"pong\": true")));
    // Refresh, another pane and back, and a lost and reopened connection show the reply that there is: nothing is sent again.
    rig.click("nats-refresh");
    settle(rig.visual);
    rig.click("nats-pane-nats.info");
    settle(rig.visual);
    rig.click("nats-pane-nats.request");
    settle(rig.visual);
    assert_eq!(rig.snapshot().rows.len(), 1, "the reply is still there");
    rig.app.update(rig.visual, |this, cx| {
        this.nats_connection_released(NC, cx);
        this.nats_connection_reopened(NC, cx);
    });
    settle(rig.visual);
    assert_eq!(server_reads(&rig.server, "nats.request"), 1, "a refresh, a pane switch and a reconnect never send a request");
    // Send again is the one way: it asks the server once more.
    rig.click("nats-send-again");
    wait_until(rig.visual, "the request again", |_| server_reads(&rig.server, "nats.request") == 2);
    assert_eq!(rig.reads("nats.request")[1].2, rig.reads("nats.request")[0].2, "the same request");
}

#[gpui::test]
fn a_request_is_a_change_a_read_only_connection_refuses_it_and_a_production_one_asks(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    reply_server(&rig);
    rig.open(crate::app::nats::Target::Server);
    let view = rig.view();
    wait_until(rig.visual, "the server tab", |visual| view.read_with(visual, |view, _| !view.snapshot().loading));
    // Read-only: refused, said in the tab, nothing sent.
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    ask(&mut rig, "svc.stop");
    settle(rig.visual);
    assert!(rig.snapshot().notice.is_some_and(|(text, failed)| failed && text.contains("read-only")));
    assert_eq!(server_reads(&rig.server, "nats.request"), 0);
    // Production that is not read-only asks, naming the connection; Cancel sends nothing, OK sends.
    publish_types(&rig.app, rig.visual, false);
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    ask(&mut rig, "svc.stop");
    settle(rig.visual);
    assert!(rig.dialog_open("redis-confirm"), "a Production connection asks before a request");
    rig.click("redis-form-cancel");
    settle(rig.visual);
    assert_eq!(server_reads(&rig.server, "nats.request"), 0);
    ask(&mut rig, "svc.stop");
    settle(rig.visual);
    rig.click("redis-form-ok");
    wait_until(rig.visual, "the request", |_| server_reads(&rig.server, "nats.request") == 1);
    // Send again asks again (it is a request too).
    rig.click("nats-send-again");
    settle(rig.visual);
    assert!(rig.dialog_open("redis-confirm"), "Send again goes through the same rules");
    rig.click("redis-form-cancel");
}

#[gpui::test]
fn the_servers_own_subjects_are_refused_by_publish_and_request_with_the_reason(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Server);
    let view = rig.view();
    wait_until(rig.visual, "the server tab", |visual| view.read_with(visual, |view, _| !view.snapshot().loading));
    for (button, subject) in [("nats-publish", "$JS.API.STREAM.DELETE.orders"), ("nats-request", "$KV.cfg.k"), ("nats-publish", "$SYS.REQ.SERVER.PING")] {
        rig.click(button);
        rig.type_into("redis-field-0", subject);
        rig.type_into("redis-field-2", "x");
        rig.click("redis-form-ok");
        settle(rig.visual);
        assert!(rig.dialog_open("redis-form"), "{subject}: the dialog stays");
        rig.click("redis-form-cancel");
        settle(rig.visual);
    }
    assert!(rig.server.lock().unwrap().changes.is_empty());
    assert_eq!(server_reads(&rig.server, "nats.request"), 0);
    // A reply subject is a subject too.
    rig.click("nats-publish");
    rig.type_into("redis-field-0", "a.b");
    rig.type_into("redis-field-3", "$JS.ACK.x");
    rig.click("redis-form-ok");
    settle(rig.visual);
    assert!(rig.dialog_open("redis-form"));
    assert!(rig.server.lock().unwrap().changes.is_empty());
}

#[gpui::test]
fn editing_a_stream_says_that_lowering_a_limit_can_discard_messages_and_asks_first(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.server.lock().unwrap().columns.insert("nats.stream_info".into(), vec![("section", 's'), ("name", 's'), ("value", 's')]);
    rig.server.lock().unwrap().pages.insert("nats.stream_info".into(), vec![vec!["json".into(), "config".into(), r#"{"name":"orders","max_msgs":1000}"#.into()]]);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    rig.click("nats-pane-nats.stream_info");
    let view = rig.view();
    wait_until(rig.visual, "the info", |visual| view.read_with(visual, |view, _| view.snapshot().pane == crate::app::nats::Pane::Info && !view.snapshot().loading));
    settle(rig.visual);
    rig.click("nats-edit-stream");
    assert!(rig.dialog_open("redis-form"));
    rig.click("redis-form-ok");
    settle(rig.visual);
    assert!(rig.dialog_open("redis-confirm"), "saving a stream's limits asks, whatever the connection is");
    assert!(rig.server.lock().unwrap().changes.is_empty());
    rig.click("redis-form-cancel");
    settle(rig.visual);
    assert!(rig.server.lock().unwrap().changes.is_empty(), "Cancel changes nothing");
    rig.click("nats-edit-stream");
    rig.click("redis-form-ok");
    settle(rig.visual);
    rig.click("redis-form-ok");
    let server = rig.server.clone();
    wait_until(rig.visual, "the change", |_| !server.lock().unwrap().changes.is_empty());
    assert_eq!(rig.server.lock().unwrap().changes[0].0, "stream_update");
}

#[gpui::test]
fn joining_a_queue_group_is_a_change_read_only_refuses_it_and_production_asks(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_nats_subscribe(NC, window, cx)));
    settle(rig.visual);
    let server = rig.server.clone();
    // A plain subscription is a read: no questions, even on Production.
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    rig.type_into("nats-sub-subject-input", "orders.*");
    rig.click("nats-sub-subscribe");
    wait_until(rig.visual, "the plain subscription", |_| server.lock().unwrap().subscribed.contains("orders.*"));
    // A queue group on a read-only connection is refused, in the tab, and the subscription already running goes on.
    rig.type_into("nats-sub-subject-input", "jobs.>");
    rig.type_into("nats-sub-queue-input", "workers");
    rig.click("nats-sub-subscribe");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("nats-sub-refused").is_some(), "the refusal is said");
    assert!(!server.lock().unwrap().subscribed.contains("jobs.>"));
    // Production that is not read-only asks first.
    publish_types(&rig.app, rig.visual, false);
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    rig.click("nats-sub-subscribe");
    settle(rig.visual);
    assert!(rig.dialog_open("redis-confirm"));
    rig.click("redis-form-cancel");
    settle(rig.visual);
    assert!(!server.lock().unwrap().subscribed.contains("jobs.>"));
    rig.click("nats-sub-subscribe");
    settle(rig.visual);
    rig.click("redis-form-ok");
    wait_until(rig.visual, "the queue subscription", |_| server.lock().unwrap().subscribed.contains("jobs.>"));
}

#[gpui::test]
fn the_more_menu_lists_the_rest_dismisses_with_escape_and_runs_the_one_picked(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    // Closed: its items are not on screen. The frequent actions are buttons.
    assert!(rig.visual.debug_bounds("nats-purge").is_none() && rig.visual.debug_bounds("nats-delete-message").is_none());
    assert!(rig.visual.debug_bounds("nats-publish").is_some() && rig.visual.debug_bounds("nats-export").is_some());
    rig.click("nats-more");
    settle(rig.visual);
    for item in ["nats-subscribe", "nats-delete-message", "nats-purge"] {
        assert!(rig.visual.debug_bounds(item).is_some(), "{item} is in the menu");
    }
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("nats-purge").is_none(), "Escape closes the menu");
    assert!(rig.server.lock().unwrap().changes.is_empty());
    // Reopened, an item runs its action.
    rig.more("nats-purge");
    assert!(rig.dialog_open("redis-form"), "Purge opens its dialog");
    rig.click("redis-form-cancel");
    // The toolbar stays short: the buttons and More, not a button for every action.
    for gone in ["nats-purge", "nats-delete-message", "nats-subscribe"] {
        assert!(rig.visual.debug_bounds(gone).is_none(), "{gone} is not a button");
    }
}

#[gpui::test]
fn the_keys_of_a_big_bucket_are_paged_after_the_last_revision_shown(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Bucket("cfg".into()));
    rig.wait_rows(2);
    assert!(rig.reads("nats.kv_keys").iter().all(|read| read.2.get("after_seq").is_none()));
    // A page that says there is more enables Next keys, which asks after the last revision shown.
    rig.server.lock().unwrap().truncated = true;
    rig.click("nats-refresh");
    rig.wait_rows(2);
    rig.click("nats-next-keys");
    rig.wait_rows(2);
    assert_eq!(rig.reads("nats.kv_keys").last().unwrap().2["after_seq"], serde_json::json!(9));
    // Refresh starts from the first page again.
    rig.click("nats-refresh");
    rig.wait_rows(2);
    assert!(rig.reads("nats.kv_keys").last().unwrap().2.get("after_seq").is_none());
    // A page with no key that says there is more (the scan stopped over deleted keys) names where it got to: Next keys goes on from there.
    {
        let mut server = rig.server.lock().unwrap();
        server.pages.insert("nats.kv_keys".into(), Vec::new());
        server.total = Some(4321);
    }
    rig.click("nats-refresh");
    rig.wait_rows(0);
    assert!(rig.snapshot().truncated);
    rig.click("nats-next-keys");
    rig.wait_rows(0);
    assert_eq!(rig.reads("nats.kv_keys").last().unwrap().2["after_seq"], serde_json::json!(4321));
    // A page that says there is more and gets no further is not asked for again and again.
    let asked = rig.reads("nats.kv_keys").len();
    rig.click("nats-next-keys");
    settle(rig.visual);
    assert_eq!(rig.reads("nats.kv_keys").len(), asked);
}

/// A message row whose data was cut: `shown` is what the grid holds, `size` what the message really is.
fn cut_message(seq: u64, subject: &str, shown: &str, size: usize) -> Vec<String> {
    let mut row = message(seq, subject, "text", shown);
    row[4] = size.to_string();
    row[5] = "true".into();
    row
}

#[gpui::test]
fn a_cut_value_is_read_whole_when_it_is_selected_and_never_replaced_by_another_message(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.server.lock().unwrap().pages.insert("nats.messages".into(), vec![cut_message(7, "orders.new", "cut..", 200_000)]);
    rig.server.lock().unwrap().whole.insert("nats.messages".into(), vec![message(7, "orders.new", "text", "the whole message")]);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(1);
    // The grid holds the cut text; selecting the row asks for the whole message.
    rig.click("nats-cell-0-1");
    let server = rig.server.clone();
    wait_until(rig.visual, "the whole message to be read", |_| server.lock().unwrap().reads.iter().any(|read| read.2.get("full").is_some()));
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "seq", "seq": 7, "full": true}));
    let view = rig.view();
    wait_until(rig.visual, "the detail", |visual| view.read_with(visual, |view, _| view.snapshot().detail.is_some_and(|detail| detail.value == "the whole message")));
    // The message went (the read from its sequence finds the next one): that one is not shown in its place.
    rig.server.lock().unwrap().whole.insert("nats.messages".into(), vec![message(9, "orders.paid", "text", "somebody else's message")]);
    rig.click("nats-refresh");
    rig.wait_rows(1);
    rig.click("nats-cell-0-1");
    wait_until(rig.visual, "the notice", |visual| view.read_with(visual, |view, _| view.snapshot().notice.is_some_and(|(text, failed)| failed && text.contains("not there"))));
    let detail = view.read_with(rig.visual, |view, _| view.snapshot().detail).unwrap();
    assert!(!detail.value.contains("somebody else"), "{}", detail.value);
}

#[gpui::test]
fn exporting_reads_the_cut_values_whole_and_says_how_many_stayed_cut(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.server.lock().unwrap().pages.insert("nats.messages".into(), vec![cut_message(7, "orders.new", "cut-seven", 200_000), message(8, "orders.paid", "text", "plain")]);
    rig.server.lock().unwrap().whole.insert("nats.messages".into(), vec![message(7, "orders.new", "text", "WHOLE-SEVEN")]);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(2);
    let view = rig.view();
    let directory = std::env::temp_dir().join(format!("tablex-nats-export-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("orders.json");
    rig.visual.update(|_, cx| view.update(cx, |view, cx| view.export_to(path.clone(), cx)));
    wait_until(rig.visual, "the export", |visual| view.read_with(visual, |view, _| view.snapshot().notice.is_some()));
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains("WHOLE-SEVEN") && !written.contains("cut-seven"), "{written}");
    assert!(written.contains(r#""truncated": "false""#) && !written.contains(r#""truncated": "true""#), "{written}");
    let notice = view.read_with(rig.visual, |view, _| view.snapshot().notice).unwrap();
    assert!(!notice.1 && !notice.0.contains("cut at"), "{}", notice.0);
    // A value that cannot be read whole (the message went) stays cut, and the notice says so.
    rig.server.lock().unwrap().whole.insert("nats.messages".into(), vec![]);
    let csv = directory.join("orders.csv");
    rig.visual.update(|_, cx| view.update(cx, |view, cx| view.export_to(csv.clone(), cx)));
    wait_until(rig.visual, "the second export", |visual| view.read_with(visual, |view, _| view.snapshot().notice.is_some_and(|(text, _)| text.contains("cut at 64 KiB"))));
    assert!(std::fs::read_to_string(&csv).unwrap().contains("cut-seven"));
    std::fs::remove_dir_all(&directory).unwrap();
}

fn server_reads(server: &State, kind: &str) -> usize {
    server.lock().unwrap().reads.iter().filter(|read| read.0 == kind).count()
}

#[gpui::test]
fn after_disconnect_a_change_reaches_no_session_even_with_a_read_still_in_flight(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    let server = rig.server.clone();
    rig.hold(&server, "nats.messages", |rig| rig.click("nats-refresh"));
    rig.disconnect();
    rig.publish("orders.new");
    server.lock().unwrap().held = false;
    let view = rig.view();
    wait_until(rig.visual, "the refusal", |visual| view.read_with(visual, |view, _| view.snapshot().notice.is_some()));
    assert!(rig.snapshot().notice.is_some_and(|(text, failed)| failed && text.contains("closed")));
    assert!(server.lock().unwrap().changes.is_empty(), "nothing is written after Disconnect");
    let closed = server.clone();
    wait_until(rig.visual, "the session to be let go", |_| closed.lock().unwrap().closed == 1);
}

#[gpui::test]
fn a_reopened_tab_reads_and_writes_the_new_server_and_drops_what_the_old_one_still_answers(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    let old = rig.server.clone();
    rig.hold(&old, "nats.messages", |rig| rig.click("nats-refresh"));
    rig.disconnect();
    let new = other_server();
    rig.reconnect(&new);
    rig.wait_rows(1);
    old.lock().unwrap().held = false;
    let closed = old.clone();
    wait_until(rig.visual, "the old session to be let go", |_| closed.lock().unwrap().closed == 1);
    settle(rig.visual);
    assert_eq!(rig.snapshot().rows[0][1], "other.subject", "the old server's late answer is not shown");
    rig.publish("orders.new");
    let server = new.clone();
    wait_until(rig.visual, "the publish", |_| !server.lock().unwrap().changes.is_empty());
    assert!(old.lock().unwrap().changes.is_empty(), "the old server is not written to");
}

#[gpui::test]
fn a_reopened_tab_starts_its_paging_again(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    rig.click("nats-older");
    settle(rig.visual);
    assert!(rig.reads("nats.messages").last().unwrap().2.get("before_seq").is_some(), "the tab is on an older page");
    rig.disconnect();
    let new = other_server();
    rig.reconnect(&new);
    rig.wait_rows(1);
    let asked = rig.reads("nats.messages").last().unwrap().2.clone();
    assert!(asked.get("before_seq").is_none() && asked.get("seq").is_none(), "{asked}");
}

#[gpui::test]
fn a_form_or_a_file_prompt_left_open_over_a_reconnect_does_nothing_on_the_new_server(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    let old = rig.server.clone();
    rig.click("nats-publish");
    rig.type_into("redis-field-0", "orders.new");
    rig.disconnect();
    let new = other_server();
    rig.reconnect(&new);
    rig.wait_rows(1);
    rig.click("redis-form-ok");
    settle(rig.visual);
    assert!(rig.dialog_open("redis-form"), "the form stays, the reason said in a notification");
    assert!(old.lock().unwrap().changes.is_empty() && new.lock().unwrap().changes.is_empty());
}

#[gpui::test]
fn a_file_picked_in_a_prompt_left_open_over_a_reconnect_is_not_uploaded(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Store("files".into()));
    let view = rig.view();
    let read = |visual: &mut gpui::VisualTestContext| view.read_with(visual, |view, _| !view.snapshot().loading);
    wait_until(rig.visual, "the store", read);
    rig.click("nats-upload");
    wait_until(rig.visual, "the file picker", |visual| visual.did_prompt_for_paths());
    rig.disconnect();
    rig.reconnect(&nats_server());
    wait_until(rig.visual, "the store, read again", read);
    rig.visual.cx.simulate_path_prompt_response(|_| Some(vec!["/tmp/report.csv".into()]));
    settle(rig.visual);
    assert!(!rig.dialog_open("redis-form"), "no form opens for it");
    assert!(rig.snapshot().notice.is_some_and(|(text, failed)| failed && text.contains("closed")));
}

#[gpui::test]
fn a_value_being_typed_survives_a_dropped_connection_and_is_saved_at_the_revision_it_was_read(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Bucket("cfg".into()));
    rig.wait_rows(2);
    rig.click("nats-cell-1-0");
    rig.type_into("nats-detail-value", "light");
    let typed = |rig: &mut NatsRig<'_>| rig.view().read_with(rig.visual, |view, cx| view.value_edit(cx));
    let draft = Some(("app.theme".to_owned(), 9, "light".to_owned()));
    rig.disconnect();
    assert_eq!(typed(&mut rig), draft, "kept while closed");
    let new = nats_server();
    rig.reconnect(&new);
    rig.wait_rows(2);
    assert_eq!(typed(&mut rig), draft, "kept over the read of the reopened tab");
    rig.click("nats-save-value");
    let server = new.clone();
    wait_until(rig.visual, "the value to be written", |_| !server.lock().unwrap().changes.is_empty());
    assert_eq!(new.lock().unwrap().changes[0].2, serde_json::json!({"key": "app.theme", "data": "light", "revision": 9}));
    let view = rig.view();
    wait_until(rig.visual, "the saved draft to go", |visual| view.read_with(visual, |view, cx| view.value_edit(cx).is_none()));
}

#[gpui::test]
fn a_value_typed_on_one_server_is_not_saved_on_another(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Bucket("cfg".into()));
    rig.wait_rows(2);
    rig.click("nats-cell-1-0");
    rig.type_into("nats-detail-value", "light");
    rig.disconnect();
    // Another server, where the key happens to be at the same revision.
    rig.app.update(rig.visual, |this, _| {
        for saved in this.saved_connections.iter_mut().filter(|saved| saved.matches_id(NC)) {
            saved.uri = "nats://other.example.com:4222".into();
        }
    });
    let new = nats_server();
    rig.reconnect(&new);
    rig.wait_rows(2);
    rig.click("nats-save-value");
    settle(rig.visual);
    assert!(new.lock().unwrap().changes.is_empty(), "nothing is written there");
    assert!(rig.snapshot().notice.is_some_and(|(text, failed)| failed && text.contains("app.theme")));
    let kept = rig.view().read_with(rig.visual, |view, cx| view.value_edit(cx));
    assert_eq!(kept.map(|(_, _, text)| text).as_deref(), Some("light"), "the text can still be copied");
    // The key read from this server can be edited and saved there.
    rig.click("nats-cell-1-0");
    rig.type_into("nats-detail-value", "dim");
    rig.click("nats-save-value");
    wait_until(rig.visual, "the value to be written", |_| !new.lock().unwrap().changes.is_empty());
}

#[gpui::test]
fn a_question_left_open_over_a_disconnect_changes_nothing_when_it_is_answered(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    rig.click("nats-cell-1-1");
    rig.more("nats-delete-message");
    assert!(rig.dialog_open("redis-confirm"));
    let old = rig.server.clone();
    rig.disconnect();
    let new = other_server();
    rig.reconnect(&new);
    rig.wait_rows(1);
    rig.click("redis-form-ok");
    settle(rig.visual);
    assert!(rig.snapshot().notice.is_some_and(|(text, failed)| failed && text.contains("closed")));
    assert!(old.lock().unwrap().changes.is_empty() && new.lock().unwrap().changes.is_empty());
}

#[gpui::test]
fn a_reopened_subscriber_polls_the_new_server_and_drops_the_old_poll(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_nats_subscribe(NC, window, cx)));
    settle(rig.visual);
    rig.type_into("nats-sub-subject-input", "orders.*");
    rig.click("nats-sub-subscribe");
    let old = rig.server.clone();
    let server = old.clone();
    wait_until(rig.visual, "the subscription", |_| server.lock().unwrap().subscribed.contains("orders.*"));
    rig.hold(&old, "nats.subscribe", |_| {});
    rig.disconnect();
    let new = nats_server();
    rig.reconnect(&new);
    new.lock().unwrap().inbox.push(sub_row(1, "orders.new", "from the new server"));
    let view = rig.subscribe_view();
    wait_until(rig.visual, "the new server's message", |visual| view.read_with(visual, |view, _| view.snapshot().shown.len() == 1));
    old.lock().unwrap().inbox.push(sub_row(9, "orders.old", "from the old server"));
    old.lock().unwrap().held = false;
    let closed = old.clone();
    wait_until(rig.visual, "the old session to be let go", |_| closed.lock().unwrap().closed == 1);
    settle(rig.visual);
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().shown.iter().map(|row| row.1.clone()).collect::<Vec<_>>()), ["orders.new"]);
}

/// A key whose value is bytes that are no text: the driver sends it as base64.
fn binary_key(value: &str, truncated: bool) -> Vec<String> {
    vec!["app.icon".into(), value.into(), "12".into(), "1700000000000002".into(), "PUT".into(), "3".into(), truncated.to_string(), "base64".into()]
}

#[gpui::test]
fn a_binary_value_says_it_is_base64_and_is_not_offered_for_editing_even_read_whole(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    let text_key = rig.server.lock().unwrap().pages["nats.kv_keys"][0].clone();
    rig.server.lock().unwrap().pages.insert("nats.kv_keys".into(), vec![binary_key("AP8Q", false), text_key]);
    rig.open(crate::app::nats::Target::Bucket("cfg".into()));
    rig.wait_rows(2);
    rig.click("nats-cell-0-0");
    assert_eq!(rig.snapshot().detail.map(|detail| detail.value), Some("AP8Q".to_owned()));
    assert!(rig.visual.debug_bounds("nats-value-binary").is_some(), "the panel says the value is base64");
    assert!(rig.visual.debug_bounds("nats-save-value").is_none(), "saving would write the base64 text over the bytes");
    // A text value next to it is edited as before.
    rig.click("nats-cell-1-0");
    assert!(rig.visual.debug_bounds("nats-value-binary").is_none() && rig.visual.debug_bounds("nats-save-value").is_some());
    // A cut binary value is read whole, and still not edited.
    rig.server.lock().unwrap().pages.insert("nats.kv_keys".into(), vec![binary_key("AP8", true)]);
    rig.server.lock().unwrap().whole.insert("nats.kv_keys".into(), vec![binary_key("AP8QAAAA", false)]);
    rig.click("nats-refresh");
    rig.wait_rows(1);
    rig.click("nats-cell-0-0");
    let view = rig.view();
    wait_until(rig.visual, "the whole value", |visual| view.read_with(visual, |view, _| view.snapshot().detail.is_some_and(|detail| detail.value == "AP8QAAAA")));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("nats-save-value").is_none());
}

#[gpui::test]
fn deleting_a_stream_over_a_session_left_stale_by_a_wake_reloads_the_tree_after_the_tab_is_done(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.server.lock().unwrap().columns.insert("nats.stream_info".into(), vec![("section", 's'), ("name", 's'), ("value", 's')]);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    rig.click("nats-pane-nats.stream_info");
    rig.wait_rows(0);
    // Outside the fixture: the connection has a session of its own (any driver's does here), and the machine slept.
    let db = SqliteDb::new("CREATE TABLE t (a int);");
    let dylib = built_driver("dbengine-sqlite", "");
    let handle = engine_driver_host::DriverLoader.load_verified(&dylib, &driver_sha256(&dylib)).expect("the driver loads");
    let session = handle.connect(&serde_json::json!({ "uri": db.uri() }).to_string()).expect("the driver connects");
    rig.app.update(rig.visual, |this, cx| {
        this.scenario_ui.service = None;
        this.driver_runtime.sessions.insert(NC.into(), std::sync::Arc::new(engine_driver_host::SharedDriverSession::new(session)));
        this.on_system_wake(cx);
        assert!(this.sessions.is_stale(NC));
    });
    rig.more("nats-delete-stream");
    rig.click("redis-form-ok");
    let server = rig.server.clone();
    wait_until(rig.visual, "the delete", |_| !server.lock().unwrap().changes.is_empty());
    let app = rig.app.clone();
    wait_until(rig.visual, "the tab to close", |visual| app.read_with(visual, |this, _| !this.workspace.tabs().iter().any(|tab| tab.kind == TabKind::Nats)));
}

#[gpui::test]
fn the_messages_of_a_retried_subscription_are_told_from_the_earlier_ones_and_its_drops_add_up(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_nats_subscribe(NC, window, cx)));
    settle(rig.visual);
    rig.type_into("nats-sub-subject-input", "orders.*");
    rig.click("nats-sub-subscribe");
    let view = rig.subscribe_view();
    let dropped = |mut row: Vec<String>, count: &str| {
        row[10] = count.into();
        row
    };
    rig.server.lock().unwrap().inbox.push(dropped(sub_row(1, "orders.new", "before the failure"), "5"));
    wait_until(rig.visual, "the first message", |visual| view.read_with(visual, |view, _| view.snapshot().shown.len() == 1));
    rig.server.lock().unwrap().fail = Some("the connection was lost".into());
    wait_until(rig.visual, "the failure", |visual| view.read_with(visual, |view, _| view.snapshot().error.is_some()));
    settle(rig.visual);
    rig.server.lock().unwrap().fail = None;
    // The new session counts from 1 again, and so does its driver's drop count.
    rig.server.lock().unwrap().inbox.push(dropped(sub_row(1, "orders.new", "after the failure"), "3"));
    rig.click("nats-sub-retry");
    wait_until(rig.visual, "the message of the new session", |visual| view.read_with(visual, |view, _| view.snapshot().shown.len() == 2));
    settle(rig.visual);
    let snapshot = view.read_with(rig.visual, |view, _| view.snapshot());
    assert_eq!(snapshot.shown.iter().map(|row| (row.0, row.2.as_str())).collect::<Vec<_>>(), [(1, "before the failure"), (2, "after the failure")]);
    assert_eq!(snapshot.dropped, 8);
    // Its row is its own: a click shows what it holds.
    rig.click("nats-sub-row-1");
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().selected_data).as_deref(), Some("after the failure"));
    rig.click("nats-sub-copy");
    assert_eq!(rig.visual.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("after the failure"));
    rig.click("nats-sub-pause");
    rig.server.lock().unwrap().inbox.push(sub_row(2, "orders.new", "held"));
    wait_until(rig.visual, "the held message", |visual| view.read_with(visual, |view, _| view.snapshot().held_back == 1));
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().shown.len()), 2);
}

#[gpui::test]
fn a_json_value_is_shown_and_saved_with_its_numbers_and_keys_as_stored(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    let stored = r#"{"id":12345678901234567890123,"rate":1.10,"d":1,"d":2}"#;
    let row: Vec<String> = vec!["app.json".into(), stored.into(), "3".into(), "1700000000000000".into(), "PUT".into(), "50".into(), "false".into(), "json".into()];
    rig.server.lock().unwrap().pages.insert("nats.kv_keys".into(), vec![row]);
    rig.open(crate::app::nats::Target::Bucket("cfg".into()));
    rig.wait_rows(1);
    rig.click("nats-cell-0-0");
    let shown = "{\n  \"id\": 12345678901234567890123,\n  \"rate\": 1.10,\n  \"d\": 1,\n  \"d\": 2\n}";
    assert_eq!(rig.snapshot().detail.map(|detail| detail.value), Some(shown.to_owned()));
    // A space typed at the end is a change: what is written is the shown text and it, nothing rounded or dropped.
    rig.click("nats-detail-value");
    rig.visual.simulate_keystrokes(&format!("{} space", if cfg!(target_os = "macos") { "cmd-down" } else { "ctrl-end" }));
    settle(rig.visual);
    rig.click("nats-save-value");
    let server = rig.server.clone();
    wait_until(rig.visual, "the value to be written", |_| !server.lock().unwrap().changes.is_empty());
    assert_eq!(rig.server.lock().unwrap().changes[0].2["data"], serde_json::json!(format!("{shown} ")));
}

/// The subscriber with a plain subscription and a queue group, both joined.
fn subscriber_with_a_queue_group(rig: &mut NatsRig<'_>) -> gpui::Entity<crate::app::nats::SubscribeView> {
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_nats_subscribe(NC, window, cx)));
    settle(rig.visual);
    rig.type_into("nats-sub-subject-input", "orders.*");
    rig.click("nats-sub-subscribe");
    rig.type_into("nats-sub-subject-input", "jobs.>");
    rig.type_into("nats-sub-queue-input", "workers");
    rig.click("nats-sub-subscribe");
    let server = rig.server.clone();
    wait_until(rig.visual, "both subscriptions", |_| server.lock().unwrap().subscribed.len() == 2);
    rig.subscribe_view()
}

#[gpui::test]
fn a_queue_group_is_joined_again_after_a_reconnect_or_a_retry_only_as_the_connections_rules_allow(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    subscriber_with_a_queue_group(&mut rig);
    let server = rig.server.clone();
    let subscribed = move || server.lock().unwrap().subscribed.iter().cloned().collect::<Vec<_>>();
    // The connection is a Production one when it comes back: the plain subscription goes on, the group is asked about.
    publish_types(&rig.app, rig.visual, false);
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    let server = rig.server.clone();
    rig.disconnect();
    server.lock().unwrap().subscribed.clear();
    rig.reconnect(&server);
    wait_until(rig.visual, "the plain subscription", |_| server.lock().unwrap().subscribed.contains("orders.*"));
    wait_until(rig.visual, "the question", |visual| {
        settle(visual);
        visual.debug_bounds("redis-confirm").is_some()
    });
    assert_eq!(subscribed(), ["orders.*"], "the group is not joined before the answer");
    rig.click("redis-form-ok");
    let joined = server.clone();
    wait_until(rig.visual, "the group", |_| joined.lock().unwrap().subscribed.contains("jobs.>"));
    // Read-only by the time of a Retry: refused, and the plain one goes on.
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    server.lock().unwrap().fail = Some("the connection was lost".into());
    let view = rig.subscribe_view();
    wait_until(rig.visual, "the failure", |visual| view.read_with(visual, |view, _| view.snapshot().error.is_some()));
    settle(rig.visual);
    {
        let mut state = server.lock().unwrap();
        state.fail = None;
        state.subscribed.clear();
    }
    rig.click("nats-sub-retry");
    let plain = server.clone();
    wait_until(rig.visual, "the plain subscription again", |_| plain.lock().unwrap().subscribed.contains("orders.*"));
    settle(rig.visual);
    assert_eq!(subscribed(), ["orders.*"]);
    assert!(rig.visual.debug_bounds("nats-sub-refused").is_some() && !rig.dialog_open("redis-confirm"));
    assert!(rig.visual.debug_bounds("nats-sub-chip-1").is_some(), "the group is still listed");
}

#[gpui::test]
fn subscribing_again_to_a_held_queue_group_after_a_failure_asks_once(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    subscriber_with_a_queue_group(&mut rig);
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    let server = rig.server.clone();
    server.lock().unwrap().fail = Some("the connection was lost".into());
    let view = rig.subscribe_view();
    wait_until(rig.visual, "the failure", |visual| view.read_with(visual, |view, _| view.snapshot().error.is_some()));
    settle(rig.visual);
    server.lock().unwrap().fail = None;
    rig.type_into("nats-sub-subject-input", "jobs.>");
    rig.type_into("nats-sub-queue-input", "workers");
    rig.click("nats-sub-subscribe");
    wait_until(rig.visual, "the question", |visual| {
        settle(visual);
        visual.debug_bounds("redis-confirm").is_some()
    });
    rig.click("redis-form-ok");
    settle(rig.visual);
    assert!(!rig.dialog_open("redis-confirm"), "one question, not two");
}

#[gpui::test]
fn a_queue_group_question_answered_after_a_disconnect_joins_nothing(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_nats_subscribe(NC, window, cx)));
    settle(rig.visual);
    give_profile(&rig.app, rig.visual, NC, typed(PRODUCTION));
    rig.type_into("nats-sub-subject-input", "jobs.>");
    rig.type_into("nats-sub-queue-input", "workers");
    rig.click("nats-sub-subscribe");
    settle(rig.visual);
    assert!(rig.dialog_open("redis-confirm"));
    rig.disconnect();
    rig.click("redis-form-ok");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("nats-sub-refused").is_some());
    assert_eq!(server_reads(&rig.server, "nats.subscribe"), 0);
    assert_eq!(rig.server.lock().unwrap().opened, 0, "the tab is not brought back to life");
}

#[gpui::test]
fn a_subject_the_account_may_not_subscribe_to_leaves_the_list_and_the_others_go_on(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.server.lock().unwrap().refused_subject = Some("secret.>".into());
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_nats_subscribe(NC, window, cx)));
    settle(rig.visual);
    rig.type_into("nats-sub-subject-input", "orders.*");
    rig.click("nats-sub-subscribe");
    let server = rig.server.clone();
    wait_until(rig.visual, "the first subscription", |_| server.lock().unwrap().subscribed.contains("orders.*"));
    rig.type_into("nats-sub-subject-input", "secret.>");
    rig.click("nats-sub-subscribe");
    wait_until(rig.visual, "the refusal", |visual| {
        settle(visual);
        visual.debug_bounds("nats-sub-refused").is_some()
    });
    let view = rig.subscribe_view();
    let snapshot = view.read_with(rig.visual, |view, _| view.snapshot());
    assert_eq!((snapshot.subscriptions, snapshot.error), (vec!["orders.*".to_owned()], None));
    server.lock().unwrap().inbox.push(sub_row(1, "orders.new", "still coming"));
    wait_until(rig.visual, "a message of the subscription that is allowed", |visual| view.read_with(visual, |view, _| view.snapshot().shown.len() == 1));
    assert_eq!(rig.server.lock().unwrap().opened, 1, "the session stays");
}

#[gpui::test]
fn what_the_server_says_of_a_publish_is_what_the_tab_says_and_nothing_is_sent_twice(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Server);
    let view = rig.view();
    wait_until(rig.visual, "the server tab", |visual| view.read_with(visual, |view, _| !view.snapshot().loading));
    let publish = |rig: &mut NatsRig<'_>, expected: &str| {
        let sent = rig.server.lock().unwrap().changes.len();
        rig.publish("orders.new");
        let view = rig.view();
        let server = rig.server.clone();
        wait_until(rig.visual, "the answer", |visual| server.lock().unwrap().changes.len() == sent + 1 && view.read_with(visual, |view, _| view.snapshot().notice.is_some_and(|(text, _)| text.contains(expected))));
        settle(rig.visual);
        assert_eq!(server.lock().unwrap().changes.len(), sent + 1, "sent once");
        rig.snapshot().notice.unwrap()
    };
    // A JetStream publish the stream already had affects nothing: it is not called published.
    rig.server.lock().unwrap().affected = Some(0);
    let (text, failed) = publish(&mut rig, "already had");
    assert!(!failed && !text.contains("Published"), "{text}");
    // A refusal for want of permission is said as the driver says it.
    let refusal = "permissions violation: the server does not allow this account to publish to `orders.new`";
    rig.server.lock().unwrap().change_error = Some(ReadError::Denied(refusal.into()));
    assert_eq!(publish(&mut rig, "permissions"), (refusal.to_owned(), true));
    // No answer: the change may have been made, and nothing offers to make it again by itself.
    rig.server.lock().unwrap().change_error = Some(ReadError::Failed("NATS did not answer within 30s; the change may have been applied".into()));
    let (text, failed) = publish(&mut rig, "may have been applied");
    assert!(failed && !text.to_lowercase().contains("again"), "{text}");
}

#[gpui::test]
fn a_reply_that_arrives_after_the_pane_changed_is_kept(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    reply_server(&rig);
    rig.open(crate::app::nats::Target::Server);
    let view = rig.view();
    wait_until(rig.visual, "the server tab", |visual| view.read_with(visual, |view, _| !view.snapshot().loading));
    let server = rig.server.clone();
    rig.hold(&server, "nats.request", |rig| ask(rig, "svc.ping"));
    settle(rig.visual);
    rig.click("nats-pane-nats.info");
    settle(rig.visual);
    server.lock().unwrap().held = false;
    wait_until(rig.visual, "the other pane's read", |visual| view.read_with(visual, |view, _| view.snapshot().pane == crate::app::nats::Pane::Server && !view.snapshot().loading));
    settle(rig.visual);
    rig.click("nats-pane-nats.request");
    settle(rig.visual);
    assert_eq!(rig.snapshot().rows.first().map(|row| row[4].clone()).as_deref(), Some(r#"{"pong":true}"#));
    assert_eq!(server_reads(&server, "nats.request"), 1);
}

#[gpui::test]
fn a_start_picked_after_newer_shows_its_input_at_once(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.server.lock().unwrap().truncated = true;
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    rig.click("nats-newer");
    rig.wait_rows(3);
    // From sequence: the third choice.
    rig.click("nats-start");
    rig.visual.simulate_keystrokes("down down enter");
    settle(rig.visual);
    rig.type_into("nats-start-value", "5");
    rig.click("nats-refresh");
    rig.wait_rows(3);
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "seq", "seq": 5}));
}

#[gpui::test]
fn older_says_it_reads_from_the_newest_and_an_empty_page_keeps_the_way_back(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    rig.click("nats-start");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    rig.click("nats-refresh");
    rig.wait_rows(3);
    rig.click("nats-older");
    rig.wait_rows(3);
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "last", "before_seq": 7}));
    // The dropdown follows: Refresh reads the newest, not the first messages it was on.
    rig.click("nats-start");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    rig.click("nats-refresh");
    rig.wait_rows(3);
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "last"}));
    // Nothing older (a filter, a purge): Newer leads back.
    rig.server.lock().unwrap().pages.insert("nats.messages".into(), Vec::new());
    rig.click("nats-older");
    rig.wait_rows(0);
    rig.click("nats-newer");
    rig.wait_rows(0);
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "seq", "seq": 7}));
    // And from an empty page after the newest, Older leads back.
    rig.click("nats-older");
    rig.wait_rows(0);
    assert_eq!(rig.reads("nats.messages").last().unwrap().2, serde_json::json!({"start": "last", "before_seq": 7}));
}

#[gpui::test]
fn a_create_from_the_tree_opens_its_dialog_on_its_own_connection_or_not_at_all(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    // Another NATS connection, not open: its menu's "New stream" must not open on this one's tab.
    let other = uuid::Uuid::new_v4().to_string();
    let id = other.clone();
    rig.app.update(rig.visual, |this, _| {
        let mut saved = this.saved_connections.iter().find(|saved| saved.matches_id(NC)).unwrap().clone();
        saved.id = uuid::Uuid::parse_str(&id).unwrap();
        this.saved_connections.push(saved);
    });
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.nats_create_from_tree(&other, crate::app::nats::Action::NewStream, window, cx)));
    settle(rig.visual);
    assert!(!rig.dialog_open("redis-form"));
    // Its own connection's does.
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.nats_create_from_tree(NC, crate::app::nats::Action::NewStream, window, cx)));
    settle(rig.visual);
    assert!(rig.dialog_open("redis-form"));
}

/// Puts the tree's rows of the NATS connection there, as the driver lists them: groups under the connection, their items under them.
fn list_nats_nodes(rig: &mut NatsRig<'_>, groups: &[(&str, &str, &str)]) {
    let node = |kind: &str, name: &str, has_children: bool, payload: serde_json::Value| engine_driver_api::NavigatorNode { id: format!("{kind}:{name}"), kind: kind.to_owned(), label: name.to_owned(), subtitle: None, icon: None, has_children, payload, actions: Vec::new() };
    let top: Vec<_> = groups.iter().map(|(group, ..)| node("nats_group", group, true, serde_json::json!({ "group": group }))).collect();
    let items: Vec<_> = groups.iter().map(|(_, kind, name)| vec![node(kind, name, false, serde_json::json!({ "name": name }))]).collect();
    rig.app.update(rig.visual, |this, cx| {
        let connection = NavigatorNodeId::Connection { connection: NC.into() };
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.enable_provider(NC);
        let apply = |this: &mut AppRoot, parent: &NavigatorNodeId, nodes: Vec<engine_driver_api::NavigatorNode>| {
            this.navigator.toggle_expansion(parent);
            let request = this.navigator.provider_load_request(parent, None).expect("it lists nodes");
            let generation = this.navigator.load_generation(&request).expect("a load is under way");
            this.navigator.apply_provider_page(&request, generation, Ok(engine_driver_api::NavigatorPage { nodes, next_cursor: None }));
        };
        let names: Vec<String> = top.iter().map(|group| group.id.clone()).collect();
        apply(this, &connection, top);
        for (group, items) in names.into_iter().zip(items) {
            apply(this, &crate::navigator::provider_child_id(&connection, &group), items);
        }
        this.navigator_ui.generation = this.navigator.generation();
        this.notify_chrome(cx);
    });
    settle(rig.visual);
}

#[gpui::test]
fn the_palette_finds_streams_buckets_and_stores_and_opens_their_tabs(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.visual.update(|_, cx| actions::bind_keys(cx));
    list_nats_nodes(&mut rig, &[("streams", "nats_stream", "billing"), ("kv", "nats_kv", "appconfig")]);
    for (typed, target) in [("billing", crate::app::nats::Target::Stream("billing".into())), ("appconfig", crate::app::nats::Target::Bucket("appconfig".into()))] {
        rig.visual.update(|window, _| window.activate_window());
        rig.visual.simulate_keystrokes("secondary-k");
        settle(rig.visual);
        rig.visual.simulate_input(typed);
        settle(rig.visual);
        rig.visual.simulate_keystrokes("enter");
        settle(rig.visual);
        assert_eq!(rig.view().read_with(rig.visual, |view, _| view.target().clone()), target, "{typed}");
    }
}

#[gpui::test]
fn a_subscription_list_scrolled_up_stays_there_and_one_at_the_end_follows(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_nats_subscribe(NC, window, cx)));
    settle(rig.visual);
    rig.type_into("nats-sub-subject-input", "orders.*");
    rig.click("nats-sub-subscribe");
    let view = rig.subscribe_view();
    let deliver = |rig: &mut NatsRig<'_>, range: std::ops::Range<u64>| {
        let held = view.read_with(rig.visual, |view, _| view.snapshot().held);
        let count = (range.end - range.start) as usize;
        rig.server.lock().unwrap().inbox.extend(range.map(|n| sub_row(n, "orders.new", "x")));
        wait_until(rig.visual, "the messages", |visual| view.read_with(visual, |view, _| view.snapshot().held == held + count));
        settle(rig.visual);
    };
    deliver(&mut rig, 1..101);
    // At the end: the newest is in view.
    deliver(&mut rig, 101..102);
    assert!(rig.visual.debug_bounds("nats-sub-row-100").is_some(), "it follows");
    let list = rig.visual.debug_bounds("nats-sub-list").expect("the list");
    rig.visual.simulate_event(gpui::ScrollEvent { position: list.center(), delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(100_000.0))), ..Default::default() });
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("nats-sub-row-0").is_some(), "scrolled to the top");
    deliver(&mut rig, 102..103);
    assert!(rig.visual.debug_bounds("nats-sub-row-0").is_some() && rig.visual.debug_bounds("nats-sub-row-101").is_none(), "it stays where it was put");
}

#[gpui::test]
fn an_agents_show_query_opens_no_editor_on_a_nats_connection_and_a_nats_url_names_its_kind(cx: &mut TestAppContext) {
    let rig = nats_rig(cx);
    allow_agents(&rig.app, rig.visual, engine_connect::profile::AgentLevel::Read);
    let before = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len());
    let reply = channel_request(&rig.app, rig.visual, show(NC, None, "SELECT 1", false));
    assert!(channel_error(&reply).contains("NATS"), "{reply:?}");
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len()), before);
    for uri in ["nats://nats.example.com", "NATS://token@nats.example.com:4222?auth=token"] {
        assert_eq!(crate::connection_dialog::kind_named_by(uri), Some(ConnectionKind::Nats), "{uri}");
    }
}

#[gpui::test]
fn an_upload_that_left_old_chunks_behind_is_said_as_a_notice_and_the_objects_are_listed_again(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    let why = "`report.pdf` was uploaded, but the chunks of the version it replaces remain in the store: purge refused";
    rig.server.lock().unwrap().columns.insert("nats.objects".into(), vec![("name", 's'), ("size", 'i')]);
    rig.server.lock().unwrap().partial = Some(why.into());
    rig.open(crate::app::nats::Target::Store("files".into()));
    let view = rig.view();
    wait_until(rig.visual, "the store", |visual| view.read_with(visual, |view, _| !view.snapshot().loading));
    let listed = server_reads(&rig.server, "nats.objects");
    let directory = std::env::temp_dir().join(format!("tablex-nats-upload-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("report.pdf");
    std::fs::write(&file, b"report").unwrap();
    // The button, the file chosen in the system's prompt, the form's OK.
    rig.click("nats-upload");
    let chosen = file.clone();
    rig.visual.cx.simulate_path_prompt_response(move |_| Some(vec![chosen]));
    settle(rig.visual);
    assert!(rig.dialog_open("redis-form"));
    rig.click("redis-form-ok");
    let server = rig.server.clone();
    wait_until(rig.visual, "the upload", |visual| view.read_with(visual, |view, _| view.snapshot().notice.is_some()) && server_reads(&server, "nats.objects") > listed);
    settle(rig.visual);
    assert_eq!(rig.snapshot().notice, Some((why.to_owned(), false)), "a notice, not a failure");
    assert!(rig.visual.debug_bounds("nats-notice").is_some() && rig.visual.debug_bounds("nats-error").is_none());
    assert_eq!(rig.server.lock().unwrap().changes.len(), 1);
    std::fs::remove_dir_all(&directory).unwrap();
}
