// NATS: the real tabs (a stream, a Key-Value bucket, the live subscription), opened and driven by clicks, against a scripted server (a
// fake session that answers by query kind and logs every request it is given). The Redis scenario's window stands in for the app; its
// connection is made a NATS one. The live checks of the driver itself are in `dbengine-nats`'s `live.rs`.

use crate::app::nats::session::{test_batch, Injected, NatsApi, Reply};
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
    reads: Vec<Request>,
    changes: Vec<Request>,
    fail: Option<String>,
    opened: usize,
    closed: usize,
    /// Messages the next `nats.subscribe` poll delivers, as rows of the subscribe columns.
    inbox: Vec<Vec<String>>,
    subscribed: std::collections::BTreeSet<String>,
}

type State = std::sync::Arc<std::sync::Mutex<NatsServer>>;

struct Session(State);

const MESSAGE_COLUMNS: [(&str, char); 7] = [("seq", 'i'), ("subject", 's'), ("time", 't'), ("headers", 's'), ("size", 'i'), ("format", 's'), ("data", 's')];
const KEY_COLUMNS: [(&str, char); 7] = [("key", 's'), ("value", 's'), ("format", 's'), ("revision", 'i'), ("created", 't'), ("operation", 's'), ("size", 'i')];
const SUBSCRIBE_COLUMNS: [(&str, char); 11] = [("seq", 'i'), ("received", 't'), ("subject", 's'), ("pattern", 's'), ("reply", 's'), ("headers", 's'), ("size", 'i'), ("format", 's'), ("data", 's'), ("truncated", 'b'), ("dropped", 'i')];

fn message(seq: u64, subject: &str, format: &str, data: &str) -> Vec<String> {
    vec![seq.to_string(), subject.into(), (1_700_000_000_000_000 + seq).to_string(), String::new(), data.len().to_string(), format.into(), data.into()]
}

impl NatsApi for Session {
    fn query(&mut self, kind: &str, object: Option<&str>, payload: serde_json::Value, _limit: u64) -> Result<Reply, ReadError> {
        let mut state = self.0.lock().unwrap();
        state.reads.push((kind.to_owned(), object.map(str::to_owned), payload.clone()));
        if let Some(message) = &state.fail {
            return Err(ReadError::from_server(message.clone()));
        }
        if kind == "nats.subscribe" {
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
        let rows = state.pages.get(kind).cloned().unwrap_or_default();
        let columns = state.columns.get(kind).cloned().unwrap_or_else(|| MESSAGE_COLUMNS.to_vec());
        Ok(Reply { batch: test_batch(&columns, &rows), truncated: state.truncated, total: None })
    }

    fn mutate(&mut self, kind: &str, object: Option<&str>, payload: serde_json::Value) -> Result<u64, ReadError> {
        let mut state = self.0.lock().unwrap();
        state.changes.push((kind.to_owned(), object.map(str::to_owned), payload));
        match &state.fail {
            Some(message) => Err(ReadError::from_server(message.clone())),
            None => Ok(1),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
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
            vec!["app.name".into(), "tablex".into(), "text".into(), "4".into(), "1700000000000000".into(), "PUT".into(), "6".into()],
            vec!["app.theme".into(), "dark".into(), "text".into(), "9".into(), "1700000000000001".into(), "PUT".into(), "4".into()],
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

    fn dialog_open(&mut self, selector: &'static str) -> bool {
        self.visual.debug_bounds(selector).is_some()
    }
}

#[gpui::test]
fn a_stream_tab_reads_the_newest_page_and_shows_the_selected_message_pretty_printed(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    rig.wait_rows(3);
    for selector in ["nats-view", "nats-title", "nats-subtitle", "nats-table", "nats-start", "nats-subject", "nats-refresh", "nats-older", "nats-newer", "nats-publish", "nats-purge", "nats-export", "nats-detail", "nats-cell-0-1"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.pane, crate::app::nats::Pane::Messages);
    assert_eq!(snapshot.columns, ["seq", "subject", "time", "headers", "size", "format", "data"]);
    assert_eq!((snapshot.rows[1][0].as_str(), snapshot.rows[1][1].as_str()), ("8", "orders.paid"));
    // The first read asks for the newest messages of the stream.
    assert_eq!(rig.reads("nats.messages"), [("nats.messages".to_owned(), Some("orders".to_owned()), serde_json::json!({"start": "last"}))]);
    assert!(!snapshot.truncated, "this page is the whole stream");
    // Asking again activates the same tab.
    rig.open(crate::app::nats::Target::Stream("orders".into()));
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::Nats).count()), 1);
    // A click on a row selects it; the detail pretty-prints JSON, and text stays as it is.
    rig.click("nats-cell-0-1");
    let detail = rig.snapshot().detail.expect("a row is selected");
    assert_eq!((rig.snapshot().selected, detail.title.as_str(), detail.json), (Some(0), "#7 \u{00B7} orders.new", true));
    assert!(detail.value.contains("\n  \"items\": [\n    1,"), "{}", detail.value);
    rig.click("nats-cell-1-1");
    let detail = rig.snapshot().detail.unwrap();
    assert_eq!((detail.json, detail.value.as_str()), (false, "plain\nbody"));
    assert!(rig.visual.debug_bounds("nats-detail-value").is_some() && rig.visual.debug_bounds("nats-copy-value").is_some());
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
    // Delete Message is off with no row selected, then asks and does nothing until it is confirmed.
    rig.click("nats-delete-message");
    assert!(!rig.dialog_open("redis-confirm"), "no row: no dialog");
    rig.click("nats-cell-1-1");
    rig.click("nats-delete-message");
    assert!(rig.dialog_open("redis-confirm"));
    rig.click("redis-form-cancel");
    assert!(rig.server.lock().unwrap().changes.is_empty(), "Cancel changes nothing");
    rig.click("nats-delete-message");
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
    rig.click("nats-delete-message");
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
    rig.click("nats-purge");
    rig.click("redis-form-ok");
    settle(rig.visual);
    rig.click("nats-cell-0-1");
    rig.click("nats-delete-message");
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
    for selector in ["nats-put-key", "nats-key-history", "nats-delete-key", "nats-purge-key", "nats-delete-bucket", "nats-show-deleted"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    rig.click("nats-cell-1-0");
    assert!(rig.visual.debug_bounds("nats-save-value").is_some(), "a live value can be edited");
    let view = rig.view();
    rig.visual.update(|window, cx| view.update(cx, |view, cx| view.set_detail_text_for_test("light", window, cx)));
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
    let sub_row = |seq: u64, subject: &str, data: &str| -> Vec<String> {
        vec![seq.to_string(), (1_700_000_000_000_000 + seq).to_string(), subject.into(), "orders.*".into(), String::new(), String::new(), data.len().to_string(), "text".into(), data.into(), "false".into(), "0".into()]
    };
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
}

#[gpui::test]
fn a_request_shows_the_reply_in_its_own_pane_and_a_refresh_asks_again(cx: &mut TestAppContext) {
    let mut rig = nats_rig(cx);
    rig.server.lock().unwrap().columns.insert(
        "nats.request".into(),
        vec![("subject", 's'), ("headers", 's'), ("size", 'i'), ("format", 's'), ("data", 's'), ("elapsed_ms", 'i')],
    );
    rig.server.lock().unwrap().pages.insert("nats.request".into(), vec![vec!["_INBOX.x".into(), String::new(), "13".into(), "json".into(), r#"{"pong":true}"#.into(), "4".into()]]);
    rig.open(crate::app::nats::Target::Server);
    let view = rig.view();
    wait_until(rig.visual, "the server tab", |visual| view.read_with(visual, |view, _| !view.snapshot().loading));
    rig.click("nats-request");
    assert!(rig.dialog_open("redis-form"));
    rig.type_into("redis-field-0", "svc.ping");
    rig.type_into("redis-field-2", "ping");
    rig.click("redis-form-ok");
    wait_until(rig.visual, "the reply", |visual| view.read_with(visual, |view, _| view.snapshot().pane == crate::app::nats::Pane::Reply && view.snapshot().rows.len() == 1));
    settle(rig.visual);
    let asked = rig.reads("nats.request");
    assert_eq!(asked[0].2, serde_json::json!({"subject": "svc.ping", "data": "ping", "timeout_ms": 5000}));
    assert_eq!(rig.snapshot().rows[0][4], r#"{"pong":true}"#);
    rig.click("nats-cell-0-0");
    assert!(rig.snapshot().detail.is_some_and(|detail| detail.json && detail.value.contains("\"pong\": true")));
    rig.click("nats-refresh");
    wait_until(rig.visual, "the request again", |_| server_reads(&rig.server, "nats.request") == 2);
}

fn server_reads(server: &State, kind: &str) -> usize {
    server.lock().unwrap().reads.iter().filter(|read| read.0 == kind).count()
}
