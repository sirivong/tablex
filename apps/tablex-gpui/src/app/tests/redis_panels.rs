// Redis Slowlog and Redis Pub/Sub: the real tabs, opened from the real connection menu and the command palette, against a scripted
// server (a fake session that answers the slowlog and the poll from a state the tests change, and logs every request it is given). The
// live checks of the driver itself (a real Redis and a real Valkey) are in `dbengine-redis`'s `live_v2.rs`.

use crate::app::command_palette::StaticAction;
use crate::app::redis_pubsub::PubSubView;
use crate::app::redis_session::{InjectedRedisSession, PollReply, PollRequest, PubMessage, RedisSession, SlowlogEntry, SlowlogSummary};
use crate::app::redis_slowlog::SlowlogView;
use crate::settings::connection::PRODUCTION;
use crate::sql_account::catalog::ReadError;

#[derive(Default)]
struct RpServer {
    entries: Vec<SlowlogEntry>,
    summary: Option<SlowlogSummary>,
    read_error: Option<String>,
    /// The counts the slowlog was asked for.
    counts: Vec<u64>,
    /// Reads of the summary.
    reads: usize,
    resets: usize,
    reset_error: Option<String>,
    /// Sessions the tabs opened and let go of.
    opened: usize,
    closed: usize,
    /// The requests of each poll, in order.
    polls: Vec<PollRequest>,
    poll_error: Option<String>,
    /// What the server is subscribed to, as the polls asked.
    channels: std::collections::BTreeSet<String>,
    patterns: std::collections::BTreeSet<String>,
    /// Messages waiting for the next poll, and the next `seq`.
    inbox: std::collections::VecDeque<PubMessage>,
    next_seq: i64,
    dropped: i64,
    published: Vec<(String, String)>,
    receivers: i64,
    publish_error: Option<String>,
    /// A slowlog read or a poll waits (a server that does not answer) until the test lets it go.
    hold: bool,
}

type RpState = std::sync::Arc<std::sync::Mutex<RpServer>>;

struct RpSession(RpState);

impl RedisSession for RpSession {
    fn slowlog_summary(&mut self) -> Result<SlowlogSummary, ReadError> {
        while self.0.lock().unwrap().hold {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut state = self.0.lock().unwrap();
        state.reads += 1;
        match &state.read_error {
            Some(message) => Err(ReadError::from_server(message.clone())),
            None => Ok(state.summary.unwrap_or(SlowlogSummary { len: state.entries.len() as i64, threshold_us: Some(10_000), max_len: Some(128) })),
        }
    }

    fn slowlog_entries(&mut self, count: u64) -> Result<Vec<SlowlogEntry>, ReadError> {
        let mut state = self.0.lock().unwrap();
        state.counts.push(count);
        Ok(state.entries.iter().take(count as usize).cloned().collect())
    }

    fn slowlog_reset(&mut self) -> Result<u64, ReadError> {
        let mut state = self.0.lock().unwrap();
        if let Some(message) = &state.reset_error {
            return Err(ReadError::from_server(message.clone()));
        }
        state.resets += 1;
        let removed = state.entries.len() as u64;
        state.entries.clear();
        Ok(removed)
    }

    fn pubsub_poll(&mut self, request: &PollRequest) -> Result<PollReply, ReadError> {
        self.0.lock().unwrap().polls.push(request.clone());
        while self.0.lock().unwrap().hold {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        {
            let mut state = self.0.lock().unwrap();
            if let Some(message) = &state.poll_error {
                return Err(ReadError::from_server(message.clone()));
            }
            for name in &request.unsubscribe {
                state.channels.remove(name);
            }
            for name in &request.punsubscribe {
                state.patterns.remove(name);
            }
            state.channels.extend(request.subscribe.iter().cloned());
            state.patterns.extend(request.psubscribe.iter().cloned());
            if !state.inbox.is_empty() {
                let messages: Vec<PubMessage> = state.inbox.drain(..).collect();
                return Ok(PollReply { messages, dropped: state.dropped });
            }
        }
        // The driver waits for a message; the double waits a moment so the loop does not spin.
        std::thread::sleep(std::time::Duration::from_millis(15));
        Ok(PollReply::default())
    }

    fn publish(&mut self, channel: &str, message: &str) -> Result<i64, ReadError> {
        let mut state = self.0.lock().unwrap();
        if let Some(error) = &state.publish_error {
            return Err(ReadError::from_server(error.clone()));
        }
        state.published.push((channel.to_owned(), message.to_owned()));
        Ok(state.receivers)
    }
}

impl Drop for RpSession {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
}

impl RpServer {
    /// A message the server delivers to the next poll when the channel is subscribed (as a channel, or by a pattern).
    fn deliver(&mut self, channel: &str, payload: &[u8]) {
        let pattern = self.patterns.iter().find(|pattern| pattern.strip_suffix('*').is_some_and(|prefix| channel.starts_with(prefix))).cloned();
        if !self.channels.contains(channel) && pattern.is_none() {
            return;
        }
        self.next_seq += 1;
        self.inbox.push_back(PubMessage {
            seq: self.next_seq,
            received_ms: 1_700_000_000_000 + self.next_seq,
            pattern: if self.channels.contains(channel) { None } else { pattern },
            channel: channel.to_owned(),
            preview: crate::app::redis_session::preview_of(payload),
            payload: payload.to_vec(),
            truncated: false,
        });
    }
}

fn rp_entry(id: i64, duration_us: i64, command: &str) -> SlowlogEntry {
    SlowlogEntry { id, time_ms: 1_700_000_000_000 + id * 1000, duration_us, command: command.into(), client: Some(format!("10.0.0.{id}:5000")), client_name: (id % 2 == 0).then(|| "worker".to_owned()), node: None }
}

fn rp_server() -> RpState {
    std::sync::Arc::new(std::sync::Mutex::new(RpServer {
        entries: vec![rp_entry(3, 12_000, "KEYS *"), rp_entry(2, 250_000, "SORT mylist BY nosort"), rp_entry(1, 31_000, "SET big \"a long value\"")],
        ..RpServer::default()
    }))
}

struct RpRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    server: RpState,
}

fn rp_rig(cx: &mut TestAppContext) -> RpRig<'_> {
    cx.dispatcher.allow_parking();
    let (app, visual) = redis_scenario_app(cx);
    let server = rp_server();
    let wired = server.clone();
    app.update(visual, |this, _| {
        this.redis_session_injected = Some(std::sync::Arc::new(move || -> Box<dyn RedisSession> {
            wired.lock().unwrap().opened += 1;
            Box::new(RpSession(wired.clone()))
        }) as std::sync::Arc<InjectedRedisSession>);
    });
    RpRig { app, visual, server }
}

const RP: &str = crate::ui_fixture::REDIS_ID;

impl RpRig<'_> {
    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    fn type_into(&mut self, selector: &'static str, text: &str) {
        oa_type(self.visual, selector, text);
    }

    fn menu(&mut self, selector: &'static str) {
        oa_menu_on(&self.app, self.visual, &NavigatorNodeId::Connection { connection: RP.into() }, selector);
    }

    fn tab_count(&self, kind: TabKind) -> usize {
        self.app.read_with(self.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == kind).count())
    }

    fn active(&self) -> (TabKind, String) {
        self.app.read_with(self.visual, |this, _| {
            let tab = this.workspace.active_tab().unwrap();
            (tab.kind, tab.title.clone())
        })
    }

    fn slowlog(&mut self) -> gpui::Entity<SlowlogView> {
        self.app.read_with(self.visual, |this, _| this.redis_slowlogs.values().next().cloned().expect("a Slowlog tab is open"))
    }

    fn pubsub(&mut self) -> gpui::Entity<PubSubView> {
        self.app.read_with(self.visual, |this, _| this.redis_pubsubs.values().next().cloned().expect("a Pub/Sub tab is open"))
    }

    fn sl(&mut self) -> crate::app::redis_slowlog::Snapshot {
        let view = self.slowlog();
        view.read_with(self.visual, |view, cx| view.snapshot(cx))
    }

    fn ps(&mut self) -> crate::app::redis_pubsub::Snapshot {
        let view = self.pubsub();
        view.read_with(self.visual, |view, cx| view.snapshot(cx))
    }

    fn open_slowlog(&mut self) {
        self.menu("connection-menu-redis-slowlog");
        let view = self.slowlog();
        wait_until(self.visual, "the slowlog to be read", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).loading && view.snapshot(cx).error.is_none() && !view.snapshot(cx).header.is_empty()));
        settle(self.visual);
    }

    fn wait_slowlog_idle(&mut self) {
        let view = self.slowlog();
        wait_until(self.visual, "the read to end", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).loading));
        settle(self.visual);
    }

    fn open_pubsub(&mut self) {
        self.menu("connection-menu-redis-pubsub");
    }

    /// Waits until the tab shows `count` rows.
    fn wait_rows(&mut self, count: usize) {
        let view = self.pubsub();
        wait_until(self.visual, "the messages to be listed", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).rows.len() == count));
        settle(self.visual);
    }

    fn subscribe(&mut self, channel: &str) {
        self.type_into("redis-pubsub-channel-input", channel);
        self.click("redis-pubsub-subscribe");
        let server = self.server.clone();
        let channel = channel.to_owned();
        wait_until(self.visual, "the subscription to reach the server", |_| server.lock().unwrap().channels.contains(&channel));
    }

    fn psubscribe(&mut self, pattern: &str) {
        self.type_into("redis-pubsub-pattern-input", pattern);
        self.click("redis-pubsub-psubscribe");
        let server = self.server.clone();
        let pattern = pattern.to_owned();
        wait_until(self.visual, "the pattern to reach the server", |_| server.lock().unwrap().patterns.contains(&pattern));
    }

    fn dialog_open(&mut self, selector: &'static str) -> bool {
        self.visual.debug_bounds(selector).is_some()
    }
}

// ---- Slowlog ---------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_connection_menu_opens_one_slowlog_tab_that_lists_the_log_newest_first_under_a_header_that_says_what_the_server_logs(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    assert_eq!(rig.active(), (TabKind::RedisSlowlog, "Slowlog".to_owned()));
    for selector in ["redis-slowlog-view", "redis-slowlog-title", "redis-slowlog-header", "redis-slowlog-refresh", "redis-slowlog-count", "redis-slowlog-interval", "redis-slowlog-reset", "redis-slowlog-table", "redis-slowlog-cell-0-0"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    let snapshot = rig.sl();
    assert_eq!(snapshot.header, "Logs commands slower than 10000 µs, keeps 128 · 3 entries");
    assert_eq!(snapshot.ids, [3, 2, 1]);
    assert_eq!(snapshot.cells[1], ["2", "250000", "SORT mylist BY nosort", "10.0.0.2:5000", "worker"]);
    assert_eq!(snapshot.count, 128);
    assert_eq!(rig.server.lock().unwrap().counts, [128]);
    // Asking again activates the same tab, on the same session.
    rig.menu("connection-menu-redis-slowlog");
    assert_eq!(rig.tab_count(TabKind::RedisSlowlog), 1);
    assert_eq!(rig.server.lock().unwrap().opened, 1);
    // A connection that is not a Redis server has no tab; the way in says why.
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_redis_slowlog("no-such-connection", window, cx)));
    assert_eq!(rig.tab_count(TabKind::RedisSlowlog), 1);
    assert!(rig.app.read_with(rig.visual, |this, _| this.sidebar.notice.clone()).is_some_and(|text| text.contains("Redis connection")));
}

#[gpui::test]
fn the_palette_commands_open_the_tabs_of_the_connection_selected_in_the_navigator(cx: &mut TestAppContext) {
    let rig = rp_rig(cx);
    rig.app.update(rig.visual, |this, _| this.navigator.select(NavigatorNodeId::Connection { connection: RP.into() }));
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::RedisSlowlog.run(this, window, cx)));
    settle(rig.visual);
    assert_eq!(rig.active().0, TabKind::RedisSlowlog);
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::RedisPubSub.run(this, window, cx)));
    settle(rig.visual);
    assert_eq!(rig.active(), (TabKind::RedisPubSub, "Pub/Sub".to_owned()));
}

#[gpui::test]
fn the_menu_of_a_redis_database_opens_slowlog_and_pubsub(cx: &mut TestAppContext) {
    let rig = rp_rig(cx);
    let database = fixture_db_node();
    oa_menu_on(&rig.app, rig.visual, &database, "redis-menu-slowlog");
    assert_eq!(rig.active().0, TabKind::RedisSlowlog);
    oa_menu_on(&rig.app, rig.visual, &database, "redis-menu-pubsub");
    assert_eq!(rig.active().0, TabKind::RedisPubSub);
    assert_eq!((rig.tab_count(TabKind::RedisSlowlog), rig.tab_count(TabKind::RedisPubSub)), (1, 1));
}

#[gpui::test]
fn an_unknown_threshold_is_said_so_and_an_empty_log_says_it_is_empty(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        state.entries.clear();
        state.summary = Some(SlowlogSummary { len: 0, threshold_us: None, max_len: None });
    }
    rig.open_slowlog();
    assert_eq!(rig.sl().header, "Threshold unknown (CONFIG is not allowed on this server) · 0 entries");
    assert!(rig.visual.debug_bounds("redis-slowlog-empty").is_some(), "the empty state is drawn");
    assert!(rig.sl().ids.is_empty());
}

#[gpui::test]
fn a_failed_read_keeps_the_rows_and_says_why_and_the_next_read_recovers(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    rig.server.lock().unwrap().read_error = Some("NOPERM this user has no permissions to run the 'slowlog' command".into());
    rig.click("redis-slowlog-refresh");
    rig.wait_slowlog_idle();
    assert!(rig.sl().error.is_some_and(|text| text.contains("NOPERM")));
    assert!(rig.visual.debug_bounds("redis-slowlog-error").is_some());
    assert_eq!(rig.sl().ids.len(), 3, "what was read stays");
    rig.server.lock().unwrap().read_error = None;
    rig.click("redis-slowlog-refresh");
    rig.wait_slowlog_idle();
    assert!(rig.sl().error.is_none());
    assert_eq!(rig.server.lock().unwrap().opened, 2, "the session a failed read used was dropped, so the next one connected again");
}

#[gpui::test]
fn a_slowlog_read_that_does_not_return_is_given_up_on_with_a_retry_and_refresh_replaces_it(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    rig.server.lock().unwrap().hold = true;
    rig.click("redis-slowlog-refresh");
    assert!(rig.sl().loading);
    // Nothing answers: the watchdog gives up on the read, says so and offers Retry.
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(11));
    settle(rig.visual);
    let snapshot = rig.sl();
    assert!(!snapshot.loading && snapshot.error.as_deref().is_some_and(|text| text.contains("did not answer")), "{snapshot:?}");
    assert!(rig.visual.debug_bounds("redis-slowlog-retry").is_some());
    assert_eq!(snapshot.ids.len(), 3, "what was read stays");
    // The server is back: Retry reads on a new session.
    rig.server.lock().unwrap().hold = false;
    rig.click("redis-slowlog-retry");
    rig.wait_slowlog_idle();
    assert!(rig.sl().error.is_none() && rig.visual.debug_bounds("redis-slowlog-retry").is_none());
    // A read that is stuck is replaced by Refresh, without waiting for the watchdog.
    rig.server.lock().unwrap().hold = true;
    rig.click("redis-slowlog-refresh");
    assert!(rig.sl().loading);
    rig.server.lock().unwrap().hold = false;
    rig.click("redis-slowlog-refresh");
    rig.wait_slowlog_idle();
    assert!(rig.sl().error.is_none() && !rig.sl().loading);
}

#[gpui::test]
fn the_count_select_changes_how_many_entries_a_read_asks_for(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    rig.click("redis-slowlog-count");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    rig.wait_slowlog_idle();
    assert_eq!(rig.sl().count, 512);
    assert_eq!(rig.server.lock().unwrap().counts, [128, 512]);
    rig.click("redis-slowlog-count");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    rig.wait_slowlog_idle();
    assert_eq!(rig.server.lock().unwrap().counts, [128, 512, 1024]);
}

#[gpui::test]
fn selecting_an_entry_shows_its_whole_command_and_copy_puts_it_on_the_clipboard(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    assert!(rig.visual.debug_bounds("redis-slowlog-detail").is_none(), "nothing is selected yet");
    rig.click("redis-slowlog-cell-2-3");
    assert_eq!(rig.sl().selected, Some(1));
    assert!(rig.visual.debug_bounds("redis-slowlog-detail").is_some());
    rig.click("redis-slowlog-copy");
    assert_eq!(rig.visual.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("SET big \"a long value\""));
    // The selection follows its entry across a read.
    rig.click("redis-slowlog-refresh");
    rig.wait_slowlog_idle();
    assert_eq!(rig.sl().selected, Some(1));
}

#[gpui::test]
fn clicking_the_duration_header_sorts_by_duration_and_again_the_other_way(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    let table = rig.visual.debug_bounds("redis-slowlog-table").expect("the table is drawn");
    // The sort icon at the right end of the Duration header (after the Id of 70 and Time of 160, 120 wide), in the first row of the table.
    let header = gpui::point(table.origin.x + gpui::px(70.0 + 160.0 + 120.0 - 6.0), table.origin.y + gpui::px(12.0));
    rig.visual.simulate_click(header, Default::default());
    settle(rig.visual);
    assert_eq!(rig.sl().ids, [2, 1, 3], "longest first");
    rig.visual.simulate_click(header, Default::default());
    settle(rig.visual);
    assert_eq!(rig.sl().ids, [3, 1, 2], "shortest first");
    rig.visual.simulate_click(header, Default::default());
    settle(rig.visual);
    assert_eq!(rig.sl().ids, [3, 2, 1], "back to the server's order");
}

#[gpui::test]
fn reset_slowlog_asks_first_and_says_how_many_entries_go(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    rig.click("redis-slowlog-reset");
    assert!(rig.dialog_open("redis-slowlog-confirm-command"));
    assert!(rig.visual.debug_bounds("redis-slowlog-confirm-ack").is_none(), "an ordinary connection asks nothing more");
    // Cancel: nothing was sent.
    rig.click("redis-slowlog-confirm-cancel");
    assert!(!rig.dialog_open("redis-slowlog-confirm-command"));
    assert_eq!(rig.server.lock().unwrap().resets, 0);
    // Run: the server's log is emptied and the tab reads it again.
    rig.click("redis-slowlog-reset");
    rig.click("redis-slowlog-confirm-run");
    let server = rig.server.clone();
    wait_until(rig.visual, "the reset to run", |_| server.lock().unwrap().resets == 1);
    rig.wait_slowlog_idle();
    settle(rig.visual);
    assert!(rig.sl().notice.is_some_and(|(text, failed)| !failed && text.contains("3 entries removed")));
    assert!(rig.sl().ids.is_empty());
    assert!(rig.visual.debug_bounds("redis-slowlog-notice").is_some());
}

#[gpui::test]
fn a_failed_reset_says_so_and_a_read_only_connection_cannot_reset_even_with_the_dialog_open(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    rig.server.lock().unwrap().reset_error = Some("NOPERM no permissions".into());
    rig.click("redis-slowlog-reset");
    rig.click("redis-slowlog-confirm-run");
    rig.wait_slowlog_idle();
    let server = rig.server.clone();
    wait_until(rig.visual, "the failure to show", |_| server.lock().unwrap().resets == 0);
    settle(rig.visual);
    assert!(rig.sl().notice.is_some_and(|(text, failed)| failed && text.contains("NOPERM")), "{:?}", rig.sl().notice);
    rig.server.lock().unwrap().reset_error = None;

    // Writable: the dialog opens; the connection turns read-only behind it; Run is refused when pressed.
    rig.click("redis-slowlog-reset");
    assert!(rig.dialog_open("redis-slowlog-confirm-command"));
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, RP, typed(PRODUCTION));
    rig.click("redis-slowlog-confirm-run");
    assert!(!rig.dialog_open("redis-slowlog-confirm-command"), "the dialog closed");
    assert_eq!(rig.server.lock().unwrap().resets, 0, "the gate is read again when Run is pressed");
    assert!(rig.sl().notice.is_some_and(|(text, failed)| failed && text.contains("read-only")));
    // Read-only from the start: the button is disabled and asks nothing.
    assert!(!rig.sl().reset_enabled);
    rig.click("redis-slowlog-reset");
    assert!(!rig.dialog_open("redis-slowlog-confirm-command"));
}

#[gpui::test]
fn a_production_connection_wants_its_confirmation_ticked_before_the_log_is_reset(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    publish_types(&rig.app, rig.visual, false);
    give_profile(&rig.app, rig.visual, RP, typed(PRODUCTION));
    rig.click("redis-slowlog-reset");
    assert!(rig.dialog_open("redis-slowlog-confirm-ack"), "Production asks for a named confirmation");
    // Run is disabled until it is ticked: clicking it sends nothing and the dialog stays.
    rig.click("redis-slowlog-confirm-run");
    assert!(rig.dialog_open("redis-slowlog-confirm-command"));
    assert_eq!(rig.server.lock().unwrap().resets, 0);
    rig.click("redis-slowlog-confirm-ack");
    rig.click("redis-slowlog-confirm-run");
    let server = rig.server.clone();
    wait_until(rig.visual, "the reset to run", |_| server.lock().unwrap().resets == 1);
}

#[gpui::test]
fn the_auto_refresh_clock_reads_again_and_stops_when_the_tab_is_closed(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    assert_eq!((rig.sl().interval, rig.sl().timer_running), (None, false), "off until asked");
    rig.click("redis-slowlog-interval");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    rig.wait_slowlog_idle();
    assert_eq!((rig.sl().interval, rig.sl().timer_running), (Some(2), true));
    let base = rig.server.lock().unwrap().reads;
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_millis(2100));
    settle(rig.visual);
    rig.wait_slowlog_idle();
    assert_eq!(rig.server.lock().unwrap().reads, base + 1, "one read per tick");
    // Closing the tab ends the session and the clock.
    let tab_id = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab_id, cx));
    settle(rig.visual);
    let server = rig.server.clone();
    wait_until(rig.visual, "the session to be let go", |_| server.lock().unwrap().closed >= 1);
    let reads = rig.server.lock().unwrap().reads;
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(10));
    settle(rig.visual);
    assert_eq!(rig.server.lock().unwrap().reads, reads, "nothing reads after the tab is gone");
}

#[gpui::test]
fn an_old_driver_shows_what_it_needs_and_a_button_to_the_driver_manager_and_reads_nothing(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rp_old_driver(&mut rig);
    rig.menu("connection-menu-redis-slowlog");
    settle(rig.visual);
    assert!(rig.sl().needs_driver);
    assert_eq!(rig.server.lock().unwrap().reads, 0, "an old driver is not asked");
    assert!(rig.visual.debug_bounds("redis-slowlog-needs-driver").is_some());
    assert!(rig.visual.debug_bounds("redis-slowlog-table").is_none());
    assert!(!rig.sl().reset_enabled);
    rig.click("redis-slowlog-open-drivers");
    assert_eq!(rig.active().0, TabKind::DriverManager);
}

/// The connection opens again, as a connect that succeeded does: its status, then the reopen hooks.
fn rp_reconnect(rig: &mut RpRig<'_>) {
    rig.app.update(rig.visual, |this, cx| {
        let generation = this.sessions.begin_connect(RP).expect("the connection was closed");
        this.sessions.finish_connect(RP, generation, Ok(()));
        this.rerun_tabs_after_reconnect(RP, cx);
    });
    settle(rig.visual);
}

/// The driver of the Redis connection is the one before the slowlog and Pub/Sub queries.
fn rp_old_driver(rig: &mut RpRig<'_>) {
    let capabilities = engine_driver_api::DriverCapabilities::new("redis", "Redis", vec!["navigator".into(), "query.redis_key".into(), "query.redis_command".into()]);
    rig.app.update(rig.visual, |this, _| {
        this.driver_runtime.capabilities.insert(RP.to_owned(), std::sync::Arc::new(capabilities));
    });
}

#[gpui::test]
fn disconnecting_releases_the_slowlog_session_and_nothing_reads_until_the_connection_is_open_again(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(RP, cx));
    settle(rig.visual);
    let server = rig.server.clone();
    wait_until(rig.visual, "the session to be let go", |_| server.lock().unwrap().closed >= 1);
    assert!(rig.sl().error.is_some_and(|text| text.contains("closed")));
    assert_eq!(rig.sl().ids.len(), 3, "what was read stays on screen");
    let reads = rig.server.lock().unwrap().reads;
    rig.click("redis-slowlog-refresh");
    settle(rig.visual);
    assert_eq!(rig.server.lock().unwrap().reads, reads, "a refresh of a closed connection reads nothing");
    assert_eq!(rig.server.lock().unwrap().opened, 1, "and opens no session");
    rp_reconnect(&mut rig);
    rig.wait_slowlog_idle();
    assert!(rig.sl().error.is_none());
    assert!(rig.server.lock().unwrap().reads > reads);
}

// ---- Pub/Sub ---------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_pubsub_tab_starts_empty_and_a_subscription_shows_up_as_a_chip_and_reaches_the_server(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    assert_eq!(rig.active(), (TabKind::RedisPubSub, "Pub/Sub".to_owned()));
    for selector in ["redis-pubsub-view", "redis-pubsub-title", "redis-pubsub-channel-input", "redis-pubsub-subscribe", "redis-pubsub-pattern-input", "redis-pubsub-psubscribe", "redis-pubsub-pause", "redis-pubsub-clear", "redis-pubsub-filter", "redis-pubsub-publish-channel", "redis-pubsub-publish-message", "redis-pubsub-publish", "redis-pubsub-empty"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(!rig.ps().polling, "no subscription, no polling: an idle tab holds no thread");
    assert!(rig.server.lock().unwrap().polls.is_empty());
    rig.subscribe("news");
    assert_eq!(rig.ps().channels, ["news"]);
    assert!(rig.visual.debug_bounds("redis-pubsub-chip-channel-0").is_some());
    assert_eq!(rig.server.lock().unwrap().polls[0].subscribe, ["news"]);
    // The input emptied; a second tab of the same connection is the same tab.
    rig.menu("connection-menu-redis-pubsub");
    assert_eq!(rig.tab_count(TabKind::RedisPubSub), 1);
    assert_eq!(rig.server.lock().unwrap().opened, 1, "one session polls");
}

#[gpui::test]
fn messages_of_channels_and_patterns_are_listed_in_order_with_their_channel_and_pattern_and_the_x_unsubscribes(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.subscribe("news");
    rig.psubscribe("alerts.*");
    assert_eq!((rig.ps().channels, rig.ps().patterns), (vec!["news".to_owned()], vec!["alerts.*".to_owned()]));
    {
        let mut state = rig.server.lock().unwrap();
        state.deliver("news", b"first");
        state.deliver("alerts.fire", b"{\"level\":3}");
        state.deliver("news", b"third\nline");
        state.deliver("unrelated", b"never delivered");
    }
    rig.wait_rows(3);
    let rows = rig.ps().rows;
    assert_eq!(rows.iter().map(|row| (row.1.as_str(), row.2.clone(), row.3.as_str())).collect::<Vec<_>>(), [("news", None, "first"), ("alerts.fire", Some("alerts.*".to_owned()), "{\"level\":3}"), ("news", None, "third\\nline")]);
    assert!(rig.visual.debug_bounds("redis-pubsub-row-2").is_some(), "the rows are drawn");
    assert!(!rig.ps().polling || rig.server.lock().unwrap().polls.len() > 1, "the loop keeps polling");
    // The × of the channel unsubscribes: the server drops it and later messages do not arrive.
    rig.click("redis-pubsub-unsub-channel-0");
    assert!(rig.ps().channels.is_empty());
    let server = rig.server.clone();
    wait_until(rig.visual, "the unsubscribe to reach the server", |_| !server.lock().unwrap().channels.contains("news"));
    rig.server.lock().unwrap().deliver("news", b"late");
    rig.server.lock().unwrap().deliver("alerts.smoke", b"x");
    rig.wait_rows(4);
    assert_eq!(rig.ps().rows[3].1, "alerts.smoke");
    // The last pattern goes too: the loop ends (nothing left to ask).
    rig.click("redis-pubsub-unsub-pattern-0");
    wait_until(rig.visual, "the loop to end", |_| true);
    let view = rig.pubsub();
    wait_until(rig.visual, "the polling to stop", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).polling));
    assert!(rig.ps().patterns.is_empty());
}

#[gpui::test]
fn pause_holds_new_messages_back_and_counts_them_and_resume_shows_them(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.subscribe("news");
    rig.server.lock().unwrap().deliver("news", b"one");
    rig.wait_rows(1);
    rig.click("redis-pubsub-pause");
    assert!(rig.ps().paused);
    {
        let mut state = rig.server.lock().unwrap();
        state.deliver("news", b"two");
        state.deliver("news", b"three");
    }
    let view = rig.pubsub();
    wait_until(rig.visual, "the messages to be held back", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).held_back == 2));
    settle(rig.visual);
    assert_eq!(rig.ps().rows.len(), 1, "the list stays as it was");
    assert!(rig.visual.debug_bounds("redis-pubsub-count").is_some());
    rig.click("redis-pubsub-pause");
    assert!(!rig.ps().paused);
    rig.wait_rows(3);
    assert_eq!(rig.ps().held_back, 0);
    // Clear empties the list; what comes later is shown.
    rig.click("redis-pubsub-clear");
    assert!(rig.ps().rows.is_empty());
    rig.server.lock().unwrap().deliver("news", b"four");
    rig.wait_rows(1);
    assert_eq!(rig.ps().rows[0].3, "four");
}

#[gpui::test]
fn the_filter_narrows_the_list_by_channel_and_payload_without_asking_the_server(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.subscribe("news");
    rig.subscribe("orders");
    {
        let mut state = rig.server.lock().unwrap();
        state.deliver("news", b"Goal scored");
        state.deliver("orders", b"{\"id\":7}");
        state.deliver("news", b"weather");
    }
    rig.wait_rows(3);
    let polls = rig.server.lock().unwrap().polls.len();
    rig.type_into("redis-pubsub-filter", "GOAL");
    assert_eq!(rig.ps().rows.iter().map(|row| row.3.clone()).collect::<Vec<_>>(), ["Goal scored"]);
    rig.type_into("redis-pubsub-filter", "orders");
    assert_eq!(rig.ps().rows.len(), 1);
    // A message that arrives later is matched as it comes.
    rig.server.lock().unwrap().deliver("orders", b"{\"id\":8}");
    let view = rig.pubsub();
    wait_until(rig.visual, "the new message to match", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).rows.len() == 2));
    rig.type_into("redis-pubsub-filter", "nothing like it");
    assert!(rig.ps().rows.is_empty());
    assert!(rig.server.lock().unwrap().polls.len() >= polls);
    assert_eq!(rig.ps().held, 4, "the messages are all still held");
}

#[gpui::test]
fn selecting_a_message_shows_its_payload_pretty_printed_when_it_is_json_and_copy_copies_it(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.subscribe("news");
    rig.server.lock().unwrap().deliver("news", b"{\"a\":1,\"b\":[true]}");
    rig.wait_rows(1);
    assert!(rig.visual.debug_bounds("redis-pubsub-detail").is_none());
    rig.click("redis-pubsub-row-0");
    assert_eq!(rig.ps().selected, Some(1));
    assert!(rig.visual.debug_bounds("redis-pubsub-payload").is_some());
    rig.click("redis-pubsub-copy");
    let copied = rig.visual.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
    assert!(copied.contains("\n") && copied.contains("\"a\": 1"), "{copied:?}");
    // Clicking the row again leaves the selection.
    rig.click("redis-pubsub-row-0");
    assert_eq!(rig.ps().selected, None);
}

#[gpui::test]
fn publish_sends_the_message_and_says_how_many_subscribers_got_it(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.server.lock().unwrap().receivers = 2;
    rig.open_pubsub();
    // Without a channel nothing is sent.
    rig.click("redis-pubsub-publish");
    assert!(rig.ps().publish_notice.is_some_and(|(text, failed)| failed && text.contains("channel")));
    assert!(rig.server.lock().unwrap().published.is_empty());
    rig.type_into("redis-pubsub-publish-channel", "news");
    rig.type_into("redis-pubsub-publish-message", "hello \"there\"");
    rig.click("redis-pubsub-publish");
    let server = rig.server.clone();
    wait_until(rig.visual, "the publish to reach the server", |_| !server.lock().unwrap().published.is_empty());
    settle(rig.visual);
    assert_eq!(rig.server.lock().unwrap().published, [("news".to_owned(), "hello \"there\"".to_owned())]);
    assert!(rig.ps().publish_notice.is_some_and(|(text, failed)| !failed && text == "Delivered to 2 subscribers"));
    assert!(rig.visual.debug_bounds("redis-pubsub-publish-result").is_some());
    // A failure says so.
    rig.server.lock().unwrap().publish_error = Some("NOPERM no permissions".into());
    rig.click("redis-pubsub-publish");
    let view = rig.pubsub();
    wait_until(rig.visual, "the failure to show", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).publish_notice.is_some_and(|(text, failed)| failed && text.contains("NOPERM"))));
}

#[gpui::test]
fn secondary_enter_in_the_message_box_publishes(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.type_into("redis-pubsub-publish-channel", "news");
    rig.type_into("redis-pubsub-publish-message", "by keyboard");
    rig.visual.simulate_keystrokes("secondary-enter");
    settle(rig.visual);
    let server = rig.server.clone();
    wait_until(rig.visual, "the publish to reach the server", |_| !server.lock().unwrap().published.is_empty());
    assert_eq!(rig.server.lock().unwrap().published[0].1, "by keyboard");
}

#[gpui::test]
fn a_read_only_connection_cannot_publish_and_a_production_one_wants_its_confirmation_ticked(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.type_into("redis-pubsub-publish-channel", "news");
    rig.type_into("redis-pubsub-publish-message", "careful");
    // Production, not read-only: a dialog asks, and Publish stays disabled until the box is ticked.
    publish_types(&rig.app, rig.visual, false);
    give_profile(&rig.app, rig.visual, RP, typed(PRODUCTION));
    rig.click("redis-pubsub-publish");
    assert!(rig.dialog_open("redis-pubsub-confirm-ack"));
    rig.click("redis-pubsub-confirm-run");
    assert!(rig.dialog_open("redis-pubsub-confirm-ack"), "not ticked: the dialog stays");
    assert!(rig.server.lock().unwrap().published.is_empty());
    rig.click("redis-pubsub-confirm-cancel");
    assert!(rig.server.lock().unwrap().published.is_empty(), "Cancel sends nothing");
    rig.click("redis-pubsub-publish");
    rig.click("redis-pubsub-confirm-ack");
    rig.click("redis-pubsub-confirm-run");
    let server = rig.server.clone();
    wait_until(rig.visual, "the publish to reach the server", |_| !server.lock().unwrap().published.is_empty());
    // The connection turns read-only behind an open dialog: Publish is refused when pressed, and says why.
    rig.server.lock().unwrap().published.clear();
    rig.click("redis-pubsub-publish");
    assert!(rig.dialog_open("redis-pubsub-confirm-ack"));
    rig.click("redis-pubsub-confirm-ack");
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, RP, ConnectionProfile::default());
    give_profile(&rig.app, rig.visual, RP, typed(PRODUCTION));
    rig.click("redis-pubsub-confirm-run");
    assert!(!rig.dialog_open("redis-pubsub-confirm-ack"), "the dialog closed");
    assert!(rig.ps().publish_notice.is_some_and(|(text, failed)| failed && text.contains("read-only")));
    assert!(rig.server.lock().unwrap().published.is_empty(), "the gate is read again when Run is pressed");
    // Read-only from the start: the button is disabled, says why, and asks nothing.
    assert!(rig.visual.debug_bounds("redis-pubsub-read-only").is_some());
    rig.click("redis-pubsub-publish");
    assert!(!rig.dialog_open("redis-pubsub-confirm-ack"), "a read-only connection does not ask");
    assert!(rig.server.lock().unwrap().published.is_empty());
}

#[gpui::test]
fn a_burst_past_the_cap_keeps_the_newest_ten_thousand_says_how_many_went_and_draws_only_the_rows_in_view(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.subscribe("flood");
    {
        let mut state = rig.server.lock().unwrap();
        for n in 0..10_050 {
            state.deliver("flood", format!("m{n}").as_bytes());
        }
    }
    let view = rig.pubsub();
    wait_until(rig.visual, "the burst to be taken in", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).dropped == 50));
    settle(rig.visual);
    let snapshot = rig.ps();
    assert_eq!((snapshot.rows.len(), snapshot.held), (10_000, 10_000));
    assert_eq!(snapshot.rows[0].3, "m50", "the oldest fifty went");
    let dropped = rig.visual.debug_bounds("redis-pubsub-dropped").expect("the note is drawn");
    assert!(dropped.size.width > gpui::px(0.0));
    assert!(rig.visual.debug_bounds("redis-pubsub-row-0").is_some() || rig.visual.debug_bounds("redis-pubsub-row-9999").is_some(), "rows in view are drawn");
    assert!(rig.visual.debug_bounds("redis-pubsub-row-5000").is_none(), "a row far out of view is not built");
}

#[gpui::test]
fn a_failed_poll_stops_the_loop_says_why_and_retry_sends_every_subscription_to_a_new_session(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.subscribe("news");
    rig.psubscribe("alerts.*");
    rig.server.lock().unwrap().poll_error = Some("ERR the subscription connection was reset".into());
    let view = rig.pubsub();
    wait_until(rig.visual, "the failure to show", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).error.is_some()));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("redis-pubsub-error").is_some());
    let polls = rig.server.lock().unwrap().polls.len();
    // The loop stopped: no more polls while the error stands.
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(2));
    settle(rig.visual);
    assert_eq!(rig.server.lock().unwrap().polls.len(), polls);
    // Retry: a new session, and the whole wanted set goes to it.
    {
        let mut state = rig.server.lock().unwrap();
        state.poll_error = None;
        state.channels.clear();
        state.patterns.clear();
    }
    rig.click("redis-pubsub-retry");
    let server = rig.server.clone();
    wait_until(rig.visual, "the subscriptions to be sent again", |_| {
        let state = server.lock().unwrap();
        state.channels.contains("news") && state.patterns.contains("alerts.*")
    });
    assert!(rig.ps().error.is_none());
    assert_eq!(rig.server.lock().unwrap().opened, 2, "the failed poll's session was dropped");
}

#[gpui::test]
fn closing_the_tab_ends_the_session_and_the_loop_and_so_does_disconnecting(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.subscribe("news");
    rig.server.lock().unwrap().receivers = 1;
    // Disconnect: the session goes, the loop ends, the list stays, and a reopen subscribes again on a new session.
    rig.server.lock().unwrap().deliver("news", b"before");
    rig.wait_rows(1);
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(RP, cx));
    settle(rig.visual);
    let (server, view) = (rig.server.clone(), rig.pubsub());
    // A poll that was on its way when the connection closed may open a session of its own before it sees the close
    // (the view lets that one go too): wait until it is over, so what is counted below is what the reopen does.
    wait_until(rig.visual, "the session and any poll in flight to be let go", |visual| {
        let state = server.lock().unwrap();
        state.closed >= 1 && state.closed == state.opened && !view.read_with(visual, |view, cx| view.snapshot(cx).polling)
    });
    // The tab's session is let go when the view drops, which a handle here would hold back.
    drop(view);
    assert!(rig.ps().error.is_some_and(|text| text.contains("closed")));
    assert_eq!(rig.ps().rows.len(), 1, "what arrived stays on screen");
    let polls = rig.server.lock().unwrap().polls.len();
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(2));
    settle(rig.visual);
    assert_eq!(rig.server.lock().unwrap().polls.len(), polls, "nothing polls while the connection is closed");
    rig.server.lock().unwrap().channels.clear();
    let before = rig.server.lock().unwrap().opened;
    rp_reconnect(&mut rig);
    let server = rig.server.clone();
    wait_until(rig.visual, "the subscription to be sent to a new session", |_| server.lock().unwrap().channels.contains("news"));
    assert_eq!(rig.server.lock().unwrap().opened, before + 1, "one new session");
    // Closing the tab: the session goes and nothing polls again.
    let tab_id = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    let closed = rig.server.lock().unwrap().closed;
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab_id, cx));
    settle(rig.visual);
    let server = rig.server.clone();
    wait_until(rig.visual, "the new session to be let go", |_| server.lock().unwrap().closed > closed);
    let polls = rig.server.lock().unwrap().polls.len();
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_secs(2));
    settle(rig.visual);
    assert_eq!(rig.server.lock().unwrap().polls.len(), polls);
    assert!(rig.app.read_with(rig.visual, |this, _| this.redis_pubsubs.is_empty()));
}

#[gpui::test]
fn with_an_old_driver_the_tab_says_what_it_needs_and_cannot_subscribe_but_publish_still_works(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.server.lock().unwrap().receivers = 3;
    rp_old_driver(&mut rig);
    rig.open_pubsub();
    assert!(rig.ps().needs_driver);
    assert!(rig.visual.debug_bounds("redis-pubsub-needs-driver").is_some());
    // Subscribe is disabled: typing and clicking changes nothing and polls nothing.
    rig.type_into("redis-pubsub-channel-input", "news");
    rig.click("redis-pubsub-subscribe");
    assert!(rig.ps().channels.is_empty());
    assert!(rig.server.lock().unwrap().polls.is_empty());
    // Publish goes through the console route and works.
    rig.type_into("redis-pubsub-publish-channel", "news");
    rig.type_into("redis-pubsub-publish-message", "still works");
    rig.click("redis-pubsub-publish");
    let server = rig.server.clone();
    wait_until(rig.visual, "the publish to reach the server", |_| !server.lock().unwrap().published.is_empty());
    let view = rig.pubsub();
    wait_until(rig.visual, "the result to show", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).publish_notice.is_some_and(|(text, _)| text == "Delivered to 3 subscribers")));
    rig.click("redis-pubsub-open-drivers");
    assert_eq!(rig.active().0, TabKind::DriverManager);
}

/// The connection is open again on `server` (another one, when it was edited meanwhile): later sessions are its.
fn rp_reconnect_to(rig: &mut RpRig<'_>, server: &RpState) {
    let wired = server.clone();
    rig.app.update(rig.visual, |this, _| {
        this.redis_session_injected = Some(std::sync::Arc::new(move || -> Box<dyn RedisSession> {
            wired.lock().unwrap().opened += 1;
            Box::new(RpSession(wired.clone()))
        }) as std::sync::Arc<InjectedRedisSession>);
    });
    rig.server = server.clone();
    rp_reconnect(rig);
}

#[gpui::test]
fn a_slowlog_reopened_with_a_read_in_flight_reads_and_resets_the_new_server(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_slowlog();
    let old = rig.server.clone();
    old.lock().unwrap().hold = true;
    rig.click("redis-slowlog-refresh");
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(RP, cx));
    settle(rig.visual);
    let new = rp_server();
    new.lock().unwrap().entries = vec![rp_entry(7, 1_000, "PING")];
    rp_reconnect_to(&mut rig, &new);
    rig.wait_slowlog_idle();
    assert_eq!(rig.sl().ids, [7], "the new server is read while the old read still waits");
    old.lock().unwrap().hold = false;
    let closed = old.clone();
    wait_until(rig.visual, "the old session to be let go", |_| closed.lock().unwrap().closed == 1);
    settle(rig.visual);
    assert_eq!(rig.sl().ids, [7]);
    rig.click("redis-slowlog-reset");
    rig.click("redis-slowlog-confirm-run");
    let server = new.clone();
    wait_until(rig.visual, "the reset", |_| server.lock().unwrap().resets == 1);
    assert_eq!(old.lock().unwrap().resets, 0, "the old server is not reset");
}

#[gpui::test]
fn a_pubsub_tab_reopened_with_a_poll_in_flight_polls_the_new_server_and_publishes_to_it(cx: &mut TestAppContext) {
    let mut rig = rp_rig(cx);
    rig.open_pubsub();
    rig.subscribe("news");
    let old = rig.server.clone();
    let polls = old.lock().unwrap().polls.len();
    old.lock().unwrap().hold = true;
    let server = old.clone();
    wait_until(rig.visual, "a poll to be in flight", |_| server.lock().unwrap().polls.len() > polls);
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(RP, cx));
    settle(rig.visual);
    let new = rp_server();
    new.lock().unwrap().receivers = 1;
    rp_reconnect_to(&mut rig, &new);
    let server = new.clone();
    wait_until(rig.visual, "the new server to be polled", |_| server.lock().unwrap().channels.contains("news"));
    old.lock().unwrap().deliver("news", b"from the old server");
    old.lock().unwrap().hold = false;
    let closed = old.clone();
    wait_until(rig.visual, "the old session to be let go", |_| closed.lock().unwrap().closed == 1);
    new.lock().unwrap().deliver("news", b"from the new server");
    rig.wait_rows(1);
    assert_eq!(rig.ps().rows[0].3, "from the new server");
    rig.type_into("redis-pubsub-publish-channel", "news");
    rig.type_into("redis-pubsub-publish-message", "hello");
    rig.click("redis-pubsub-publish");
    let server = new.clone();
    wait_until(rig.visual, "the publish", |_| server.lock().unwrap().published.len() == 1);
    assert!(old.lock().unwrap().published.is_empty(), "the old server is not published to");
}
