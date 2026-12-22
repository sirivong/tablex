// Live verification of the NATS integration of the app, through the REAL driver (built from this tree), the app's own connect path and
// the real tabs. What the app shows and changes is checked by a second route: the `nats` command line tool (the `nats-box` image).
// `#[ignore]`d: it needs two JetStream servers of its own (never real ones), and a `nats-box` container on the host's network:
//
//   docker run -d --name tablex-live-nats-a -p 127.0.0.1:63100:4222 nats:2 -js
//   docker run -d --name tablex-live-nats-b -p 127.0.0.1:63101:4222 nats:2 -js
//   docker run -d --name tablex-live-nats-box --network host natsio/nats-box sleep infinity
//   TABLEX_TEST_NATS_URI=nats://127.0.0.1:63100  TABLEX_TEST_NATS_URI_B=nats://127.0.0.1:63101
//   TABLEX_TEST_NATS_BOX=tablex-live-nats-box
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_nats
//
// The `..._signs_in_...` tests need the servers of `rust-engine/crates/dbengine-nats/tests/live-secure-servers.sh`, which prints
// TABLEX_TEST_NATS_SECURE_DIR (its certificates, seed and credentials file) and a TABLEX_TEST_NATS_BOX that has them at `/certs`.
//
// Every stream, bucket and store the tests make is named `cf_lvn_<random>...`, and is removed again, pass or fail.

const LV_NATS: &str = "dbengine-nats";

/// The `nats` tool against one server: the second route.
#[derive(Clone)]
struct LvNatsCli {
    container: String,
    url: String,
    /// The options that sign the tool in, where the server asks for more than the URL holds.
    login: Vec<String>,
}

impl LvNatsCli {
    fn try_run(&self, args: &[&str]) -> Result<String, String> {
        let mut all = vec!["nats", "-s", self.url.as_str()];
        all.extend(self.login.iter().map(String::as_str));
        all.extend_from_slice(args);
        lv_docker(&self.container, &all, None)
    }

    fn run(&self, args: &[&str]) -> String {
        self.try_run(args).unwrap_or_else(|error| panic!("nats {args:?}: {error}"))
    }

    fn lines(&self, args: &[&str]) -> Vec<String> {
        let mut lines: Vec<String> = self.run(args).lines().map(|line| line.trim().to_owned()).filter(|line| !line.is_empty()).collect();
        lines.sort();
        lines
    }

    /// The streams that are no bucket's and no store's (`nats stream ls` lists those `KV_` and `OBJ_` streams too).
    fn streams(&self) -> Vec<String> {
        self.lines(&["stream", "ls", "-n"]).into_iter().filter(|name| !name.starts_with("KV_") && !name.starts_with("OBJ_")).collect()
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        serde_json::from_str(&self.run(args)).unwrap_or_else(|error| panic!("nats {args:?}: {error}"))
    }

    /// The payload of message `seq` of a stream.
    fn message(&self, stream: &str, seq: u64) -> (String, String) {
        use base64::Engine as _;
        let got = self.json(&["stream", "get", stream, &seq.to_string(), "-j"]);
        let data = base64::engine::general_purpose::STANDARD.decode(got["data"].as_str().unwrap_or_default()).unwrap();
        (got["subject"].as_str().unwrap().to_owned(), String::from_utf8(data).unwrap())
    }

    fn kv_get(&self, bucket: &str, key: &str) -> Result<String, String> {
        self.try_run(&["kv", "get", bucket, key, "--raw"])
    }

    fn stream_messages(&self, stream: &str) -> u64 {
        self.json(&["stream", "info", stream, "-j"])["state"]["messages"].as_u64().unwrap()
    }

    /// Writes `bytes` to `path` in the tool's container.
    fn write_file(&self, path: &str, bytes: &[u8]) {
        lv_docker(&self.container, &["sh", "-c", &format!("cat > {path}")], Some(bytes)).unwrap();
    }

    /// The bytes of an object, read by the tool.
    fn object(&self, store: &str, name: &str) -> Vec<u8> {
        let path = format!("/tmp/{}", uuid::Uuid::new_v4());
        self.run(&["object", "get", store, name, "-O", &path, "--no-progress", "-f"]);
        let encoded = lv_docker(&self.container, &["sh", "-c", &format!("base64 {path} | tr -d '\\n'; rm {path}")], None).unwrap();
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.decode(encoded.trim()).unwrap()
    }
}

/// Removes the streams, buckets and stores a test made, on success and on a panic alike.
struct LvNatsCleanup(Vec<LvNatsCli>, Vec<String>);

impl Drop for LvNatsCleanup {
    fn drop(&mut self) {
        for cli in &self.0 {
            for name in &self.1 {
                let _ = cli.try_run(&["stream", "rm", name, "-f"]);
                let _ = cli.try_run(&["kv", "del", name, "-f"]);
                let _ = cli.try_run(&["object", "rm", name, "-f"]);
            }
        }
    }
}

fn lv_nats_env() -> Option<(String, LvNatsCli)> {
    let uri = vc_uri("TABLEX_TEST_NATS_URI")?;
    let container = vc_uri("TABLEX_TEST_NATS_BOX")?;
    Some((uri.clone(), LvNatsCli { container, url: uri, login: Vec::new() }))
}

struct LvNats<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    key: String,
    _store: LvStore,
    _driver: DriverCopy,
}

fn lv_nats_rig<'a>(cx: &'a mut TestAppContext, uri: &str) -> LvNats<'a> {
    let LvApp { app, visual, key, store, driver } = lv_install(cx, ConnectionKind::Nats, LV_NATS, uri);
    lv_click_connect(&app, visual, &key);
    lv_wait_connected(&app, visual, &key);
    LvNats { app, visual, key, _store: store, _driver: driver }
}

impl LvNats<'_> {
    fn click(&mut self, selector: &'static str) {
        click_debug_button(self.visual, selector);
        settle(self.visual);
    }

    fn type_into(&mut self, selector: &'static str, text: &str) {
        oa_type(self.visual, selector, text);
    }

    fn wait_shown(&mut self, selector: &'static str) {
        lv_wait(self.visual, selector, |visual| {
            settle(visual);
            visual.debug_bounds(selector).is_some()
        });
    }

    /// The child of `parent` in the tree that reads `label`.
    fn child(&mut self, parent: &NavigatorNodeId, label: &str) -> NavigatorNodeId {
        lv_child_rows(&self.app, self.visual, parent)
            .into_iter()
            .find(|row| row.label == label)
            .unwrap_or_else(|| panic!("no {label} under {parent:?}: {:?}", lv_labels(&self.app, self.visual, parent)))
            .id
    }

    /// The names under a group of the tree (`Streams`, `Key-Value`, `Object Stores`).
    fn listed(&mut self, group: &str) -> Vec<String> {
        let root = connection_node(&self.key);
        lv_expand(&self.app, self.visual, &root);
        let node = self.child(&root, group);
        lv_expand(&self.app, self.visual, &node);
        lv_labels(&self.app, self.visual, &node)
    }

    /// A click on a row of the tree that opens a tab (a stream, a bucket, a store).
    fn open_item(&mut self, group: &str, name: &str, key: &str) {
        self.listed(group);
        let root = connection_node(&self.key);
        let node = self.child(&root, group);
        let item = self.child(&node, name);
        click_node_part(&self.app, self.visual, &item, "sidebar-row");
        self.wait_tab(key);
    }

    fn wait_tab(&mut self, key: &str) {
        let (app, key) = (self.app.clone(), key.to_owned());
        lv_wait(self.visual, "the tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == key)));
    }

    fn activate(&mut self, key: &str) {
        let key_of = key.to_owned();
        let tab = self.app.read_with(self.visual, |this, _| this.workspace.tabs().iter().find(|tab| tab.collection == key_of).map(|tab| tab.id)).unwrap_or_else(|| panic!("a tab {key}"));
        self.app.update(self.visual, |this, cx| this.activate_tab_ui(tab, cx));
        settle(self.visual);
    }

    fn view(&self) -> gpui::Entity<crate::app::nats::NatsView> {
        self.app.read_with(self.visual, |this, _| {
            let tab = this.workspace.active_tab().unwrap().id;
            match this.nats_tabs.get(&tab) {
                Some(crate::app::nats::NatsTab::Browse(view)) => view.clone(),
                _ => panic!("the active tab is a NATS browser"),
            }
        })
    }

    fn subscribe_view(&self) -> gpui::Entity<crate::app::nats::SubscribeView> {
        self.app.read_with(self.visual, |this, _| {
            let tab = this.workspace.active_tab().unwrap().id;
            match this.nats_tabs.get(&tab) {
                Some(crate::app::nats::NatsTab::Subscribe(view)) => view.clone(),
                _ => panic!("the active tab is the NATS subscriber"),
            }
        })
    }

    fn snapshot(&self) -> crate::app::nats::Snapshot {
        self.view().read_with(self.visual, |view, _| view.snapshot())
    }

    /// Waits until the tab's read is done and `ready` holds of what it shows.
    fn wait(&mut self, label: &str, ready: impl Fn(&crate::app::nats::Snapshot) -> bool) -> crate::app::nats::Snapshot {
        let view = self.view();
        let start = std::time::Instant::now();
        loop {
            settle(self.visual);
            let snapshot = view.read_with(self.visual, |view, _| view.snapshot());
            if !snapshot.loading && ready(&snapshot) {
                return snapshot;
            }
            if start.elapsed() > std::time::Duration::from_secs(30) {
                panic!("timed out waiting for {label}: error {:?}, notice {:?}, {} rows, first {:?}", snapshot.error, snapshot.notice, snapshot.rows.len(), snapshot.rows.first());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// The text of column `name` of row `row`.
    fn cell(snapshot: &crate::app::nats::Snapshot, row: usize, name: &str) -> String {
        let at = snapshot.columns.iter().position(|column| column == name).unwrap_or_else(|| panic!("{name} in {:?}", snapshot.columns));
        snapshot.rows[row][at].clone()
    }

    fn column(snapshot: &crate::app::nats::Snapshot, name: &str) -> Vec<String> {
        (0..snapshot.rows.len()).map(|row| Self::cell(snapshot, row, name)).collect()
    }

    /// Clicks the first cell of the row whose `column` reads `value`.
    fn select(&mut self, column: &str, value: &str) -> usize {
        let snapshot = self.snapshot();
        let row = (0..snapshot.rows.len()).find(|row| Self::cell(&snapshot, *row, column) == value).unwrap_or_else(|| panic!("no row with {column} = {value}"));
        let selector: &'static str = Box::leak(format!("nats-cell-{row}-0").into_boxed_str());
        self.click(selector);
        self.wait("the selection", |snapshot| snapshot.selected == Some(row));
        row
    }

    fn more(&mut self, item: &'static str) {
        self.click("nats-more");
        self.click(item);
    }

    /// Answers the confirmation that is open.
    fn confirm(&mut self) {
        self.wait_shown("redis-confirm");
        self.click("redis-form-ok");
    }

    /// Reads the pane again until `ready` (the server applies some changes after it answered).
    fn refresh_until(&mut self, label: &str, ready: impl Fn(&crate::app::nats::Snapshot) -> bool) -> crate::app::nats::Snapshot {
        self.click("nats-refresh");
        self.wait(label, ready)
    }

    fn notice(&mut self, label: &str, failed: bool) -> String {
        self.wait(label, move |snapshot| snapshot.notice.as_ref().is_some_and(|notice| notice.1 == failed)).notice.unwrap().0
    }

    fn open_subscribe(&mut self, group: &str) {
        let root = connection_node(&self.key);
        lv_expand(&self.app, self.visual, &root);
        let node = self.child(&root, group);
        let index = self.app.read_with(self.visual, |this, _| this.navigator.visible_index(&node)).unwrap();
        right_click_row(self.visual, index);
        settle(self.visual);
        // The menu of a group: New..., Subscribe.
        self.visual.simulate_keystrokes("down down enter");
        settle(self.visual);
        self.wait_tab("subscribe:");
    }

    fn wait_messages(&mut self, label: &str, ready: impl Fn(&[(i64, String, String)]) -> bool) -> Vec<(i64, String, String)> {
        let view = self.subscribe_view();
        let start = std::time::Instant::now();
        loop {
            settle(self.visual);
            let snapshot = view.read_with(self.visual, |view, _| view.snapshot());
            if ready(&snapshot.shown) {
                return snapshot.shown;
            }
            if start.elapsed() > std::time::Duration::from_secs(30) {
                panic!("timed out waiting for {label}: {:?}, error {:?}", snapshot.shown, snapshot.error);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Publishes to the subscription until a message arrives: the subscription is on the server once one does.
    fn wait_subscribed(&mut self, cli: &LvNatsCli, subject: &str, marker: &str) {
        let view = self.subscribe_view();
        let start = std::time::Instant::now();
        loop {
            cli.run(&["pub", subject, marker]);
            for _ in 0..30 {
                settle(self.visual);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if view.read_with(self.visual, |view, _| view.snapshot().shown.iter().any(|row| row.2 == marker)) {
                return;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(30), "nothing arrives on {subject}: {:?}", view.read_with(self.visual, |view, _| view.snapshot()));
        }
    }

    fn publish(&mut self, subject: &str, data: &str) {
        self.click("nats-publish");
        self.wait_shown("redis-form");
        self.type_into("redis-field-0", subject);
        self.type_into("redis-field-2", data);
        self.click("redis-form-ok");
    }
}

fn lvn_seed_stream(cli: &LvNatsCli, stream: &str, count: u32) {
    cli.run(&["stream", "add", stream, "--subjects", &format!("{stream}.*"), "--defaults"]);
    cli.run(&["pub", &format!("{stream}.new"), "msg-{{Count}}", "--count", &count.to_string()]);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI and TABLEX_TEST_NATS_BOX (a JetStream server of its own)"]
fn live_verify_nats_browses_the_tree_and_pages_through_a_stream(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_nats_env() else { return };
    let name = vc_name("cf_lvn");
    let (stream, bucket, store) = (format!("{name}_stream"), format!("{name}_kv"), format!("{name}_obj"));
    let _cleanup = LvNatsCleanup(vec![cli.clone()], vec![stream.clone(), bucket.clone(), store.clone()]);
    lvn_seed_stream(&cli, &stream, 250);
    cli.run(&["pub", &format!("{stream}.paid"), "{\"id\":251,\"items\":[1,2]}", "-H", "X-Trace:abc"]);
    cli.run(&["consumer", "add", &stream, "worker", "--pull", "--deliver", "all", "--ack", "explicit", "--defaults"]);
    cli.run(&["consumer", "next", &stream, "worker", "--count", "10", "--ack"]);
    cli.run(&["kv", "add", &bucket]);
    cli.run(&["object", "add", &store]);

    let mut rig = lv_nats_rig(cx, &uri);
    let root = connection_node(&rig.key);
    lv_expand(&rig.app, rig.visual, &root);
    assert_eq!(lv_labels(&rig.app, rig.visual, &root), ["Key-Value", "Object Stores", "Server", "Streams"]);
    let (streams, buckets, stores) = (rig.listed("Streams"), rig.listed("Key-Value"), rig.listed("Object Stores"));
    assert_eq!(streams, cli.streams(), "streams");
    assert_eq!(buckets, cli.lines(&["kv", "ls", "-n"]), "buckets");
    assert_eq!(stores, cli.lines(&["object", "ls", "-n"]), "stores");
    eprintln!("EVIDENCE tree: streams {streams:?}, kv {buckets:?}, object stores {stores:?} (CLI agrees)");

    // The stream's tab: the newest page, older, newer, a start and a filter.
    rig.open_item("Streams", &stream, &format!("stream:{stream}"));
    let seqs = |from: u64, to: u64| (from..=to).map(|seq| seq.to_string()).collect::<Vec<_>>();
    let page = rig.wait("the newest page", |s| s.rows.len() == 100);
    assert_eq!(LvNats::column(&page, "seq"), seqs(152, 251));
    assert_eq!(LvNats::cell(&page, 99, "subject"), format!("{stream}.paid"));
    assert_eq!(LvNats::cell(&page, 0, "data"), cli.message(&stream, 152).1);
    assert!(LvNats::cell(&page, 99, "headers").contains("X-Trace") && LvNats::cell(&page, 99, "headers").contains("abc"));
    eprintln!("EVIDENCE newest page 152..251");
    rig.click("nats-older");
    let page = rig.wait("the page before", |s| s.rows.first().is_some_and(|r| r[0] == "52"));
    assert_eq!(LvNats::column(&page, "seq"), seqs(52, 151));
    rig.click("nats-older");
    let page = rig.wait("the oldest page", |s| s.rows.first().is_some_and(|r| r[0] == "1"));
    assert_eq!(LvNats::column(&page, "seq"), seqs(1, 51));
    assert_eq!(LvNats::cell(&page, 0, "data"), "msg-1");
    rig.click("nats-newer");
    let page = rig.wait("the page after", |s| s.rows.first().is_some_and(|r| r[0] == "52"));
    assert_eq!(LvNats::column(&page, "seq"), seqs(52, 151));
    eprintln!("EVIDENCE Older -> 52..151, 1..51; Newer -> 52..151");
    // Back to the newest page first (see `..._the_start_box_after_newer...` for what Newer leaves behind).
    rig.click("nats-refresh");
    rig.wait("the newest again", |s| s.rows.last().is_some_and(|r| r[0] == "251"));
    // From sequence: two rows down in the dropdown (newest, oldest, sequence).
    rig.click("nats-start");
    rig.visual.simulate_keystrokes("down down enter");
    settle(rig.visual);
    rig.type_into("nats-start-value", "200");
    rig.click("nats-refresh");
    let page = rig.wait("from 200", |s| s.rows.first().is_some_and(|r| r[0] == "200"));
    assert_eq!(LvNats::column(&page, "seq"), seqs(200, 251));
    rig.type_into("nats-start-value", "1");
    rig.type_into("nats-subject", &format!("{stream}.paid"));
    rig.click("nats-refresh");
    let page = rig.wait("the filter", |s| s.rows.len() == 1);
    assert_eq!(LvNats::column(&page, "seq"), ["251"]);
    // Its detail, pretty-printed JSON, against `nats stream get`.
    rig.select("seq", "251");
    let detail = rig.snapshot().detail.expect("a detail");
    let (subject, data) = cli.message(&stream, 251);
    assert_eq!(subject, format!("{stream}.paid"));
    assert_eq!(serde_json::from_str::<serde_json::Value>(&detail.value).unwrap(), serde_json::from_str::<serde_json::Value>(&data).unwrap());
    assert!(detail.json, "{detail:?}");
    eprintln!("EVIDENCE message 251 equals `nats stream get`");
    eprintln!("EVIDENCE from sequence 200 -> 200..251; subject filter -> 251 only");

    // Its consumers, against `nats consumer info`.
    rig.click("nats-pane-nats.consumers");
    let page = rig.wait("the consumers", |s| s.rows.len() == 1 && s.columns.iter().any(|c| c == "name"));
    let info = cli.json(&["consumer", "info", &stream, "worker", "-j"]);
    assert_eq!(LvNats::cell(&page, 0, "name"), "worker");
    eprintln!("EVIDENCE consumer row {:?} = {:?}; CLI num_pending {} delivered {}", page.columns, page.rows[0], info["num_pending"], info["delivered"]["stream_seq"]);
    assert_eq!(info["num_pending"], 241);
    let pending = page.columns.iter().position(|column| column.contains("pending") && !column.contains("ack")).unwrap_or_else(|| panic!("{:?}", page.columns));
    assert_eq!(page.rows[0][pending], "241");
    rig.click("nats-pane-nats.stream_info");
    let page = rig.wait("the stream's info", |s| !s.rows.is_empty() && s.columns.iter().any(|c| c == "value"));
    assert!(page.rows.iter().any(|r| r.iter().any(|c| c == "messages") && r.iter().any(|c| c == "251")), "{:?}", page.rows);
    eprintln!("EVIDENCE info pane says 251 messages (CLI {})", cli.stream_messages(&stream));
    assert_eq!(rig.snapshot().error, None);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI and TABLEX_TEST_NATS_BOX (a JetStream server of its own)"]
fn live_verify_nats_kv_gets_puts_refuses_a_revision_conflict_and_deletes(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_nats_env() else { return };
    let bucket = format!("{}_kv", vc_name("cf_lvn"));
    let _cleanup = LvNatsCleanup(vec![cli.clone()], vec![bucket.clone()]);
    cli.run(&["kv", "add", &bucket, "--history", "10"]);
    cli.run(&["kv", "put", &bucket, "app.name", "tablex"]);
    cli.run(&["kv", "put", &bucket, "app.theme", "dark"]);

    let mut rig = lv_nats_rig(cx, &uri);
    rig.open_item("Key-Value", &bucket, &format!("bucket:{bucket}"));
    let page = rig.wait("the keys", |s| s.rows.len() == 2);
    assert_eq!(LvNats::column(&page, "key"), ["app.name", "app.theme"]);
    assert_eq!(LvNats::column(&page, "value"), ["tablex", "dark"]);

    // Get.
    rig.select("key", "app.theme");
    assert_eq!(rig.snapshot().detail.map(|d| d.value), Some(cli.kv_get(&bucket, "app.theme").unwrap().trim_end().to_owned()));
    // Put a new key.
    rig.click("nats-put-key");
    rig.wait_shown("redis-form");
    rig.type_into("redis-field-0", "app.lang");
    rig.type_into("redis-field-1", "vi");
    rig.click("redis-form-ok");
    rig.wait("the new key", |s| s.rows.len() == 3);
    assert_eq!(cli.kv_get(&bucket, "app.lang").unwrap().trim_end(), "vi");
    eprintln!("EVIDENCE get app.theme = CLI; put app.lang = vi read back by CLI");
    // Edit in the detail and save.
    rig.select("key", "app.theme");
    rig.type_into("nats-detail-value", "light");
    rig.click("nats-save-value");
    let said = rig.notice("the save", false);
    assert_eq!(cli.kv_get(&bucket, "app.theme").unwrap().trim_end(), "light", "{said}");
    rig.wait("the list shows it", |s| s.rows.iter().any(|r| r[0] == "app.theme" && r[1] == "light"));
    eprintln!("EVIDENCE save: {said}; CLI reads light");
    // A revision conflict: another client writes between the read and the save.
    rig.select("key", "app.theme");
    cli.run(&["kv", "put", &bucket, "app.theme", "by-someone-else"]);
    rig.type_into("nats-detail-value", "mine");
    rig.click("nats-save-value");
    let said = rig.notice("the conflict", true);
    assert_eq!(cli.kv_get(&bucket, "app.theme").unwrap().trim_end(), "by-someone-else", "{said}");
    let draft = rig.view().read_with(rig.visual, |view, cx| view.value_edit(cx));
    eprintln!("EVIDENCE revision conflict: notice `{said}`; CLI keeps by-someone-else; the typed text kept: {draft:?}");
    // History of the key.
    rig.refresh_until("the other value", |s| s.rows.iter().any(|r| r[1] == "by-someone-else"));
    rig.select("key", "app.theme");
    rig.click("nats-key-history");
    let history = rig.wait("the history", |s| s.rows.len() == 3);
    let mut values = LvNats::column(&history, "value");
    values.sort();
    assert_eq!(values, ["by-someone-else", "dark", "light"]);
    rig.click("nats-pane-nats.kv_keys");
    rig.wait("the keys again", |s| s.rows.len() == 3);
    // Delete.
    rig.select("key", "app.lang");
    rig.more("nats-delete-key");
    rig.wait_shown("redis-confirm");
    assert_eq!(cli.kv_get(&bucket, "app.lang").unwrap().trim_end(), "vi", "nothing before the answer");
    rig.confirm();
    let said = rig.notice("the delete", false);
    rig.wait("the key to leave", |s| s.rows.len() == 2);
    assert!(cli.kv_get(&bucket, "app.lang").is_err_and(|error| error.contains("key not found")));
    eprintln!("EVIDENCE delete: {said}; CLI: key not found");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI and TABLEX_TEST_NATS_BOX (a JetStream server of its own)"]
fn live_verify_nats_object_store_lists_uploads_and_downloads(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_nats_env() else { return };
    let store = format!("{}_obj", vc_name("cf_lvn"));
    let _cleanup = LvNatsCleanup(vec![cli.clone()], vec![store.clone()]);
    cli.run(&["object", "add", &store]);
    let seeded: Vec<u8> = (0..300_000u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let path = format!("/tmp/{store}.seed");
    cli.write_file(&path, &seeded);
    cli.run(&["object", "put", &store, &path, "--name", "seeded.bin", "--no-progress"]);
    let folder = std::env::temp_dir().join(&store);
    std::fs::create_dir_all(&folder).unwrap();
    let uploaded: Vec<u8> = (0..1_500_000u32).map(|n| (n.wrapping_mul(40_503) >> 7) as u8).collect();
    let source = folder.join("upload.bin");
    std::fs::write(&source, &uploaded).unwrap();

    let mut rig = lv_nats_rig(cx, &uri);
    rig.open_item("Object Stores", &store, &format!("store:{store}"));
    let page = rig.wait("the objects", |s| s.rows.len() == 1);
    assert_eq!(LvNats::cell(&page, 0, "name"), "seeded.bin");
    eprintln!("EVIDENCE list: {:?} {:?}", page.columns, page.rows[0]);
    assert_eq!(LvNats::cell(&page, 0, "size"), "300000");

    // Upload: the file picker answers, the form proposes the file's name.
    rig.click("nats-upload");
    lv_wait(rig.visual, "the file picker", |visual| visual.did_prompt_for_paths());
    let picked = source.clone();
    rig.visual.cx.simulate_path_prompt_response(move |_| Some(vec![picked]));
    rig.wait_shown("redis-form");
    rig.click("redis-form-ok");
    let page = rig.wait("the upload", |s| s.rows.len() == 2);
    assert!(LvNats::column(&page, "name").contains(&"upload.bin".to_owned()));
    assert_eq!(cli.object(&store, "upload.bin"), uploaded, "the CLI reads back the uploaded bytes");
    eprintln!("EVIDENCE upload of 1500000 bytes: CLI get returns identical bytes; notice {:?}", rig.snapshot().notice);

    // Download what the CLI put.
    rig.select("name", "seeded.bin");
    let destination = folder.join("downloaded.bin");
    rig.click("nats-download");
    let chosen = destination.clone();
    rig.visual.simulate_new_path_selection(move |_| Some(chosen.clone()));
    let said = rig.wait("the download", |s| s.notice.as_ref().is_some_and(|(text, failed)| !failed && text.contains("downloaded.bin") && !text.starts_with("Downloading"))).notice.unwrap().0;
    assert_eq!(std::fs::read(&destination).unwrap(), seeded, "the downloaded bytes are the CLI's");
    eprintln!("EVIDENCE download: `{said}`; 300000 identical bytes");
    let _ = std::fs::remove_dir_all(&folder);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI and TABLEX_TEST_NATS_BOX (a JetStream server of its own)"]
fn live_verify_nats_the_start_box_after_newer_shows_as_soon_as_from_sequence_is_picked(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_nats_env() else { return };
    let stream = format!("{}_stream", vc_name("cf_lvn"));
    let _cleanup = LvNatsCleanup(vec![cli.clone()], vec![stream.clone()]);
    lvn_seed_stream(&cli, &stream, 250);
    let mut rig = lv_nats_rig(cx, &uri);
    rig.open_item("Streams", &stream, &format!("stream:{stream}"));
    rig.wait("the newest page", |s| s.rows.len() == 100);
    rig.click("nats-older");
    rig.wait("the page before", |s| s.rows.first().is_some_and(|r| r[0] == "51"));
    rig.click("nats-newer");
    rig.wait("the page after", |s| s.rows.first().is_some_and(|r| r[0] == "151"));
    rig.click("nats-start");
    rig.visual.simulate_keystrokes("down down enter");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("nats-start-value").is_some(), "From sequence is picked: the box for the sequence is there");
}

/// The Go clients (the `nats` tool among them) leave `mtime` zero in an object's record: its time is that of the record's message.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI and TABLEX_TEST_NATS_BOX (a JetStream server of its own)"]
fn live_verify_nats_an_object_written_by_the_nats_tool_shows_when_it_was_written(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_nats_env() else { return };
    let store = format!("{}_obj", vc_name("cf_lvn"));
    let _cleanup = LvNatsCleanup(vec![cli.clone()], vec![store.clone()]);
    cli.run(&["object", "add", &store]);
    let path = format!("/tmp/{store}.seed");
    cli.write_file(&path, b"object bytes");
    cli.run(&["object", "put", &store, &path, "--name", "o.txt", "--no-progress"]);
    let said = cli.run(&["object", "info", &store, "o.txt"]);

    let mut rig = lv_nats_rig(cx, &uri);
    rig.open_item("Object Stores", &store, &format!("store:{store}"));
    let page = rig.wait("the objects", |s| s.rows.len() == 1);
    let shown = LvNats::cell(&page, 0, "modified");
    let written = said.lines().find(|line| line.contains("Modification Time")).unwrap_or_default().trim().to_owned();
    eprintln!("EVIDENCE modified shown `{shown}`; CLI `{written}`");
    let year = written.split_whitespace().nth(2).and_then(|date| date.split('-').next()).unwrap_or_default().to_owned();
    assert!(!year.is_empty() && shown.starts_with(&year), "the app shows `{shown}`, the tool says `{written}`");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI and TABLEX_TEST_NATS_BOX (a JetStream server of its own)"]
fn live_verify_nats_subscribe_receives_and_publish_reaches_the_server(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_nats_env() else { return };
    let name = vc_name("cf_lvn");
    let stream = format!("{name}_stream");
    let _cleanup = LvNatsCleanup(vec![cli.clone()], vec![stream.clone()]);
    lvn_seed_stream(&cli, &stream, 2);

    let mut rig = lv_nats_rig(cx, &uri);
    rig.open_subscribe("Streams");
    rig.type_into("nats-sub-subject-input", &format!("{name}.>"));
    rig.click("nats-sub-subscribe");
    rig.wait_subscribed(&cli, &format!("{name}.live"), "are-you-there");
    cli.run(&["pub", &format!("{name}.live.one"), "from the CLI"]);
    let shown = rig.wait_messages("the CLI's message", |rows| rows.iter().any(|row| row.2 == "from the CLI"));
    let got = shown.iter().find(|row| row.2 == "from the CLI").unwrap();
    assert_eq!(got.1, format!("{name}.live.one"));
    eprintln!("EVIDENCE subscribe tab received `{}` on {}", got.2, got.1);

    // Publish from the app to a subject the tab listens on, and to the stream.
    rig.open_item("Streams", &stream, &format!("stream:{stream}"));
    rig.wait("the messages", |s| s.rows.len() == 2);
    rig.publish(&format!("{name}.live.two"), "from the app");
    rig.notice("the publish", false);
    rig.activate("subscribe:");
    rig.wait_messages("the app's own publish", |rows| rows.iter().any(|row| row.1 == format!("{name}.live.two") && row.2 == "from the app"));
    rig.activate(&format!("stream:{stream}"));
    rig.publish(&format!("{stream}.new"), "stored by the app");
    rig.notice("the publish", false);
    rig.wait("the stored message", |s| s.rows.len() == 3);
    assert_eq!(cli.message(&stream, 3), (format!("{stream}.new"), "stored by the app".to_owned()));
    eprintln!("EVIDENCE app publish reached the subscriber and stream seq 3 (CLI)");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI and TABLEX_TEST_NATS_BOX (a JetStream server of its own)"]
fn live_verify_nats_a_read_only_connection_refuses_the_changes(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_nats_env() else { return };
    let name = vc_name("cf_lvn");
    let (stream, bucket, store) = (format!("{name}_stream"), format!("{name}_kv"), format!("{name}_obj"));
    let _cleanup = LvNatsCleanup(vec![cli.clone()], vec![stream.clone(), bucket.clone(), store.clone()]);
    lvn_seed_stream(&cli, &stream, 3);
    cli.run(&["kv", "add", &bucket]);
    cli.run(&["kv", "put", &bucket, "k", "v"]);
    cli.run(&["object", "add", &store]);
    let path = format!("/tmp/{store}.seed");
    cli.write_file(&path, b"object bytes");
    cli.run(&["object", "put", &store, &path, "--name", "o.txt", "--no-progress"]);

    let mut rig = lv_nats_rig(cx, &uri);
    publish_types(&rig.app, rig.visual, true);
    let key = rig.key.clone();
    give_profile(&rig.app, rig.visual, &key, typed(PRODUCTION));
    let refused = |rig: &mut LvNats<'_>, what: &str| {
        let said = rig.notice("the refusal", true);
        assert!(said.contains("read-only"), "{what}: {said}");
        assert!(rig.visual.debug_bounds("redis-confirm").is_none(), "{what}");
        eprintln!("EVIDENCE read-only refused {what}: {said}");
        let view = rig.view();
        rig.visual.update(|_, cx| view.update(cx, |view, cx| view.say(String::new(), false, cx)));
        settle(rig.visual);
    };

    rig.open_item("Streams", &stream, &format!("stream:{stream}"));
    rig.wait("the messages", |s| s.rows.len() == 3);
    rig.publish(&format!("{stream}.new"), "no");
    refused(&mut rig, "publish");
    rig.select("seq", "2");
    rig.more("nats-delete-message");
    refused(&mut rig, "delete message");
    rig.click("nats-pane-nats.stream_info");
    rig.wait("the info", |s| !s.rows.is_empty() && s.columns.iter().any(|c| c == "value"));
    rig.more("nats-delete-stream");
    refused(&mut rig, "delete stream");

    rig.open_item("Key-Value", &bucket, &format!("bucket:{bucket}"));
    rig.wait("the keys", |s| s.rows.len() == 1);
    rig.select("key", "k");
    rig.type_into("nats-detail-value", "changed");
    rig.click("nats-save-value");
    refused(&mut rig, "save value");
    rig.more("nats-delete-key");
    refused(&mut rig, "delete key");

    rig.open_item("Object Stores", &store, &format!("store:{store}"));
    rig.wait("the objects", |s| s.rows.len() == 1);
    rig.select("name", "o.txt");
    rig.more("nats-delete-object");
    refused(&mut rig, "delete object");

    // A queue group takes messages from its workers: a change too.
    rig.open_subscribe("Streams");
    rig.type_into("nats-sub-subject-input", &format!("{name}.jobs"));
    rig.type_into("nats-sub-queue-input", "workers");
    rig.click("nats-sub-subscribe");
    rig.wait_shown("nats-sub-refused");
    eprintln!("EVIDENCE read-only refused a queue subscription");

    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(cli.stream_messages(&stream), 3);
    assert_eq!(cli.kv_get(&bucket, "k").unwrap().trim_end(), "v");
    assert_eq!(cli.object(&store, "o.txt"), b"object bytes");
    eprintln!("EVIDENCE CLI: stream still 3 messages, key = v, object unchanged");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI, TABLEX_TEST_NATS_URI_B and TABLEX_TEST_NATS_BOX (two JetStream servers of their own)"]
fn live_verify_nats_an_edited_host_shows_the_second_server_everywhere(cx: &mut TestAppContext) {
    let (Some((uri, a)), Some(uri_b)) = (lv_nats_env(), vc_uri("TABLEX_TEST_NATS_URI_B")) else { return };
    let b = LvNatsCli { container: a.container.clone(), url: uri_b.clone(), login: Vec::new() };
    let name = vc_name("cf_lvn");
    let (stream, bucket, store) = (format!("{name}_stream"), format!("{name}_kv"), format!("{name}_obj"));
    let (only_a, only_b) = (format!("{name}_only_a"), format!("{name}_only_b"));
    let _cleanup = LvNatsCleanup(vec![a.clone(), b.clone()], vec![stream.clone(), bucket.clone(), store.clone(), only_a.clone(), only_b.clone()]);
    // The same names on both servers, with different content.
    for (cli, tag, only, count) in [(&a, "from-a", &only_a, 3u32), (&b, "from-b", &only_b, 2)] {
        cli.run(&["stream", "add", &stream, "--subjects", &format!("{stream}.*"), "--defaults"]);
        cli.run(&["pub", &format!("{stream}.new"), &format!("{tag}-{{{{Count}}}}"), "--count", &count.to_string()]);
        cli.run(&["stream", "add", only, "--subjects", &format!("{only}.*"), "--defaults"]);
        cli.run(&["kv", "add", &bucket]);
        cli.run(&["kv", "put", &bucket, "where", tag]);
        cli.run(&["object", "add", &store]);
        let path = format!("/tmp/{store}.{tag}");
        cli.write_file(&path, tag.as_bytes());
        cli.run(&["object", "put", &store, &path, "--name", &format!("{tag}.txt"), "--no-progress"]);
    }

    let mut rig = lv_nats_rig(cx, &uri);
    assert_eq!(rig.listed("Streams"), a.streams());
    let stream_tab = format!("stream:{stream}");
    let bucket_tab = format!("bucket:{bucket}");
    let store_tab = format!("store:{store}");
    rig.open_item("Streams", &stream, &stream_tab);
    rig.wait("A's messages", |s| s.rows.len() == 3);
    rig.open_item("Key-Value", &bucket, &bucket_tab);
    rig.wait("A's key", |s| s.rows.len() == 1 && s.rows[0][1] == "from-a");
    rig.open_item("Object Stores", &store, &store_tab);
    rig.wait("A's object", |s| s.rows.len() == 1);
    rig.open_subscribe("Streams");
    rig.type_into("nats-sub-subject-input", &format!("{name}.live"));
    rig.click("nats-sub-subscribe");
    rig.wait_subscribed(&a, &format!("{name}.live"), "hello-a");

    // Disconnect, edit the URL in the connection dialog, connect again.
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    assert_eq!(lv_status(&rig.app, rig.visual, &key), ConnectionStatus::Disconnected);
    let saved = rig.app.read_with(rig.visual, |this, _| this.saved_connections.iter().find(|saved| saved.matches_id(&key)).cloned().unwrap());
    rig.app.update_in(rig.visual, |this, window, cx| this.open_connection_dialog(Some(saved), window, cx));
    settle(rig.visual);
    tls_type(rig.visual, "connection-config-url", &uri_b);
    rig.click("connection-save");
    let edited = rig.app.read_with(rig.visual, |this, _| this.saved_connections.iter().find(|saved| saved.matches_id(&key)).map(|saved| saved.uri.clone()).unwrap());
    assert!(edited.contains(uri_b.trim_start_matches("nats://")), "{edited}");
    lv_click_connect(&rig.app, rig.visual, &key);
    lv_wait_connected(&rig.app, rig.visual, &key);

    let listed = rig.listed("Streams");
    assert_eq!(listed, b.streams(), "the tree lists B");
    assert!(listed.contains(&only_b) && !listed.contains(&only_a), "{listed:?}");
    assert_eq!(rig.listed("Key-Value"), b.lines(&["kv", "ls", "-n"]));
    assert_eq!(rig.listed("Object Stores"), b.lines(&["object", "ls", "-n"]));
    rig.activate(&stream_tab);
    let page = rig.wait("B's messages", |s| s.rows.len() == 2);
    assert_eq!(LvNats::column(&page, "data"), ["from-b-1", "from-b-2"]);
    rig.activate(&bucket_tab);
    let page = rig.wait("B's key", |s| s.rows.len() == 1);
    assert_eq!(LvNats::column(&page, "value"), ["from-b"]);
    rig.activate(&store_tab);
    let page = rig.wait("B's object", |s| s.rows.len() == 1);
    assert_eq!(LvNats::column(&page, "name"), ["from-b.txt"]);
    eprintln!("EVIDENCE after the edit: tree, stream, bucket and store tabs show B");
    rig.activate("subscribe:");
    rig.wait_subscribed(&b, &format!("{name}.live"), "hello-b");
    a.run(&["pub", &format!("{name}.live"), "late-from-a"]);
    b.run(&["pub", &format!("{name}.live"), "after-b"]);
    let shown = rig.wait_messages("B's message", |rows| rows.iter().any(|row| row.2 == "after-b"));
    assert!(!shown.iter().any(|row| row.2 == "late-from-a"), "{shown:?}");
    eprintln!("EVIDENCE subscribe tab receives from B and not from A: {:?}", shown.iter().map(|row| row.2.clone()).collect::<Vec<_>>());
    // A change goes to B only.
    rig.activate(&bucket_tab);
    rig.select("key", "where");
    rig.type_into("nats-detail-value", "written-after-edit");
    rig.click("nats-save-value");
    rig.notice("the save", false);
    assert_eq!(b.kv_get(&bucket, "where").unwrap().trim_end(), "written-after-edit");
    assert_eq!(a.kv_get(&bucket, "where").unwrap().trim_end(), "from-a");
    rig.activate(&stream_tab);
    rig.publish(&format!("{stream}.new"), "published-after-edit");
    rig.notice("the publish", false);
    assert_eq!((a.stream_messages(&stream), b.stream_messages(&stream)), (3, 3));
    eprintln!("EVIDENCE save and publish landed on B only (CLI on both servers)");
}

// ---- signing in ------------------------------------------------------------------------------------------------------------

/// The folder of certificates and secrets of the secured servers, and the container of the tool.
fn lvn_secure_env() -> Option<(String, String)> {
    Some((vc_uri("TABLEX_TEST_NATS_SECURE_DIR")?, vc_uri("TABLEX_TEST_NATS_BOX")?))
}

/// The connection is one that works: the tree lists what the tool made, the stream shows its messages, and a publish of the app is
/// read back by the tool.
fn lvn_works(rig: &mut LvNats<'_>, cli: &LvNatsCli) {
    let stream = format!("{}_stream", vc_name("cf_lvn"));
    let _cleanup = LvNatsCleanup(vec![cli.clone()], vec![stream.clone()]);
    lvn_seed_stream(cli, &stream, 2);
    assert_eq!(rig.listed("Streams"), cli.streams());
    rig.open_item("Streams", &stream, &format!("stream:{stream}"));
    rig.wait("the messages", |s| s.rows.len() == 2);
    rig.publish(&format!("{stream}.new"), "from the app");
    rig.notice("the publish", false);
    rig.wait("the stored message", |s| s.rows.len() == 3);
    assert_eq!(cli.message(&stream, 3), (format!("{stream}.new"), "from the app".to_owned()));
}

/// Signs in to `uri` with a secret that is asked for (the `wrong` one is refused first), and works with the connection.
fn lvn_signs_in_with_a_secret(cx: &mut TestAppContext, uri: &str, wrong: &str, secret: &str, cli: LvNatsCli) {
    let LvApp { app, visual, key, store, driver } = lv_install(cx, ConnectionKind::Nats, LV_NATS, uri);
    lv_sign_in(&app, visual, &key, wrong, secret, "auth");
    let mut rig = LvNats { app, visual, key, _store: store, _driver: driver };
    lvn_works(&mut rig, &cli);
    eprintln!("EVIDENCE signed in, tree, browse, publish read back by CLI");
}

fn lvn_fails(cx: &mut TestAppContext, uri: &str, wanted: &str) {
    let LvApp { app, visual, key, store: _store, driver: _driver } = lv_install(cx, ConnectionKind::Nats, LV_NATS, uri);
    lv_click_connect(&app, visual, &key);
    let message = lv_wait_failed(&app, visual, &key);
    eprintln!("EVIDENCE refused: {message}");
    assert!(message.to_lowercase().contains(wanted), "{message}");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_SECURE_DIR and TABLEX_TEST_NATS_BOX (live-secure-servers.sh)"]
fn live_verify_nats_signs_in_with_a_user_and_password(cx: &mut TestAppContext) {
    let Some((_, container)) = lvn_secure_env() else { return };
    let cli = LvNatsCli { container, url: "nats://alice:s3cret@127.0.0.1:63110".into(), login: vec![] };
    lvn_signs_in_with_a_secret(cx, "nats://alice@127.0.0.1:63110?auth=password", "wrong-needle-91", "s3cret", cli);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_SECURE_DIR and TABLEX_TEST_NATS_BOX (live-secure-servers.sh)"]
fn live_verify_nats_signs_in_with_a_token(cx: &mut TestAppContext) {
    let Some((_, container)) = lvn_secure_env() else { return };
    let cli = LvNatsCli { container, url: "nats://tok3n@127.0.0.1:63111".into(), login: vec![] };
    lvn_signs_in_with_a_secret(cx, "nats://127.0.0.1:63111?auth=token", "wrong-needle-91", "tok3n", cli);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_SECURE_DIR and TABLEX_TEST_NATS_BOX (live-secure-servers.sh)"]
fn live_verify_nats_signs_in_with_an_nkey(cx: &mut TestAppContext) {
    let Some((dir, container)) = lvn_secure_env() else { return };
    let seed = std::fs::read_to_string(format!("{dir}/nkey.seed")).unwrap().trim().to_owned();
    // A seed of somebody the server does not know.
    let stranger = lv_docker(&container, &["nk", "-gen", "user"], None).unwrap().trim().to_owned();
    let cli = LvNatsCli { container, url: "nats://127.0.0.1:63112".into(), login: vec!["--nkey".into(), "/certs/nkey.seed".into()] };
    lvn_signs_in_with_a_secret(cx, "nats://127.0.0.1:63112?auth=nkey", &stranger, &seed, cli);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_SECURE_DIR and TABLEX_TEST_NATS_BOX (live-secure-servers.sh)"]
fn live_verify_nats_signs_in_with_a_credentials_file(cx: &mut TestAppContext) {
    let Some((dir, container)) = lvn_secure_env() else { return };
    let cli = LvNatsCli { container, url: "nats://127.0.0.1:63113".into(), login: vec!["--creds".into(), "/certs/user.creds".into()] };
    let mut rig = lv_nats_rig(cx, &format!("nats://127.0.0.1:63113?auth=creds&creds={dir}/user.creds"));
    lvn_works(&mut rig, &cli);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_SECURE_DIR and TABLEX_TEST_NATS_BOX (live-secure-servers.sh)"]
fn live_verify_nats_signs_in_over_tls(cx: &mut TestAppContext) {
    let Some((dir, container)) = lvn_secure_env() else { return };
    let cli = LvNatsCli { container, url: "tls://alice:s3cret@localhost:63114".into(), login: vec!["--tlsca".into(), "/certs/ca.pem".into()] };
    lvn_signs_in_with_a_secret(cx, &format!("nats://alice@localhost:63114?auth=password&secure=true&ca_cert={dir}/ca.pem"), "wrong-needle-91", "s3cret", cli);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_SECURE_DIR and TABLEX_TEST_NATS_BOX (live-secure-servers.sh)"]
fn live_verify_nats_signs_in_with_a_client_certificate(cx: &mut TestAppContext) {
    let Some((dir, container)) = lvn_secure_env() else { return };
    let login = ["--tlsca", "/certs/ca.pem", "--tlscert", "/certs/client.pem", "--tlskey", "/certs/client.key"].map(String::from).to_vec();
    let cli = LvNatsCli { container, url: "tls://localhost:63115".into(), login };
    let mut rig = lv_nats_rig(cx, &format!("nats://localhost:63115?secure=true&ca_cert={dir}/ca.pem&client_cert={dir}/client.pem&client_key={dir}/client.key"));
    lvn_works(&mut rig, &cli);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_SECURE_DIR and TABLEX_TEST_NATS_BOX (live-secure-servers.sh)"]
fn live_verify_nats_signs_in_nowhere_with_a_certificate_authority_it_does_not_know(cx: &mut TestAppContext) {
    let Some(_) = lvn_secure_env() else { return };
    lvn_fails(cx, "nats://localhost:63115?secure=true", "certificate");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_SECURE_DIR and TABLEX_TEST_NATS_BOX (live-secure-servers.sh)"]
fn live_verify_nats_signs_in_nowhere_without_the_client_certificate_the_server_requires(cx: &mut TestAppContext) {
    let Some((dir, _)) = lvn_secure_env() else { return };
    lvn_fails(cx, &format!("nats://localhost:63115?secure=true&ca_cert={dir}/ca.pem"), "certificate");
}

// ---- what a user makes and removes -----------------------------------------------------------------------------------------

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI and TABLEX_TEST_NATS_BOX (a JetStream server of its own)"]
fn live_verify_nats_creates_and_deletes_a_stream_a_consumer_a_bucket_and_a_store(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_nats_env() else { return };
    let name = vc_name("cf_lvn");
    let (stream, bucket, store) = (format!("{name}_stream"), format!("{name}_kv"), format!("{name}_obj"));
    let _cleanup = LvNatsCleanup(vec![cli.clone()], vec![stream.clone(), bucket.clone(), store.clone()]);
    let mut rig = lv_nats_rig(cx, &uri);
    lvn_open_server(&mut rig);

    rig.more("nats-new-stream");
    rig.wait_shown("redis-form");
    rig.type_into("redis-field-0", &format!("{{\"name\": \"{stream}\", \"subjects\": [\"{stream}.*\"]}}"));
    rig.click("redis-form-ok");
    rig.notice("the stream", false);
    assert!(cli.streams().contains(&stream));
    rig.more("nats-new-bucket");
    rig.wait_shown("redis-form");
    rig.type_into("redis-field-0", &bucket);
    rig.type_into("redis-field-1", "5");
    rig.click("redis-form-ok");
    lvn_until("the bucket", &mut rig, || cli.lines(&["kv", "ls", "-n"]).contains(&bucket));
    assert_eq!(cli.json(&["stream", "info", &format!("KV_{bucket}"), "-j"])["config"]["max_msgs_per_subject"], 5, "its history");
    rig.more("nats-new-store");
    rig.wait_shown("redis-form");
    rig.type_into("redis-field-0", &store);
    rig.click("redis-form-ok");
    lvn_until("the store", &mut rig, || cli.lines(&["object", "ls", "-n"]).contains(&store));
    eprintln!("EVIDENCE made a stream, a bucket and a store (CLI agrees)");

    // The tree shows them without a reconnect, and each opens.
    rig.open_item("Streams", &stream, &format!("stream:{stream}"));
    rig.click("nats-pane-nats.consumers");
    rig.wait("the consumers", |s| s.rows.is_empty());
    rig.click("nats-new-consumer");
    rig.wait_shown("redis-form");
    rig.type_into("redis-field-0", "worker");
    rig.click("redis-form-ok");
    rig.wait("the consumer", |s| s.rows.len() == 1);
    assert_eq!(cli.json(&["consumer", "info", &stream, "worker", "-j"])["config"]["durable_name"], "worker");
    rig.select("name", "worker");
    rig.more("nats-delete-consumer");
    rig.confirm();
    rig.wait("no consumer", |s| s.rows.is_empty());
    assert!(cli.try_run(&["consumer", "info", &stream, "worker", "-j"]).is_err());
    eprintln!("EVIDENCE made and deleted a consumer (CLI agrees)");

    rig.click("nats-pane-nats.stream_info");
    rig.wait("the stream's info", |s| !s.rows.is_empty());
    rig.more("nats-delete-stream");
    rig.confirm();
    lvn_until("the stream to go", &mut rig, || !cli.streams().contains(&stream));
    rig.open_item("Key-Value", &bucket, &format!("bucket:{bucket}"));
    rig.more("nats-delete-bucket");
    rig.confirm();
    lvn_until("the bucket to go", &mut rig, || !cli.lines(&["kv", "ls", "-n"]).contains(&bucket));
    rig.open_item("Object Stores", &store, &format!("store:{store}"));
    rig.more("nats-delete-store");
    rig.confirm();
    lvn_until("the store to go", &mut rig, || !cli.lines(&["object", "ls", "-n"]).contains(&store));
    eprintln!("EVIDENCE deleted the stream, the bucket and the store (CLI agrees)");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_NATS_URI and TABLEX_TEST_NATS_BOX (a JetStream server of its own)"]
fn live_verify_nats_a_request_gets_the_reply_of_a_service(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_nats_env() else { return };
    let subject = format!("{}.svc", vc_name("cf_lvn"));
    let mut service = std::process::Command::new("docker")
        .args(["exec", &cli.container, "timeout", "60", "nats", "-s", &cli.url, "reply", &subject, "pong to {{Request}}"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while !cli.try_run(&["request", &subject, "ready", "--timeout", "1s", "--raw"]).is_ok_and(|reply| reply.contains("pong to ready")) {
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "the service answers");
    }
    let mut rig = lv_nats_rig(cx, &uri);
    lvn_open_server(&mut rig);
    let ask = |rig: &mut LvNats<'_>, subject: &str| {
        rig.click("nats-request");
        rig.wait_shown("redis-form");
        rig.type_into("redis-field-0", subject);
        rig.type_into("redis-field-2", "ping");
        rig.click("redis-form-ok");
    };
    ask(&mut rig, &subject);
    let page = rig.wait("the reply", |s| s.pane == crate::app::nats::Pane::Reply && s.rows.len() == 1);
    assert_eq!(LvNats::cell(&page, 0, "data"), "pong to ping");
    let _ = service.kill();
    let _ = service.wait();
    // Nobody listens on another subject: the app says so.
    ask(&mut rig, &format!("{subject}.nobody"));
    let failed = rig.wait("no reply", |s| s.error.is_some() || s.notice.as_ref().is_some_and(|notice| notice.1));
    eprintln!("EVIDENCE request -> `pong to ping`; nobody there -> {:?} {:?}", failed.error, failed.notice);
}

/// The tab of the server itself.
fn lvn_open_server(rig: &mut LvNats<'_>) {
    let root = connection_node(&rig.key);
    lv_expand(&rig.app, rig.visual, &root);
    let node = rig.child(&root, "Server");
    click_node_part(&rig.app, rig.visual, &node, "sidebar-row");
    settle(rig.visual);
    rig.wait("the server", |s| !s.rows.is_empty());
}

fn lvn_until(label: &str, rig: &mut LvNats<'_>, ready: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !ready() {
        settle(rig.visual);
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "timed out waiting for {label}: {:?}", rig.snapshot());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    settle(rig.visual);
}
