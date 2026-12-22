// Live verification of the Kafka integration of the app, through the REAL driver (built from this tree), the app's own connect path and
// the real UI. What the app shows is checked by a second route: Kafka's command line tools inside the broker's container.
// `#[ignore]`d: it needs brokers of its own that may create and delete topics and groups (never a real cluster). The driver's
// `rust-engine/crates/dbengine-kafka/tests/live-brokers.sh` starts them.
//
//   TABLEX_TEST_KAFKA_URI=kafka://127.0.0.1:64000  TABLEX_TEST_KAFKA_CONTAINER=tablex-live-kafka-plain
//   TABLEX_TEST_KAFKA_SASL_URI='kafka://alice@localhost:64011/?sasl=scram-sha-256&tls=true&ca_cert=/path/ca.pem'
//   TABLEX_TEST_KAFKA_SASL_CONTAINER=tablex-live-kafka-secure  TABLEX_TEST_KAFKA_SASL_PASSWORD=<password>
//   (also with `sasl=plain` and `sasl=scram-sha-512` in that URI)
//   TABLEX_TEST_KAFKA_CERTS=/path  (the folder of ca.pem, client.pem and client.key; the broker's SSL port is 64012)
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_kafka
//
// Every topic and group the tests make is named `cf_lvk_<random>...`, and is deleted again, pass or fail.

// ---- shared by the live verifications that connect the way a user does (also `live_verify_nats.rs`) ---------------------------

/// The app with one saved connection of `kind` and the driver built from this tree installed in a driver store of its own.
struct LvApp<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    key: String,
    store: LvStore,
    driver: DriverCopy,
}

/// The driver store of a test, removed with it.
struct LvStore(std::path::PathBuf);

impl Drop for LvStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn lv_install<'a>(cx: &'a mut TestAppContext, kind: ConnectionKind, package: &'static str, uri: &str) -> LvApp<'a> {
    let driver = DriverCopy::of_app(&built_driver(package, ""), cx);
    cx.dispatcher.allow_parking();
    cx.update(|cx| {
        cx.set_reduce_motion(true);
        actions::bind_keys(cx);
    });
    let (app, visual) = sidebar_test_app(cx);
    visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(900.0)));
    settle(visual);
    let store_dir = std::env::temp_dir().join(format!("tablex-live-store-{}", uuid::Uuid::new_v4()));
    let store = engine_driver_host::InstalledDriverStore::new(&store_dir);
    store
        .save(engine_driver_host::InstalledDriverRecord {
            id: kind.driver_id().into(),
            version: "0.0.0-test".into(),
            path: driver.path.clone(),
            sha256: driver_sha256(&driver.path),
            team_id: "TEST".into(),
            installed_at: "2026-12-22T00:00:00Z".into(),
            app_abi_version: engine_driver_api::ABI_VERSION,
            uri_schemes: vec![kind.driver_id().into()],
            license: "Apache-2.0".into(),
            source_repo: String::new(),
            disabled: false,
            ..Default::default()
        })
        .unwrap();
    // A credential store of the test's own: nothing touches the Keychain.
    let keys: std::sync::Arc<dyn crate::credentials::CredentialStore + Send + Sync> = std::sync::Arc::new(TestKeys::default());
    let id = uuid::Uuid::new_v4();
    let mut form = ConnectionFormState { id: Some(id), name: format!("Live {}", kind.driver_id()), kind, uri: uri.into(), use_uri: true, save_password: false, ..Default::default() };
    form.parse_uri_fields();
    let record = form.to_record(1.0, None).unwrap();
    engine_storage::connection::upsert_connection(&record).unwrap();
    let saved = SavedConnection::from_record(&record);
    app.update(visual, |this, cx| {
        this.scenario_ui.service = None;
        let mut settings = (**this.settings).clone();
        settings.editor.run_scope = crate::settings::RunScope::All;
        *this.settings = std::sync::Arc::new(settings);
        this.driver_ui.store = std::sync::Arc::new(store.clone());
        this.driver_ui.installed = drivers::DriverManagerUi::installed_ids(&store);
        this.connection_ui.credentials = keys.clone();
        *this.saved_connections = vec![saved];
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    settle(visual);
    LvApp { app, visual, key: id.to_string(), store: LvStore(store_dir), driver }
}

/// [`wait_until`] with the time a server takes.
fn lv_wait(visual: &mut gpui::VisualTestContext, label: &str, mut ready: impl FnMut(&mut gpui::VisualTestContext) -> bool) {
    visual.dispatcher.allow_parking();
    let start = std::time::Instant::now();
    loop {
        visual.run_until_parked();
        if ready(visual) {
            break;
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(45), "timed out waiting for {label}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    settle(visual);
}

fn lv_status(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, key: &str) -> ConnectionStatus {
    app.read_with(visual, |this, _| this.sessions.status(key))
}

/// A click on the connection's row, as a user connects.
fn lv_click_connect(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: &str) {
    click_node_part(app, visual, &connection_node(key), "sidebar-row");
}

fn lv_wait_connected(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: &str) {
    let (app, key) = (app.clone(), key.to_owned());
    lv_wait(visual, "the connection", |visual| {
        match app.read_with(visual, |this, _| this.sessions.status(&key)) {
            ConnectionStatus::Connected => true,
            ConnectionStatus::Failed(message) => panic!("the connect failed: {message}"),
            _ => false,
        }
    });
}

fn lv_nav_row(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, id: &NavigatorNodeId) -> Option<crate::navigator::NavigatorRow> {
    app.read_with(visual, |this, _| this.navigator.visible_index(id).and_then(|index| this.navigator.visible_row_at(index)))
}

/// Opens a branch of the tree with its arrow (when it is not open) and waits for what it holds.
fn lv_expand(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) {
    settle(visual);
    let row = lv_nav_row(app, visual, id).unwrap_or_else(|| panic!("{id:?} is a row of the tree"));
    if !row.expanded {
        click_node_part(app, visual, id, "nav-disclosure");
    }
    let (reader, wanted) = (app.clone(), id.clone());
    lv_wait(visual, "the children of a node", |visual| reader.read_with(visual, |this, _| this.navigator.has_loaded_children(&wanted)));
}

/// The rows one level under `id`.
fn lv_child_rows(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, id: &NavigatorNodeId) -> Vec<crate::navigator::NavigatorRow> {
    app.read_with(visual, |this, _| {
        let index = this.navigator.visible_index(id).expect("parent row");
        let depth = this.navigator.visible_row_at(index).unwrap().depth;
        (index + 1..)
            .map_while(|at| this.navigator.visible_row_at(at))
            .take_while(|row| row.depth > depth)
            .filter(|row| row.depth == depth + 1)
            .collect()
    })
}

fn lv_labels(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, id: &NavigatorNodeId) -> Vec<String> {
    let mut labels: Vec<String> = lv_child_rows(app, visual, id).into_iter().map(|row| row.label).collect();
    labels.sort();
    labels
}

/// `docker exec` of `args` in `container`, with `input` on its standard input. `Err`: what it wrote when it failed.
fn lv_docker(container: &str, args: &[&str], input: Option<&[u8]>) -> Result<String, String> {
    use std::io::Write as _;
    let mut command = std::process::Command::new("docker");
    command.arg("exec").arg("-i").arg(container).args(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("docker");
    if let Some(input) = input {
        child.stdin.as_mut().unwrap().write_all(input).unwrap();
    }
    drop(child.stdin.take());
    let output = child.wait_with_output().expect("docker");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        Ok(text)
    } else {
        Err(format!("{text}{}", String::from_utf8_lossy(&output.stderr)))
    }
}

/// Waits for the password prompt and answers it.
fn lv_answer_prompt(visual: &mut gpui::VisualTestContext, secret: &str) {
    lv_wait(visual, "the password prompt", |visual| {
        settle(visual);
        visual.debug_bounds("password-prompt-input").is_some()
    });
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input(secret);
    visual.simulate_keystrokes("enter");
}

/// Waits until the connect fails, and returns what it says.
fn lv_wait_failed(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: &str) -> String {
    let (reader, wanted) = (app.clone(), key.to_owned());
    lv_wait(visual, "the failure", |visual| reader.read_with(visual, |this, _| matches!(this.sessions.status(&wanted), ConnectionStatus::Failed(_))));
    let ConnectionStatus::Failed(message) = lv_status(app, visual, key) else { unreachable!() };
    message
}

/// Connects as a user does whose secret is not saved: the `wrong` one first, which fails with `failure` in the message, then the
/// right one. Neither is ever shown or logged.
fn lv_sign_in(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: &str, wrong: &str, secret: &str, failure: &str) {
    lv_click_connect(app, visual, key);
    lv_answer_prompt(visual, wrong);
    let message = lv_wait_failed(app, visual, key);
    assert!(message.to_lowercase().contains(failure) && !message.contains(wrong), "{message}");
    eprintln!("EVIDENCE wrong secret: {message}");
    // Connecting again asks again.
    let id = key.to_owned();
    app.update(visual, |this, cx| this.ensure_connected(id, None, cx));
    lv_answer_prompt(visual, secret);
    lv_wait_connected(app, visual, key);
    let log = app.read_with(visual, |this, _| this.error_log.log.export_text());
    assert!(!log.contains(secret) && !log.contains(wrong), "no secret in the error log");
}

// ---- Kafka -----------------------------------------------------------------------------------------------------------------

const LV_KAFKA: &str = "dbengine-kafka";

/// Kafka's own tools in the broker's container: the second route.
#[derive(Clone)]
struct LvKafka {
    container: String,
    bootstrap: &'static str,
}

impl LvKafka {
    fn tool(&self, tool: &str, args: &[&str], input: Option<&[u8]>) -> Result<String, String> {
        let path = format!("/opt/kafka/bin/{tool}.sh");
        let mut all = vec![path.as_str(), "--bootstrap-server", self.bootstrap];
        all.extend_from_slice(args);
        lv_docker(&self.container, &all, input)
    }

    fn ok(&self, tool: &str, args: &[&str]) -> String {
        self.tool(tool, args, None).unwrap_or_else(|error| panic!("{tool} {args:?}: {error}"))
    }

    fn topics(&self) -> Vec<String> {
        let mut topics: Vec<String> = self.ok("kafka-topics", &["--list"]).lines().map(str::to_owned).filter(|name| !name.is_empty() && !name.starts_with("__")).collect();
        topics.sort();
        topics
    }

    fn groups(&self) -> Vec<String> {
        let mut groups: Vec<String> = self.ok("kafka-consumer-groups", &["--list"]).lines().map(str::to_owned).filter(|name| !name.is_empty()).collect();
        groups.sort();
        groups
    }

    fn create(&self, topic: &str, partitions: u32) {
        self.ok("kafka-topics", &["--create", "--topic", topic, "--partitions", &partitions.to_string(), "--replication-factor", "1"]);
    }

    /// Commits `offset` for `group` on `topic`. Checked, and tried again: the tool exits 0 even when the broker could not do it yet (the
    /// first group of a new broker).
    fn commit(&self, group: &str, topic: &str, offset: u64) {
        let start = std::time::Instant::now();
        while !self.groups().iter().any(|listed| listed == group) {
            let said = self.ok("kafka-consumer-groups", &["--group", group, "--topic", topic, "--reset-offsets", "--to-offset", &offset.to_string(), "--execute"]);
            assert!(start.elapsed() < std::time::Duration::from_secs(30), "the group was not made: {said}");
        }
    }

    /// `key:value` lines.
    fn produce(&self, topic: &str, lines: &str) {
        self.tool("kafka-console-producer", &["--topic", topic, "--property", "parse.key=true", "--property", "key.separator=:"], Some(lines.as_bytes()))
            .unwrap_or_else(|error| panic!("produce to {topic}: {error}"));
    }

    /// `(timestamp ms, offset, headers, key, value)` of `max` messages of a partition from `offset`.
    fn consume(&self, topic: &str, partition: u32, offset: u64, max: usize) -> Vec<(i64, u64, String, String, String)> {
        let (partition, offset, max) = (partition.to_string(), offset.to_string(), max.to_string());
        let out = self.ok(
            "kafka-console-consumer",
            &["--topic", topic, "--partition", &partition, "--offset", &offset, "--max-messages", &max, "--timeout-ms", "20000", "--property", "print.timestamp=true", "--property", "print.offset=true", "--property", "print.headers=true", "--property", "print.key=true"],
        );
        out.lines()
            .filter(|line| line.starts_with("CreateTime:"))
            .map(|line| {
                let parts: Vec<&str> = line.splitn(5, '\t').collect();
                (parts[0]["CreateTime:".len()..].parse().unwrap(), parts[1]["Offset:".len()..].parse().unwrap(), parts[2].to_owned(), parts[3].to_owned(), parts[4].to_owned())
            })
            .collect()
    }

    /// The end offset of each partition of `topic`.
    fn ends(&self, topic: &str) -> Vec<u64> {
        let mut ends: Vec<(u32, u64)> = self
            .ok("kafka-get-offsets", &["--topic", topic])
            .lines()
            .filter_map(|line| {
                let mut parts = line.rsplit(':');
                let end = parts.next()?.parse().ok()?;
                Some((parts.next()?.parse().ok()?, end))
            })
            .collect();
        ends.sort();
        ends.into_iter().map(|(_, end)| end).collect()
    }
}

/// Deletes the topics and groups a test made, on success and on a panic alike.
struct LvCleanup(LvKafka, Vec<String>, Vec<String>);

impl Drop for LvCleanup {
    fn drop(&mut self) {
        for group in &self.2 {
            let _ = self.0.tool("kafka-consumer-groups", &["--delete", "--group", group], None);
        }
        for topic in &self.1 {
            let _ = self.0.tool("kafka-topics", &["--delete", "--if-exists", "--topic", topic], None);
        }
    }
}

fn lv_kafka_env() -> Option<(String, LvKafka)> {
    let uri = vc_uri("TABLEX_TEST_KAFKA_URI")?;
    let container = vc_uri("TABLEX_TEST_KAFKA_CONTAINER")?;
    Some((uri, LvKafka { container, bootstrap: "localhost:9094" }))
}

/// A connected Kafka app as a [`SqlRig`] (its grid, status and run helpers).
fn lv_kafka_rig<'a>(cx: &'a mut TestAppContext, uri: &str) -> (SqlRig<'a>, LvStore) {
    let lv = lv_install(cx, ConnectionKind::Kafka, LV_KAFKA, uri);
    let LvApp { app, visual, key, store, driver } = lv;
    lv_click_connect(&app, visual, &key);
    lv_wait_connected(&app, visual, &key);
    let (session, handle, tab) = app.read_with(visual, |this, _| {
        (this.driver_runtime.sessions.get(&key).cloned().expect("a driver session"), this.driver_runtime.session_handles.get(&key).cloned().expect("a handle"), this.workspace.active_tab().expect("a tab").id)
    });
    (SqlRig { app, visual, tab, key, session, handle, _driver_copy: driver }, store)
}

const LVK_CLUSTER: &str = "cluster";

fn lvk_object(key: &str, schema: &str, name: &str) -> NavigatorNodeId {
    object_node(key, LVK_CLUSTER, schema, name)
}

/// Walks the tree down to the three schemas and opens `schema`.
fn lvk_open_schema(rig: &mut SqlRig<'_>, schema: &str) -> NavigatorNodeId {
    let key = rig.key.clone();
    lv_expand(&rig.app, rig.visual, &connection_node(&key));
    lv_expand(&rig.app, rig.visual, &database_node(&key, LVK_CLUSTER));
    let node = schema_node(&key, LVK_CLUSTER, schema);
    lv_expand(&rig.app, rig.visual, &node);
    node
}

/// Double-clicks a topic, group or broker of the tree; the rig follows the tab it opens.
fn lvk_open_tab(rig: &mut SqlRig<'_>, schema: &str, name: &str) {
    let id = lvk_object(&rig.key, schema, name);
    let index = rig.app.read_with(rig.visual, |this, _| this.navigator.visible_index(&id)).unwrap_or_else(|| panic!("{name} is a row under {schema}"));
    let selector: &'static str = Box::leak(format!("sidebar-row-{index}").into_boxed_str());
    let center = rig.visual.debug_bounds(selector).expect("row bounds").center();
    double_click(rig.visual, center);
    let (app, wanted) = (rig.app.clone(), name.to_owned());
    lv_wait(rig.visual, "the tab of the row", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == wanted)));
    rig.tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    lvk_done(rig);
}

/// Waits for the run of the tab to end.
fn lvk_done(rig: &mut SqlRig<'_>) {
    let (app, tab) = (rig.app.clone(), rig.tab);
    lv_wait(rig.visual, "the run", |visual| {
        app.read_with(visual, |this, _| matches!(this.workspace.runtime(tab).unwrap().query.status(), crate::query::QueryStatus::Ready { .. } | crate::query::QueryStatus::Failed(_) | crate::query::QueryStatus::Cancelled))
    });
}

/// Waits until the grid holds `count` rows whose column `column` starts with `first`.
fn lvk_wait_grid(rig: &mut SqlRig<'_>, count: usize, column: usize, first: &str) -> Vec<Vec<String>> {
    let start = std::time::Instant::now();
    loop {
        settle(rig.visual);
        lvk_done(rig);
        let rows = rig.grid_rows();
        if rows.len() == count && rows.first().is_none_or(|row| row[column] == first) {
            return rows;
        }
        if start.elapsed() > std::time::Duration::from_secs(30) {
            panic!("the grid holds {} rows, the first {:?}; wanted {count} rows starting with {first}; status {:?}; log {:?}", rows.len(), rows.first(), rig.status(), rig.log_text());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Every row is the message of its offset: `k<offset>` / `msg-<offset>` in partition 0.
fn lvk_assert_messages(rows: &[Vec<String>], offsets: impl Iterator<Item = u64>) {
    let shown: Vec<(String, String, String, String)> = rows.iter().map(|row| (row[0].clone(), row[1].clone(), row[3].clone(), row[4].clone())).collect();
    let wanted: Vec<(String, String, String, String)> = offsets.map(|offset| ("0".into(), offset.to_string(), format!("k{offset}"), format!("msg-{offset}"))).collect();
    assert_eq!(shown, wanted);
}

/// Replaces what a box of the table tab's bar holds and presses Enter.
fn lvk_box(rig: &mut SqlRig<'_>, field: &'static str, text: &str) {
    let bounds = rig.visual.debug_bounds(field).unwrap_or_else(|| panic!("{field} is rendered"));
    rig.visual.simulate_click(bounds.center(), Default::default());
    rig.visual.simulate_keystrokes("secondary-a backspace");
    if !text.is_empty() {
        rig.visual.simulate_input(text);
    }
    settle(rig.visual);
    // A completion list open over the box takes Enter for itself.
    rig.visual.simulate_keystrokes("escape");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
}

/// A new editor tab of the connection; the rig follows it.
fn lvk_editor_tab(rig: &mut SqlRig<'_>) {
    let key = rig.key.clone();
    rig.tab = rig.app.update(rig.visual, |this, cx| {
        let tab = this.workspace.open_query_tab_with_metadata("Query", TabMetadata { connection_id: key.clone(), ..Default::default() });
        this.reset_active_view();
        cx.notify();
        tab
    });
    settle(rig.visual);
}

/// Picks an item of the menu of a row of the tree.
fn lvk_menu(rig: &mut SqlRig<'_>, id: &NavigatorNodeId, item: &'static str) {
    settle(rig.visual);
    let index = rig.app.read_with(rig.visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a row"));
    right_click_row(rig.visual, index);
    settle(rig.visual);
    click_debug_button(rig.visual, item);
    settle(rig.visual);
    rig.tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
}

fn lvk_tab_text(rig: &SqlRig<'_>) -> String {
    let tab = rig.tab;
    rig.app.read_with(rig.visual, |this, _| this.workspace.tab(tab).unwrap().sql.clone())
}

/// Runs what the tab's editor holds, the way Run does.
fn lvk_press_run(rig: &mut SqlRig<'_>) {
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| {
        this.activate_tab_ui(tab, cx);
        this.run_active_tab_query(cx);
    });
    settle(rig.visual);
}

fn lvk_wait_shown(rig: &mut SqlRig<'_>, selector: &'static str) {
    lv_wait(rig.visual, selector, |visual| {
        settle(visual);
        visual.debug_bounds(selector).is_some()
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_KAFKA_URI and TABLEX_TEST_KAFKA_CONTAINER (a broker of its own)"]
fn live_verify_kafka_browses_the_tree_pages_and_jumps_through_a_topic_and_shows_groups_and_brokers(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_kafka_env() else { return };
    let name = vc_name("cf_lvk");
    let (browse, multi, group) = (format!("{name}_browse"), format!("{name}_multi"), format!("{name}_group"));
    let _cleanup = LvCleanup(cli.clone(), vec![browse.clone(), multi.clone()], vec![group.clone()]);
    cli.create(&browse, 1);
    cli.create(&multi, 3);
    let lines = |from: u64, to: u64| (from..to).map(|n| format!("k{n}:msg-{n}\n")).collect::<String>();
    cli.produce(&browse, &lines(0, 300));
    std::thread::sleep(std::time::Duration::from_millis(2500));
    cli.produce(&browse, &lines(300, 450));
    cli.produce(&multi, &lines(0, 30));
    cli.commit(&group, &browse, 100);
    assert_eq!(cli.ends(&browse), [450]);

    let (mut rig, _store) = lv_kafka_rig(cx, &uri);
    let key = rig.key.clone();

    // 1. The tree: the cluster, its schemas, topics, groups and brokers, compared with the command line tools.
    let topics_node = lvk_open_schema(&mut rig, "topics");
    assert_eq!(lv_labels(&rig.app, rig.visual, &connection_node(&key)), [LVK_CLUSTER]);
    let cluster_row = lv_child_rows(&rig.app, rig.visual, &connection_node(&key)).remove(0);
    assert_eq!(lv_labels(&rig.app, rig.visual, &database_node(&key, LVK_CLUSTER)), ["brokers", "groups", "topics"]);
    let cluster_id = lv_docker(&cli.container, &["/opt/kafka/bin/kafka-cluster.sh", "cluster-id", "--bootstrap-server", cli.bootstrap], None).unwrap();
    let cluster_id = cluster_id.trim().rsplit(' ').next().unwrap().to_owned();
    let subtitle = rig.app.read_with(rig.visual, |this, _| format!("{:?}", this.navigator.visible_rows().iter().find(|row| row.id == cluster_row.id)));
    eprintln!("EVIDENCE cluster id by CLI {cluster_id}; tree row {subtitle}");
    let listed = lv_labels(&rig.app, rig.visual, &topics_node);
    assert_eq!(listed, cli.topics(), "topics of the tree and of kafka-topics");
    eprintln!("EVIDENCE topics: {listed:?}");
    let groups_node = lvk_open_schema(&mut rig, "groups");
    let groups = lv_labels(&rig.app, rig.visual, &groups_node);
    assert_eq!(groups, cli.groups(), "groups of the tree and of kafka-consumer-groups");
    eprintln!("EVIDENCE groups: {groups:?}");
    let brokers_node = lvk_open_schema(&mut rig, "brokers");
    assert_eq!(lv_labels(&rig.app, rig.visual, &brokers_node), ["1"]);

    // 2. A topic's tab shows the newest messages, and pages older and back. The broker drops a connection idle for 10 s: one page is
    // asked after such a wait.
    lvk_open_tab(&mut rig, "topics", &browse);
    rig.set_page_size(100);
    lvk_press_run(&mut rig);
    let rows = lvk_wait_grid(&mut rig, 100, 1, "449");
    lvk_assert_messages(&rows, (350..450).rev());
    let by_cli = cli.consume(&browse, 0, 449, 1).remove(0);
    let shown_time = rows[0][2].clone();
    eprintln!("EVIDENCE newest row {:?}; CLI offset 449: {by_cli:?}", rows[0]);
    assert!(!shown_time.is_empty());
    std::thread::sleep(std::time::Duration::from_secs(12));
    click_debug_button(rig.visual, "page-next");
    lvk_assert_messages(&lvk_wait_grid(&mut rig, 100, 1, "349"), (250..350).rev());
    click_debug_button(rig.visual, "page-next");
    lvk_assert_messages(&lvk_wait_grid(&mut rig, 100, 1, "249"), (150..250).rev());
    click_debug_button(rig.visual, "page-next");
    lvk_wait_grid(&mut rig, 100, 1, "149");
    click_debug_button(rig.visual, "page-next");
    lvk_assert_messages(&lvk_wait_grid(&mut rig, 50, 1, "49"), (0..50).rev());
    assert!(!rig.paging().1, "no page after the oldest");
    click_debug_button(rig.visual, "page-previous");
    lvk_assert_messages(&lvk_wait_grid(&mut rig, 100, 1, "149"), (50..150).rev());
    eprintln!("EVIDENCE paged 449..0 in five pages (one after 12 s idle) and back");

    // 3. The position box: an offset, a time; the filter box: a text.
    lvk_box(&mut rig, "sql-order-field", "FROM OFFSET 200");
    lvk_assert_messages(&lvk_wait_grid(&mut rig, 100, 1, "200"), 200..300);
    let boundary = cli.consume(&browse, 0, 300, 1).remove(0).0;
    lvk_box(&mut rig, "sql-order-field", &format!("FROM TIMESTAMP {boundary}"));
    lvk_assert_messages(&lvk_wait_grid(&mut rig, 100, 1, "300"), 300..400);
    click_debug_button(rig.visual, "page-next");
    lvk_assert_messages(&lvk_wait_grid(&mut rig, 50, 1, "400"), 400..450);
    eprintln!("EVIDENCE FROM OFFSET 200 -> 200..299; FROM TIMESTAMP {boundary} (CLI time of offset 300) -> 300..449");
    lvk_box(&mut rig, "sql-order-field", "FROM OLDEST");
    lvk_wait_grid(&mut rig, 100, 1, "0");
    lvk_box(&mut rig, "sql-where-field", "msg-44");
    let rows = lvk_wait_grid(&mut rig, 11, 1, "44");
    lvk_assert_messages(&rows, std::iter::once(44).chain(440..450));
    eprintln!("EVIDENCE filter msg-44 -> offsets 44, 440..449");

    // 4. The partitions of the three-partition topic (its menu), against kafka-get-offsets.
    lvk_open_schema(&mut rig, "topics");
    lvk_menu(&mut rig, &lvk_object(&key, "topics", &multi), "kafka-topic-partitions");
    lvk_done(&mut rig);
    let ends = cli.ends(&multi);
    assert_eq!(ends.iter().sum::<u64>(), 30);
    let rows = lvk_wait_grid(&mut rig, 3, 0, "0");
    let shown: Vec<u64> = rows.iter().map(|row| row[5].parse().unwrap()).collect();
    assert_eq!(shown, ends, "high offsets: {rows:?}");
    eprintln!("EVIDENCE partitions high = {shown:?}, CLI ends = {ends:?}");

    // 5. The consumer group's tab: its lag.
    lvk_open_schema(&mut rig, "groups");
    lvk_open_tab(&mut rig, "groups", &group);
    // One row of the one partition, and the driver's `(total)` row.
    let rows = lvk_wait_grid(&mut rig, 2, 0, &browse);
    assert_eq!((rows[1][0].as_str(), rows[1][4].as_str()), ("(total)", "350"));
    let described = cli.ok("kafka-consumer-groups", &["--describe", "--group", &group]);
    let line = described.lines().find(|line| line.starts_with(&group)).unwrap_or_else(|| panic!("{described}"));
    let cli_cells: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(&rows[0][..5], &[cli_cells[1], cli_cells[2], cli_cells[3], cli_cells[4], cli_cells[5]], "topic, partition, committed, end, lag");
    assert_eq!(&rows[0][2..5], &["100", "450", "350"]);
    eprintln!("EVIDENCE lag tab {:?}; CLI `{line}`", rows[0]);

    // 6. The broker's tab: its configuration.
    lvk_open_schema(&mut rig, "brokers");
    lvk_open_tab(&mut rig, "brokers", "1");
    let rows = rig.grid_rows();
    let value = |name: &str| rows.iter().find(|row| row[0] == name).map(|row| row[1].clone());
    assert_eq!(value("node.id").as_deref(), Some("1"), "{} rows", rows.len());
    let configs = cli.ok("kafka-configs", &["--describe", "--all", "--entity-type", "brokers", "--entity-name", "1"]);
    for wanted in ["advertised.listeners", "num.io.threads"] {
        let shown = value(wanted).unwrap_or_else(|| panic!("{wanted} is shown"));
        assert!(configs.contains(&format!("{wanted}={shown} ")), "{wanted}={shown} by CLI");
        eprintln!("EVIDENCE broker {wanted}={shown} (CLI agrees)");
    }
    assert_eq!(rig.log().iter().filter(|entry| entry.1 == crate::error_log::Severity::Error).count(), 0, "{:?}", rig.log_text());
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_KAFKA_URI and TABLEX_TEST_KAFKA_CONTAINER (a broker of its own)"]
fn live_verify_kafka_produces_runs_a_script_and_creates_and_deletes_topics_after_asking(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_kafka_env() else { return };
    let name = vc_name("cf_lvk");
    let (made, scripted, menu_made) = (format!("{name}_produce"), format!("{name}_script"), format!("{name}_menu"));
    let _cleanup = LvCleanup(cli.clone(), vec![made.clone(), scripted.clone(), menu_made.clone()], vec![]);
    cli.create(&made, 1);
    cli.produce(&made, "first:one\n");

    let (mut rig, _store) = lv_kafka_rig(cx, &uri);
    let key = rig.key.clone();
    let topics_node = lvk_open_schema(&mut rig, "topics");
    lvk_open_tab(&mut rig, "topics", &made);
    lvk_wait_grid(&mut rig, 1, 4, "one");
    let topic_tab = rig.tab;

    // 1. Produce from the topic's menu: the template runs as it is.
    lvk_menu(&mut rig, &lvk_object(&key, "topics", &made), "kafka-produce");
    let template = lvk_tab_text(&rig);
    assert!(template.contains(&format!("PRODUCE {made}")), "{template}");
    lvk_press_run(&mut rig);
    lvk_done(&mut rig);
    vl_ok(&mut rig, "PRODUCE");
    let sent = cli.consume(&made, 0, 1, 1).remove(0);
    assert_eq!((sent.2.as_str(), sent.3.as_str(), sent.4.as_str()), ("name:value", "key", "{\"id\": 1}"));
    eprintln!("EVIDENCE CLI reads the produced message {sent:?}; app result {:?}", rig.grid_rows());
    // The topic's tab, run again, shows it first.
    rig.tab = topic_tab;
    lvk_press_run(&mut rig);
    let rows = lvk_wait_grid(&mut rig, 2, 1, "1");
    assert_eq!((rows[0][3].as_str(), rows[0][4].as_str()), ("key", "{\"id\": 1}"));
    assert!(rows[0][5].contains("name") && rows[0][5].contains("value"), "headers {:?}", rows[0][5]);
    eprintln!("EVIDENCE topic tab shows it: {:?}", rows[0]);

    // 2. A script in the editor.
    lvk_editor_tab(&mut rig);
    let script = format!("CREATE TOPIC {scripted} PARTITIONS 2 REPLICATION 1;\nPRODUCE {scripted} PARTITION 0 KEY 'a' VALUE 'alpha';\nPRODUCE {scripted} PARTITION 1 KEY 'b' VALUE 'beta';\nDESCRIBE TOPIC {scripted};\nCONSUME {scripted} FROM OLDEST;");
    let tab = rig.tab;
    rig.run(&script);
    let app = rig.app.clone();
    lv_wait(rig.visual, "the script", |visual| app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().script.is_some()));
    let reports = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().script.as_ref().unwrap().reports.iter().map(|report| format!("{:?} rows={:?}", report.status, report.rows)).collect::<Vec<_>>());
    eprintln!("EVIDENCE script reports: {reports:?}");
    let (failures, results) = rig.app.read_with(rig.visual, |this, _| {
        let script = this.workspace.runtime(tab).unwrap().script.as_ref().unwrap();
        (script.failures(), script.results.len())
    });
    assert_eq!((failures, reports.len()), (0, 5), "{reports:?}");
    assert!(results >= 2, "DESCRIBE and CONSUME have result tabs: {results}");
    assert_eq!(cli.ends(&scripted), [1, 1]);
    assert_eq!(cli.consume(&scripted, 0, 0, 1)[0].4, "alpha");
    assert_eq!(cli.consume(&scripted, 1, 0, 1)[0].4, "beta");
    // The tree lists the topic the script made, without a refresh by hand.
    let (app, wanted, node) = (rig.app.clone(), scripted.clone(), topics_node.clone());
    lv_wait(rig.visual, "the tree to list the new topic", |visual| lv_labels(&app, visual, &node).contains(&wanted));

    // 3. New Topic from the menu of the topics schema: the name is typed over the template's placeholder.
    lvk_menu(&mut rig, &topics_node, "kafka-new-topic");
    let tab = rig.tab;
    let template = lvk_tab_text(&rig);
    let editor = rig.app.read_with(rig.visual, |this, _| this.query_editors.by_tab.get(&tab).cloned()).expect("the new tab has an editor");
    rig.visual.update(|window, cx| editor.update(cx, |state, cx| state.focus(window, cx)));
    rig.visual.simulate_input(&menu_made);
    settle(rig.visual);
    let typed = lvk_tab_text(&rig);
    assert!(typed.contains(&format!("CREATE TOPIC {menu_made} PARTITIONS 3")), "template {template:?} typed {typed:?}");
    rig.visual.simulate_keystrokes("escape");
    lvk_press_run(&mut rig);
    lvk_done(&mut rig);
    vl_ok(&mut rig, "CREATE TOPIC");
    assert!(cli.topics().contains(&menu_made));
    let described = cli.ok("kafka-topics", &["--describe", "--topic", &menu_made]);
    assert!(described.contains("PartitionCount: 3") && described.contains("retention.ms=604800000"), "{described}");
    let (app, wanted, node) = (rig.app.clone(), menu_made.clone(), topics_node.clone());
    lv_wait(rig.visual, "the tree to list the topic", |visual| lv_labels(&app, visual, &node).contains(&wanted));
    eprintln!("EVIDENCE menu New Topic made {menu_made}: {}", described.lines().next().unwrap_or_default());

    // 4. Delete Topic from the menu: asked first; Cancel keeps it, Run Anyway removes it.
    lvk_menu(&mut rig, &lvk_object(&key, "topics", &menu_made), "kafka-delete-topic");
    lvk_press_run(&mut rig);
    lvk_wait_shown(&mut rig, "sql-confirm-run");
    assert!(cli.topics().contains(&menu_made), "nothing is deleted before the answer");
    click_debug_button(rig.visual, "sql-confirm-cancel");
    settle(rig.visual);
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(cli.topics().contains(&menu_made), "Cancel keeps the topic");
    lvk_press_run(&mut rig);
    lvk_wait_shown(&mut rig, "sql-confirm-run");
    click_debug_button(rig.visual, "sql-confirm-run");
    lvk_done(&mut rig);
    vl_ok(&mut rig, "DELETE TOPIC");
    let start = std::time::Instant::now();
    while cli.topics().contains(&menu_made) {
        assert!(start.elapsed() < std::time::Duration::from_secs(15), "the topic is still listed");
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let (app, wanted, node) = (rig.app.clone(), menu_made.clone(), topics_node.clone());
    lv_wait(rig.visual, "the tree to drop the topic", |visual| !lv_labels(&app, visual, &node).contains(&wanted));
    eprintln!("EVIDENCE delete: asked, Cancel kept it, Run Anyway removed it (CLI and tree)");
}

/// A script holding a command Kafka's driver treats as dangerous, on a connection that asks about dangerous statements: the script
/// asks once and then runs, as it does for SQL and as the same command does when it is run alone.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_KAFKA_URI and TABLEX_TEST_KAFKA_CONTAINER (a broker of its own)"]
fn live_verify_kafka_a_script_with_an_alter_or_a_group_reset_asks_and_runs(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_kafka_env() else { return };
    let name = vc_name("cf_lvk");
    let (topic, group) = (format!("{name}_alter"), format!("{name}_reset"));
    let _cleanup = LvCleanup(cli.clone(), vec![topic.clone()], vec![group.clone()]);
    cli.create(&topic, 1);
    cli.produce(&topic, "a:1\nb:2\nc:3\n");
    cli.commit(&group, &topic, 2);
    let (mut rig, _store) = lv_kafka_rig(cx, &uri);

    let mut failed = Vec::new();
    // (in a script, alone): every command the driver calls dangerous but the two DELETEs.
    for (command, alone) in [
        (format!("ALTER TOPIC {topic} SET CONFIG 'retention.ms' = '600000'"), format!("ALTER TOPIC {topic} SET CONFIG 'retention.ms' = '600000'")),
        (format!("ALTER TOPIC {topic} RESET CONFIG 'retention.ms'"), format!("ALTER TOPIC {topic} RESET CONFIG 'retention.ms'")),
        (format!("RESET GROUP {group} TOPIC {topic} TO EARLIEST"), format!("RESET GROUP {group} TOPIC {topic} TO EARLIEST")),
        (format!("ALTER TOPIC {topic} ADD PARTITIONS TO 2"), format!("ALTER TOPIC {topic} ADD PARTITIONS TO 3")),
    ] {
        lvk_editor_tab(&mut rig);
        let tab = rig.tab;
        rig.run(&format!("{command};\nDESCRIBE TOPIC {topic};"));
        let app = rig.app.clone();
        let start = std::time::Instant::now();
        // The script either asks (the dialog of a script, or of one statement) or runs.
        loop {
            settle(rig.visual);
            for selector in ["script-confirm-run", "sql-confirm-run"] {
                if rig.visual.debug_bounds(selector).is_some() {
                    eprintln!("EVIDENCE {command}: asked ({selector})");
                    click_debug_button(rig.visual, selector);
                    settle(rig.visual);
                }
            }
            if app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().script.is_some()) {
                break;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(30), "the script did not end");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let reports = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().script.as_ref().unwrap().reports.iter().map(|report| format!("{:?}", report.status)).collect::<Vec<_>>());
        eprintln!("EVIDENCE script `{command}; DESCRIBE`: {reports:?}");
        if rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().script.as_ref().unwrap().failures()) != 0 {
            failed.push(format!("{command}: {reports:?}"));
        }
        // The same command alone: it asks and runs.
        lvk_editor_tab(&mut rig);
        rig.run(&alone);
        lvk_wait_shown(&mut rig, "sql-confirm-run");
        click_debug_button(rig.visual, "sql-confirm-run");
        lvk_done(&mut rig);
        vl_ok(&mut rig, "the command alone");
        eprintln!("EVIDENCE alone `{alone}`: asked, ran");
    }
    assert!(failed.is_empty(), "in a script, without any question asked: {failed:#?}");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_KAFKA_URI and TABLEX_TEST_KAFKA_CONTAINER (a broker of its own)"]
fn live_verify_kafka_a_read_only_connection_refuses_changes_and_a_production_one_asks(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_kafka_env() else { return };
    let name = vc_name("cf_lvk");
    let (topic, other, group) = (format!("{name}_guard"), format!("{name}_other"), format!("{name}_guardgroup"));
    let _cleanup = LvCleanup(cli.clone(), vec![topic.clone(), other.clone()], vec![group.clone()]);
    cli.create(&topic, 1);
    cli.produce(&topic, "a:1\nb:2\n");
    cli.commit(&group, &topic, 1);
    let (mut rig, _store) = lv_kafka_rig(cx, &uri);
    let key = rig.key.clone();
    let untouched = |cli: &LvKafka| {
        assert_eq!(cli.ends(&topic), [2]);
        assert!(cli.topics().contains(&topic) && !cli.topics().contains(&other));
        assert!(cli.groups().contains(&group));
        let described = cli.ok("kafka-consumer-groups", &["--describe", "--group", &group]);
        let line = described.lines().find(|line| line.starts_with(&group)).unwrap().split_whitespace().nth(3).unwrap().to_owned();
        assert_eq!(line, "1", "the committed offset");
    };

    // 1. Read-only (the Production type set to read-only).
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, &key, typed(PRODUCTION));
    for command in [
        format!("PRODUCE {topic} VALUE 'no'"),
        format!("CREATE TOPIC {other}"),
        format!("DELETE TOPIC {topic}"),
        format!("ALTER TOPIC {topic} ADD PARTITIONS TO 2"),
        format!("ALTER TOPIC {topic} SET CONFIG 'retention.ms' = '1000'"),
        format!("RESET GROUP {group} TOPIC {topic} TO LATEST"),
        format!("DELETE GROUP {group}"),
        format!("SHOW TOPICS;\nDELETE TOPIC {topic};"),
    ] {
        lvk_editor_tab(&mut rig);
        rig.run(&command);
        settle(rig.visual);
        let status = rig.status();
        assert!(matches!(&status, crate::query::QueryStatus::Failed(message) if message.contains("read-only")), "{command}: {status:?}");
        assert!(rig.visual.debug_bounds("sql-confirm-run").is_none() && rig.visual.debug_bounds("execute-confirm-run").is_none());
        eprintln!("EVIDENCE read-only refused `{command}`: {status:?}");
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    untouched(&cli);
    // Reading still works.
    lvk_open_schema(&mut rig, "topics");
    lvk_open_tab(&mut rig, "topics", &topic);
    lvk_wait_grid(&mut rig, 2, 4, "2");

    // 2. Production, not read-only: asked before a change; Cancel sends nothing.
    publish_types(&rig.app, rig.visual, false);
    give_profile(&rig.app, rig.visual, &key, typed(PRODUCTION));
    lvk_editor_tab(&mut rig);
    rig.run(&format!("PRODUCE {topic} VALUE 'asked'"));
    lvk_wait_shown(&mut rig, "execute-confirm-run");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(cli.ends(&topic), [2], "nothing is sent before the answer");
    click_debug_button(rig.visual, "execute-confirm-cancel");
    settle(rig.visual);
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(cli.ends(&topic), [2], "Cancel sends nothing");
    rig.run(&format!("PRODUCE {topic} VALUE 'asked'"));
    lvk_wait_shown(&mut rig, "execute-confirm-run");
    click_debug_button(rig.visual, "execute-confirm-run");
    lvk_done(&mut rig);
    vl_ok(&mut rig, "the confirmed PRODUCE");
    assert_eq!(cli.ends(&topic), [3]);
    assert_eq!(cli.consume(&topic, 0, 2, 1)[0].4, "asked");
    // A dangerous one on Production: Cancel on the first question keeps the topic.
    lvk_editor_tab(&mut rig);
    rig.run(&format!("DELETE TOPIC {topic}"));
    lvk_wait_shown(&mut rig, "execute-confirm-run");
    click_debug_button(rig.visual, "execute-confirm-run");
    lvk_wait_shown(&mut rig, "sql-confirm-run");
    click_debug_button(rig.visual, "sql-confirm-cancel");
    settle(rig.visual);
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(cli.topics().contains(&topic));
    eprintln!("EVIDENCE production: PRODUCE asked (Cancel sent nothing, Run sent it); DELETE TOPIC asked twice, Cancel kept it");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_KAFKA_URI and TABLEX_TEST_KAFKA_CONTAINER (a broker of its own)"]
fn live_verify_kafka_disconnect_then_reopen_reads_what_happened_meanwhile(cx: &mut TestAppContext) {
    let Some((uri, cli)) = lv_kafka_env() else { return };
    let name = vc_name("cf_lvk");
    let (topic, later) = (format!("{name}_again"), format!("{name}_later"));
    let _cleanup = LvCleanup(cli.clone(), vec![topic.clone(), later.clone()], vec![]);
    cli.create(&topic, 1);
    cli.produce(&topic, "a:before\n");
    let (mut rig, _store) = lv_kafka_rig(cx, &uri);
    let key = rig.key.clone();
    let topics_node = lvk_open_schema(&mut rig, "topics");
    lvk_open_tab(&mut rig, "topics", &topic);
    lvk_wait_grid(&mut rig, 1, 4, "before");
    let topic_tab = rig.tab;

    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    assert_eq!(lv_status(&rig.app, rig.visual, &key), ConnectionStatus::Disconnected);
    assert!(rig.app.read_with(rig.visual, |this, _| !this.driver_runtime.sessions.contains_key(&key)));
    assert!(rig.app.read_with(rig.visual, |this, _| this.navigator.visible_index(&topics_node).is_none() || !this.navigator.has_loaded_children(&topics_node)), "the tree lets go of the topics");
    cli.produce(&topic, "b:meanwhile\n");
    cli.create(&later, 1);

    lv_click_connect(&rig.app, rig.visual, &key);
    lv_wait_connected(&rig.app, rig.visual, &key);
    let topics_node = lvk_open_schema(&mut rig, "topics");
    let listed = lv_labels(&rig.app, rig.visual, &topics_node);
    assert_eq!(listed, cli.topics());
    assert!(listed.contains(&later));
    rig.tab = topic_tab;
    lvk_press_run(&mut rig);
    let rows = lvk_wait_grid(&mut rig, 2, 4, "meanwhile");
    eprintln!("EVIDENCE after reopen the tab reads {:?} and the tree lists {later}", rows.iter().map(|row| row[4].clone()).collect::<Vec<_>>());
    // A tab run while disconnected opens the connection again by itself.
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    cli.produce(&topic, "c:third\n");
    lvk_press_run(&mut rig);
    lv_wait_connected(&rig.app, rig.visual, &key);
    lvk_wait_grid(&mut rig, 3, 4, "third");
    eprintln!("EVIDENCE Run on a disconnected tab reconnected and read the third message");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_KAFKA_SASL_URI, _CONTAINER and _PASSWORD (a SASL_SSL broker of its own)"]
fn live_verify_kafka_sasl_over_tls_asks_for_the_password_and_browses(cx: &mut TestAppContext) {
    let (Some(uri), Some(container), Some(password)) = (vc_uri("TABLEX_TEST_KAFKA_SASL_URI"), vc_uri("TABLEX_TEST_KAFKA_SASL_CONTAINER"), std::env::var("TABLEX_TEST_KAFKA_SASL_PASSWORD").ok()) else { return };
    let cli = LvKafka { container, bootstrap: "localhost:9092" };
    let topic = format!("{}_sasl", vc_name("cf_lvk"));
    let _cleanup = LvCleanup(cli.clone(), vec![topic.clone()], vec![]);
    cli.create(&topic, 1);
    cli.produce(&topic, "s:secured\n");

    let LvApp { app, visual, key, store: _store, driver } = lv_install(cx, ConnectionKind::Kafka, LV_KAFKA, &uri);
    lv_sign_in(&app, visual, &key, "wrong-needle-91", &password, "authentication failed");

    let (session, handle, tab) = app.read_with(visual, |this, _| {
        (this.driver_runtime.sessions.get(&key).cloned().unwrap(), this.driver_runtime.session_handles.get(&key).cloned().unwrap(), this.workspace.active_tab().unwrap().id)
    });
    let mut rig = SqlRig { app, visual, tab, key: key.clone(), session, handle, _driver_copy: driver };
    let topics_node = lvk_open_schema(&mut rig, "topics");
    assert_eq!(lv_labels(&rig.app, rig.visual, &topics_node), cli.topics());
    lvk_open_tab(&mut rig, "topics", &topic);
    lvk_wait_grid(&mut rig, 1, 4, "secured");
    lvk_editor_tab(&mut rig);
    rig.run(&format!("PRODUCE {topic} KEY 't' VALUE 'from the app'"));
    lvk_done(&mut rig);
    vl_ok(&mut rig, "PRODUCE over SASL_SSL");
    assert_eq!(cli.consume(&topic, 0, 1, 1)[0].4, "from the app");
    eprintln!("EVIDENCE SASL_SSL: prompt, connect, tree, browse, produce read back by CLI");
}

/// A client certificate and no password: the broker's SSL port takes nobody without one.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_KAFKA_CERTS and TABLEX_TEST_KAFKA_SASL_CONTAINER (a broker of its own that requires a client certificate)"]
fn live_verify_kafka_a_client_certificate_signs_in(cx: &mut TestAppContext) {
    let (Some(certs), Some(container)) = (vc_uri("TABLEX_TEST_KAFKA_CERTS"), vc_uri("TABLEX_TEST_KAFKA_SASL_CONTAINER")) else { return };
    let cli = LvKafka { container, bootstrap: "localhost:9092" };
    let topic = format!("{}_mtls", vc_name("cf_lvk"));
    let _cleanup = LvCleanup(cli.clone(), vec![topic.clone()], vec![]);
    cli.create(&topic, 1);
    cli.produce(&topic, "s:certified\n");
    let uri = format!("kafka://localhost:64012/?tls=true&ca_cert={certs}/ca.pem&client_cert={certs}/client.pem&client_key={certs}/client.key");
    let (mut rig, _store) = lv_kafka_rig(cx, &uri);
    let topics_node = lvk_open_schema(&mut rig, "topics");
    assert_eq!(lv_labels(&rig.app, rig.visual, &topics_node), cli.topics());
    lvk_open_tab(&mut rig, "topics", &topic);
    lvk_wait_grid(&mut rig, 1, 4, "certified");
    lvk_editor_tab(&mut rig);
    rig.run(&format!("PRODUCE {topic} KEY 't' VALUE 'from the app'"));
    lvk_done(&mut rig);
    vl_ok(&mut rig, "PRODUCE over SSL");
    assert_eq!(cli.consume(&topic, 0, 1, 1)[0].4, "from the app");
    eprintln!("EVIDENCE client certificate: connect, tree, browse, produce read back by CLI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_KAFKA_CERTS (a broker of its own that requires a client certificate)"]
fn live_verify_kafka_without_the_client_certificate_the_connect_fails_and_says_so(cx: &mut TestAppContext) {
    let Some(certs) = vc_uri("TABLEX_TEST_KAFKA_CERTS") else { return };
    let LvApp { app, visual, key, store: _store, driver: _driver } = lv_install(cx, ConnectionKind::Kafka, LV_KAFKA, &format!("kafka://localhost:64012/?tls=true&ca_cert={certs}/ca.pem"));
    lv_click_connect(&app, visual, &key);
    let message = lv_wait_failed(&app, visual, &key);
    eprintln!("EVIDENCE without a client certificate: {message}");
    assert!(message.to_lowercase().contains("certificate"), "{message}");
}
