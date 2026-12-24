// Quick structure preview: the card of a table's columns, shown by hovering its row and by Space, over the Postgres fixture (it describes
// tables itself) and over the real SQLite driver (a describe that goes to a driver's session, is cached, and is dropped with the card).

use crate::app::quick_preview::QuickPreviewCard;

fn qp_card(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<gpui::Entity<QuickPreviewCard>> {
    app.read_with(visual, |this, _| this.quick_preview_pinned())
}

fn qp_columns(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<Vec<String>> {
    let card = qp_card(app, visual)?;
    card.read_with(visual, |card, _| card.columns_for_test())
}

fn qp_reads(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> usize {
    app.read_with(visual, |this, _| this.quick_preview_reads())
}

fn qp_row_bounds(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) -> gpui::Bounds<gpui::Pixels> {
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).expect("a visible row");
    visual.debug_bounds(d3_sel(format!("sidebar-row-{index}"))).expect("the row is drawn")
}

fn qp_click(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) {
    settle(visual);
    let row = qp_row_bounds(app, visual, id);
    visual.simulate_click(row.center(), Default::default());
    settle(visual);
}

#[gpui::test]
fn hovering_a_table_row_shows_its_columns_and_leaving_it_hides_the_card(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let orders = oa_pg_object("orders");
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(&orders)).expect("a visible row");
    hover_row(visual, index);
    assert!(visual.debug_bounds("quick-preview").is_some(), "the card opens after the hover delay");
    assert!(visual.debug_bounds("quick-preview-columns").is_some(), "with the columns the fixture describes");
    assert!(ns_has(visual, "sidebar-tooltip-name public.orders".into()), "the schema-qualified name leads the card");

    // The pointer leaves: the card goes.
    visual.simulate_mouse_move(gpui::point(gpui::px(2.0), gpui::px(2.0)), None, Default::default());
    visual.executor().advance_clock(Duration::from_millis(700));
    settle(visual);
    assert!(visual.debug_bounds("quick-preview").is_none());

    // A row that is not a table, view or materialized view has no card.
    let group = app.read_with(visual, |this, _| this.navigator.visible_rows().iter().position(|row| row.label == "Tables")).expect("the Tables folder");
    hover_row(visual, group);
    assert!(visual.debug_bounds("quick-preview").is_none());
}

#[gpui::test]
fn space_shows_the_card_beside_the_tree_follows_the_arrows_and_escape_or_space_closes_it(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let orders = oa_pg_object("orders");
    qp_click(&app, visual, &orders);
    assert!(qp_card(&app, visual).is_none());

    visual.simulate_keystrokes("space");
    settle(visual);
    let columns = qp_columns(&app, visual).expect("the fixture describes the table at once");
    assert!(!columns.is_empty(), "{columns:?}");
    let (row, card) = (qp_row_bounds(&app, visual, &orders), visual.debug_bounds("quick-preview").expect("the card is drawn"));
    assert!(card.left() >= row.right() - gpui::px(1.0), "the card is beside the tree, not over the row: {card:?} against {row:?}");
    assert!(card.top() >= row.top() - gpui::px(2.0) && card.top() < row.top() + gpui::px(60.0), "at the height of its row: {card:?} against {row:?}");

    // Space again hides it; Space shows it; Esc closes it (and is not the tree's own Esc).
    visual.simulate_keystrokes("space");
    assert!(qp_card(&app, visual).is_none() && visual.debug_bounds("quick-preview").is_none());
    visual.simulate_keystrokes("space");
    assert!(qp_card(&app, visual).is_some());
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(qp_card(&app, visual).is_none() && visual.debug_bounds("quick-preview").is_none());

    // An arrow key moves the selection and the card follows it to the next table, or goes when the row is not one.
    visual.simulate_keystrokes("space");
    visual.simulate_keystrokes("down");
    settle(visual);
    let (selected, shown) = app.read_with(visual, |this, _| (this.navigator.selected().cloned(), this.quick_preview_pinned_row()));
    assert_eq!(shown, selected.filter(|id| matches!(id, NavigatorNodeId::Object { .. })).filter(|id| app.read_with(visual, |this, _| this.quick_preview_supported(id))));

    // Clicking a row that has none closes it.
    visual.simulate_keystrokes("space");
    let group = app.read_with(visual, |this, _| this.navigator.visible_rows().iter().find(|row| row.label == "Tables").map(|row| row.id.clone())).expect("the Tables folder");
    qp_click(&app, visual, &group);
    assert!(qp_card(&app, visual).is_none() && visual.debug_bounds("quick-preview").is_none());
    // Space on a row that has none does nothing, and is not typed into the tree.
    visual.simulate_keystrokes("space");
    assert!(qp_card(&app, visual).is_none());
}

#[gpui::test]
fn on_a_real_driver_the_card_reads_the_columns_once_caches_them_and_a_refresh_drops_the_cache(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ACTIONS_SEED);
    let mut rig = oa_rig(cx, &db);
    let (items, view) = (oa_table(&rig, "items"), oa_table(&rig, "item_names"));
    let (app, key) = (rig.app.clone(), rig.key.clone());
    rig.click_node(&items, "sidebar-row");
    rig.visual.simulate_keystrokes("space");
    wait_until(rig.visual, "the columns", |visual| qp_columns(&app, visual).is_some());
    settle(rig.visual);
    assert_eq!(qp_columns(&app, rig.visual), Some(vec!["id".to_owned(), "name".to_owned()]));
    assert_eq!(qp_reads(&app, rig.visual), 1);
    assert!(rig.visual.debug_bounds("quick-preview-columns").is_some());

    // Closed and shown again: from the cache, no second read.
    rig.visual.simulate_keystrokes("escape");
    rig.visual.simulate_keystrokes("space");
    settle(rig.visual);
    assert_eq!(qp_columns(&app, rig.visual), Some(vec!["id".to_owned(), "name".to_owned()]));
    assert_eq!(qp_reads(&app, rig.visual), 1, "the description was kept");

    // A refresh of the table drops it: the next card reads again.
    rig.visual.simulate_keystrokes("escape");
    app.update(rig.visual, |this, _| this.invalidate_table_properties(&object_node(&key, "main", "main", "items")));
    rig.visual.simulate_keystrokes("space");
    wait_until(rig.visual, "the columns again", |visual| qp_reads(&app, visual) == 2 && qp_columns(&app, visual).is_some());

    // A view has a card too, and hovering a row of a driver with no estimates shows the card as well.
    rig.visual.simulate_keystrokes("escape");
    hover_row(rig.visual, rig.node_index(&view).expect("the view row"));
    wait_until(rig.visual, "the hover card", |visual| visual.debug_bounds("quick-preview-columns").is_some());
}

#[gpui::test]
fn closing_the_card_before_its_read_ends_drops_the_card_and_what_it_was_reading(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ACTIONS_SEED);
    let mut rig = oa_rig(cx, &db);
    let items = oa_table(&rig, "items");
    let app = rig.app.clone();
    rig.click_node(&items, "sidebar-row");
    rig.visual.simulate_keystrokes("space");
    let weak = qp_card(&app, rig.visual).expect("the card is open").downgrade();
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(weak.upgrade().is_none(), "nothing keeps the card, so nothing applies its read");
    // What the dropped read would have said never reaches the app: it still works.
    assert!(qp_card(&app, rig.visual).is_none());
    rig.visual.simulate_keystrokes("space");
    wait_until(rig.visual, "the columns", |visual| qp_columns(&app, visual).is_some());
}

#[gpui::test]
fn a_connection_that_cannot_describe_tables_gets_no_card(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    app.read_with(visual, |this, _| {
        assert!(this.quick_preview_supported(&oa_pg_object("orders")));
        // Not an object row, and not a SQL connection.
        assert!(!this.quick_preview_supported(&NavigatorNodeId::Schema { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() }));
        assert!(!this.quick_preview_supported(&NavigatorNodeId::Object { connection: crate::ui_fixture::MONGO_ID.into(), database: "sample".into(), schema: String::new(), object: "users".into() }));
    });
}

// ---- the cards of a connection, a MongoDB collection and a Redis key ------------------------------------------------------------------

use crate::app::data_dictionary::job::MongoSource;
use crate::app::quick_facts::Facts;
use crate::connections::{ConnectionKind, SavedConnection};
use crate::mongo_admin::MongoIndexInfo;

fn qp_facts(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<std::sync::Arc<Facts>> {
    let card = qp_card(app, visual)?;
    card.read_with(visual, |card, _| card.facts_for_test())
}

fn qp_error(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<String> {
    let card = qp_card(app, visual)?;
    card.read_with(visual, |card, _| card.error_for_test())
}

fn qp_index(name: &str, keys: &[(&str, &str)], unique: bool) -> MongoIndexInfo {
    MongoIndexInfo { name: name.into(), keys: keys.iter().map(|(field, kind)| ((*field).into(), (*kind).into())).collect(), unique, sparse: false, ttl_seconds: None, partial_filter: None }
}

type QpReply = Result<Option<serde_json::Value>, String>;

/// What a MongoDB server answers, by command name; every command it is asked is logged (the log is shared by the copies).
#[derive(Clone)]
struct FakeMongo {
    replies: Vec<(&'static str, QpReply)>,
    indexes: Result<Vec<MongoIndexInfo>, String>,
    asked: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// The server does not answer until this opens.
    gate: Option<std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>,
    /// Commands that reached the server, answered or not.
    arrived: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeMongo {
    fn new(listed: serde_json::Value, stats: QpReply) -> Self {
        let listed = Ok(Some(serde_json::json!({ "ok": { "$numberDouble": "1.0" }, "cursor": { "firstBatch": [listed] } })));
        Self { replies: vec![("listCollections", listed), ("collStats", stats)], indexes: Ok(vec![qp_index("_id_", &[("_id", "1")], false)]), asked: Default::default(), gate: None, arrived: Default::default() }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl MongoSource for FakeMongo {
    fn collections(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn validator(&mut self, _collection: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn sample(&mut self, _collection: &str, _size: u32, _cancel: &std::sync::atomic::AtomicBool) -> Result<crate::mongo_sample::Sample, String> {
        Ok(Default::default())
    }

    fn indexes(&mut self, _collection: &str) -> Result<Vec<MongoIndexInfo>, String> {
        self.asked.lock().unwrap().push("indexes".into());
        self.indexes.clone()
    }

    fn command(&mut self, command: serde_json::Value) -> QpReply {
        self.arrived.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            let (open, changed) = &**gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = changed.wait(open).unwrap();
            }
        }
        let name = command.as_object().and_then(|object| object.keys().next().cloned()).unwrap_or_default();
        self.asked.lock().unwrap().push(name.clone());
        self.replies.iter().find(|(known, _)| *known == name).map_or(Ok(None), |(_, reply)| reply.clone())
    }
}

fn qp_serve(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, server: &FakeMongo) {
    let server = server.clone();
    app.update(visual, move |this, _| this.quick_preview.mongo_source = Some(std::sync::Arc::new(move || Box::new(server.clone()))));
}

fn qp_collection(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> NavigatorNodeId {
    let index = connection_row_index(app, visual, "fixture_collection_00");
    app.read_with(visual, |this, _| this.navigator.visible_rows()[index].id.clone())
}

fn qp_stats() -> serde_json::Value {
    serde_json::json!({
        "ok": 1,
        "capped": false,
        "count": { "$numberInt": "12840" },
        "size": { "$numberLong": "3145728" },
        "storageSize": { "$numberLong": "1572864" },
        "avgObjSize": { "$numberDouble": "245.0" },
    })
}

#[gpui::test]
fn hovering_a_connection_row_shows_its_card_and_space_toggles_it_with_no_secret_in_it(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let id = crate::ui_fixture::POSTGRES_ID;
    let row = NavigatorNodeId::Connection { connection: id.into() };
    app.update(visual, |this, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(id)).expect("the fixture connection");
        saved.uri = "postgres://app:s3cr3t-pass@db.example.test:6543/shop?sslmode=require".into();
        this.connection_policy.set_profile(id, crate::settings::connection::ConnectionProfile { type_id: crate::settings::connection::PRODUCTION.into(), ..Default::default() });
        this.sessions.disconnect(id);
        let generation = this.sessions.begin_connect(id).expect("a connect starts");
        this.sessions.finish_connect(id, generation, Ok(()));
        this.driver_runtime.server_versions.insert(id.into(), 160_002);
        cx.notify();
    });
    settle(visual);
    let name = app.read_with(visual, |this, _| this.saved_connections.iter().find(|saved| saved.matches_id(id)).map(|saved| saved.name.clone())).unwrap();
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(&row)).expect("the connection row");

    // The hover card: the name leads, the facts follow, and it goes with the pointer.
    hover_row(visual, index);
    assert!(visual.debug_bounds("quick-preview").is_some() && visual.debug_bounds("quick-preview-facts").is_some(), "the card opens after the hover delay");
    assert!(ns_has(visual, format!("sidebar-tooltip-name {name}")));
    assert!(visual.debug_bounds("quick-preview-type-badge").is_some(), "the environment shows as its badge");
    visual.simulate_mouse_move(gpui::point(gpui::px(2.0), gpui::px(2.0)), None, Default::default());
    visual.executor().advance_clock(Duration::from_millis(700));
    settle(visual);
    assert!(visual.debug_bounds("quick-preview").is_none());

    // Space shows the same card beside the tree, with what the app knows of the connection and nothing secret.
    qp_click(&app, visual, &row);
    visual.simulate_keystrokes("space");
    settle(visual);
    let facts = qp_facts(&app, visual).expect("the card is open and needs no read");
    let since = app.read_with(visual, |this, _| this.sessions.connected_since(id)).expect("connected");
    for (label, value) in [
        ("Host", "db.example.test:6543"),
        ("User", "app"),
        ("Database", "shop"),
        ("TLS", "On · require"),
        ("Read only", "No"),
        ("Agent access", "Off"),
        ("Server version", "16.0.2"),
        ("Environment", "Production"),
    ] {
        assert_eq!(facts.value(label), Some(value), "{label} in {}", facts.text());
    }
    assert_eq!(facts.value("Connected since"), Some(crate::app::quick_facts::connected_since_text(since).as_str()));
    assert!(facts.value("SSH tunnel").is_none() && facts.value("Proxy").is_none(), "what is off is left out: {}", facts.text());
    assert!(facts.value("Driver").is_some_and(|driver| driver.contains("postgres")), "{}", facts.text());
    assert!(!facts.text().contains("s3cr3t-pass") && !facts.text().to_lowercase().contains("password"), "{}", facts.text());
    assert_eq!(qp_reads(&app, visual), 0, "a connection card reads nothing from the server");
    visual.simulate_keystrokes("space");
    assert!(qp_card(&app, visual).is_none() && visual.debug_bounds("quick-preview").is_none());
}

#[gpui::test]
fn a_project_connection_card_names_the_variable_not_what_it_expanded_to(cx: &mut TestAppContext) {
    let (app, visual, _state) = project_app(cx);
    let dir = project_folder();
    project_write(&dir, "connections/db.toml", "name = \"Db\"\ntype = \"postgresql\"\nhost = \"${QP_DB_HOST:-db.example.test}\"\nport = 5433\nuser = \"${QP_DB_USER:-reader}\"\ndatabase = \"app\"\n");
    project_open(&app, visual, &dir);
    project_trust(&app, visual, &dir);
    let id = project_connection_id(&app, visual, "Db");
    let facts = app.read_with(visual, |this, _| this.connection_facts(&id)).expect("the card of a project connection");
    assert_eq!(facts.value("Host"), Some("${QP_DB_HOST:-db.example.test}:5433"), "{}", facts.text());
    assert_eq!(facts.value("User"), Some("${QP_DB_USER:-reader}"));
    assert_eq!(facts.value("Database"), Some("app"), "a plain value is shown as it is");
}

#[gpui::test]
fn a_mongodb_collection_card_lists_the_stats_the_indexes_and_the_flags_and_is_cached(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    let collection = qp_collection(&app, visual);
    let mut server = FakeMongo::new(serde_json::json!({ "name": "fixture_collection_00", "type": "collection", "options": { "validator": { "$jsonSchema": { "bsonType": "object" } } } }), Ok(Some(qp_stats())));
    server.indexes = Ok(vec![qp_index("_id_", &[("_id", "1")], false), qp_index("email_1", &[("email", "1")], true)]);
    qp_serve(&app, visual, &server);
    qp_click(&app, visual, &collection);
    visual.simulate_keystrokes("space");
    wait_until(visual, "the collection's facts", |visual| qp_facts(&app, visual).is_some());
    settle(visual);
    let facts = qp_facts(&app, visual).unwrap();
    for (label, value) in [
        ("Type", "Collection"),
        ("Documents", "12,840"),
        ("Data size", "3.0 MB"),
        ("Storage size", "1.5 MB"),
        ("Average document size", "245 B"),
        ("Validator", "Yes"),
    ] {
        assert_eq!(facts.value(label), Some(value), "{label} in {}", facts.text());
    }
    assert!(facts.value("Capped").is_none() && facts.value("Time-series").is_none(), "flags that are false are left out: {}", facts.text());
    assert_eq!(facts.list_heading.as_deref(), Some("Indexes (2)"));
    assert_eq!(facts.list.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), ["_id_", "email_1"]);
    assert!(facts.list[0].marks.is_empty(), "{:?}", facts.list);
    assert!(facts.list[1].detail.contains("email:1") && !facts.list[1].detail.contains("unique"), "{:?}", facts.list);
    assert_eq!(facts.list[1].marks, ["unique"], "a unique index is marked");
    assert!(facts.notes.is_empty(), "{:?}", facts.notes);
    assert!(visual.debug_bounds("quick-preview-list").is_some() && visual.debug_bounds("quick-preview-facts").is_some());
    assert_eq!(qp_reads(&app, visual), 1);
    assert_eq!(server.asked(), ["listCollections", "collStats", "indexes"]);

    // Closed and shown again: from the cache, nothing asked of the server.
    visual.simulate_keystrokes("escape");
    visual.simulate_keystrokes("space");
    settle(visual);
    assert!(qp_facts(&app, visual).is_some());
    assert_eq!(qp_reads(&app, visual), 1, "the facts were kept");
    assert_eq!(server.asked().len(), 3);
}

#[gpui::test]
fn a_mongodb_view_card_names_its_source_and_asks_for_no_storage_stats(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    let collection = qp_collection(&app, visual);
    let server = FakeMongo::new(
        serde_json::json!({ "name": "fixture_collection_00", "type": "view", "options": { "viewOn": "orders", "pipeline": [{ "$match": { "paid": true } }, { "$sort": { "at": -1 } }] } }),
        Err("collStats must not be asked of a view".into()),
    );
    qp_serve(&app, visual, &server);
    qp_click(&app, visual, &collection);
    visual.simulate_keystrokes("space");
    wait_until(visual, "the view's facts", |visual| qp_facts(&app, visual).is_some());
    let facts = qp_facts(&app, visual).unwrap();
    assert_eq!(facts.value("Type"), Some("View"));
    assert_eq!(facts.value("View on"), Some("orders"));
    assert_eq!(facts.value("Pipeline"), Some("2 stages"));
    assert!(facts.value("Documents").is_none() && facts.list.is_empty() && facts.notes.is_empty(), "{}", facts.text());
    assert_eq!(server.asked(), ["listCollections"]);
}

#[gpui::test]
fn a_mongodb_card_without_the_privilege_for_stats_shows_the_rest_and_one_line_about_it(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    let collection = qp_collection(&app, visual);
    let refused = serde_json::json!({ "ok": { "$numberDouble": "0.0" }, "errmsg": "not authorized on shop to execute command { collStats: \"x\" }", "code": 13, "codeName": "Unauthorized" });
    let server = FakeMongo::new(serde_json::json!({ "name": "fixture_collection_00", "type": "collection", "options": { "capped": true, "size": { "$numberLong": "1048576" } } }), Ok(Some(refused)));
    qp_serve(&app, visual, &server);
    qp_click(&app, visual, &collection);
    visual.simulate_keystrokes("space");
    wait_until(visual, "the facts", |visual| qp_facts(&app, visual).is_some());
    let facts = qp_facts(&app, visual).unwrap();
    assert_eq!(facts.value("Type"), Some("Capped collection"), "what the options said is still shown");
    assert_eq!(facts.value("Capped"), Some("Yes · up to 1.0 MB"));
    assert!(facts.value("Documents").is_none() && facts.value("Storage size").is_none());
    assert_eq!(facts.list_heading.as_deref(), Some("Indexes (1)"), "the indexes were readable");
    assert_eq!(facts.notes.len(), 1, "one line says the stats are not readable: {:?}", facts.notes);
    assert!(facts.notes[0].starts_with("Storage statistics are not readable") && facts.notes[0].contains("not authorized"), "{:?}", facts.notes);
    assert!(visual.debug_bounds("quick-preview-note").is_some());

    // Nothing readable at all: the card says why instead of an empty list.
    visual.simulate_keystrokes("escape");
    let mut nothing = FakeMongo::new(serde_json::json!({}), Err("connection reset".into()));
    nothing.replies[0].1 = Err("connection reset".into());
    nothing.indexes = Err("connection reset".into());
    qp_serve(&app, visual, &nothing);
    app.update(visual, |this, _| this.quick_preview.forget());
    visual.simulate_keystrokes("space");
    wait_until(visual, "the failure", |visual| qp_error(&app, visual).is_some());
    assert_eq!(qp_error(&app, visual).as_deref(), Some("connection reset"));
    assert!(visual.debug_bounds("quick-preview-error").is_some());
}

#[gpui::test]
fn a_collection_card_closed_before_the_server_answers_is_dropped_and_its_answer_is_never_applied(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    let collection = qp_collection(&app, visual);
    let gate = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let mut server = FakeMongo::new(serde_json::json!({ "name": "fixture_collection_00", "type": "collection", "options": {} }), Ok(Some(qp_stats())));
    server.gate = Some(std::sync::Arc::clone(&gate));
    qp_serve(&app, visual, &server);
    qp_click(&app, visual, &collection);
    visual.simulate_keystrokes("space");
    let weak = qp_card(&app, visual).expect("the card is open").downgrade();
    // A read that has not started yet is dropped with the card, and there would be no late answer.
    wait_until(visual, "the read to reach the server", |_| server.arrived.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    assert!(qp_facts(&app, visual).is_none(), "the server has not answered");
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(weak.upgrade().is_none(), "nothing keeps the card, so nothing applies its read");
    // The server answers late.
    {
        let (open, changed) = &*gate;
        *open.lock().unwrap() = true;
        changed.notify_all();
    }
    wait_until(visual, "the late answer", |_| server.asked().len() >= 3);
    settle(visual);
    assert_eq!(app.read_with(visual, |this, _| this.quick_preview.facts_len()), 0, "the answer of a dropped card is not cached");
    assert!(qp_card(&app, visual).is_none());

    // The pointer leaving a hover card drops it the same way.
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(&collection)).unwrap();
    hover_row(visual, index);
    assert!(visual.debug_bounds("quick-preview").is_some());
    visual.simulate_mouse_move(gpui::point(gpui::px(2.0), gpui::px(2.0)), None, Default::default());
    visual.executor().advance_clock(Duration::from_millis(700));
    settle(visual);
    assert!(visual.debug_bounds("quick-preview").is_none());
}

fn qp_key_info(type_name: &str, length: i64, memory: Option<i64>) -> crate::redis::KeyInfo {
    crate::redis::KeyInfo { type_name: type_name.into(), ttl: Some(3_600), length: Some(length), encoding: Some("listpack".into()), memory }
}

#[gpui::test]
fn a_redis_key_card_shows_type_ttl_count_encoding_and_memory_and_a_namespace_has_none(cx: &mut TestAppContext) {
    let (app, visual) = redis_scenario_app(cx);
    let key = fixture_key_node("user:1001");
    assert!(app.read_with(visual, |this, _| this.quick_preview_supported(&key)));
    // The fixture server answers key info itself.
    qp_click(&app, visual, &key);
    visual.simulate_keystrokes("space");
    settle(visual);
    let facts = qp_facts(&app, visual).expect("the fixture answers at once");
    assert_eq!(facts.value("Type"), Some("hash"), "{}", facts.text());
    assert!(facts.value("Time to live").is_some() && facts.value("Encoding").is_some() && facts.value("Memory").is_some() && facts.value("Elements").is_some());
    visual.simulate_keystrokes("escape");

    // One read through the driver's key-info call; the value is never asked for.
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = std::sync::Arc::clone(&asked);
    app.update(visual, move |this, _| {
        this.quick_preview.redis_info = Some(std::sync::Arc::new(move |key_raw: &str| {
            log.lock().unwrap().push(key_raw.to_owned());
            Ok(Some(qp_key_info("hash", 4, Some(2048))))
        }));
        this.quick_preview.forget();
    });
    visual.simulate_keystrokes("space");
    wait_until(visual, "the key's facts", |visual| qp_facts(&app, visual).is_some());
    let facts = qp_facts(&app, visual).unwrap();
    for (label, value) in [("Database", "db0"), ("Type", "hash"), ("Time to live", "1h 0m"), ("Elements", "4 fields"), ("Encoding", "listpack"), ("Memory", "2.0 KB")] {
        assert_eq!(facts.value(label), Some(value), "{label} in {}", facts.text());
    }
    assert!(facts.notes.is_empty());
    assert_eq!(asked.lock().unwrap().clone(), [crate::redis::encode_key(b"user:1001")]);
    assert_eq!(qp_reads(&app, visual), 1);
    visual.simulate_keystrokes("escape");
    visual.simulate_keystrokes("space");
    settle(visual);
    assert_eq!(qp_reads(&app, visual), 1, "cached");

    // Memory the server would not say: left out, with one line.
    visual.simulate_keystrokes("escape");
    app.update(visual, |this, _| {
        this.quick_preview.redis_info = Some(std::sync::Arc::new(|_: &str| Ok(Some(qp_key_info("string", 11, None)))));
        this.quick_preview.forget();
    });
    visual.simulate_keystrokes("space");
    wait_until(visual, "the facts without memory", |visual| qp_facts(&app, visual).is_some());
    let facts = qp_facts(&app, visual).unwrap();
    assert!(facts.value("Memory").is_none() && facts.value("Elements") == Some("11 bytes"), "{}", facts.text());
    assert_eq!(facts.notes, ["Memory usage is not available for this key."]);

    // A key that is gone says so.
    visual.simulate_keystrokes("escape");
    app.update(visual, |this, _| {
        this.quick_preview.redis_info = Some(std::sync::Arc::new(|_: &str| Err("This key no longer exists".into())));
        this.quick_preview.forget();
    });
    visual.simulate_keystrokes("space");
    wait_until(visual, "the error", |visual| qp_error(&app, visual).is_some());
    visual.simulate_keystrokes("escape");

    // A namespace (folder) has no card, hovered or by Space.
    let folder = app.read_with(visual, |this, _| this.navigator.visible_rows().into_iter().find(|row| row.label == "cache (13)")).expect("the cache folder");
    assert!(!app.read_with(visual, |this, _| this.quick_preview_supported(&folder.id)));
    qp_click(&app, visual, &folder.id);
    visual.simulate_keystrokes("space");
    assert!(qp_card(&app, visual).is_none());
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(&folder.id)).unwrap();
    hover_row(visual, index);
    assert!(visual.debug_bounds("quick-preview").is_none());
}

/// Every connection kind, once: adding one to `ConnectionKind` stops this from compiling until the card of its rows is decided.
const QP_KINDS: [ConnectionKind; 15] = [
    ConnectionKind::Postgres,
    ConnectionKind::Sqlite,
    ConnectionKind::Mongodb,
    ConnectionKind::Mysql,
    ConnectionKind::Mariadb,
    ConnectionKind::Redis,
    ConnectionKind::Clickhouse,
    ConnectionKind::Duckdb,
    ConnectionKind::Mssql,
    ConnectionKind::Oracle,
    ConnectionKind::Db2,
    ConnectionKind::Firebird,
    ConnectionKind::Trino,
    ConnectionKind::Cassandra,
    ConnectionKind::Elasticsearch,
];

/// The card of the object rows of a kind: its columns (a SQL driver describes tables, views, materialized views and the like), a
/// collection's facts, a key's facts. No kind is left without one.
enum QpObjectCard {
    Columns,
    Collection,
    Key,
}

fn qp_object_card(kind: ConnectionKind) -> QpObjectCard {
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Sqlite
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Clickhouse
        | ConnectionKind::Duckdb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird
        | ConnectionKind::Trino
        | ConnectionKind::Cassandra
        | ConnectionKind::Elasticsearch
        | ConnectionKind::Kafka
        | ConnectionKind::Dynamodb => QpObjectCard::Columns,
        ConnectionKind::Mongodb => QpObjectCard::Collection,
        ConnectionKind::Redis => QpObjectCard::Key,
        ConnectionKind::Nats => QpObjectCard::Columns,
    }
}

#[gpui::test]
fn every_connection_kind_and_preset_has_a_connection_card_and_a_card_for_its_objects(cx: &mut TestAppContext) {
    // The list holds each kind once, and every kind (the match above has no wildcard).
    let mut seen = QP_KINDS.iter().map(|kind| format!("{kind:?}")).collect::<Vec<_>>();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), QP_KINDS.len());
    let (app, visual, ..) = oa_pg(cx);
    let mut made = Vec::new();
    app.update(visual, |this, _| {
        let mut add = |kind: ConnectionKind, name: String, preset: Option<&'static engine_connect::preset::Preset>| {
            let uri = if kind.is_file_database() { format!("{}:///tmp/qp-card.db", kind.expected_scheme()) } else { format!("{}://card-user:card-secret@db.example.test/card", kind.expected_scheme()) };
            let saved = SavedConnection { id: uuid::Uuid::new_v4(), name, uri, kind, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset };
            made.push((kind, saved.id.to_string(), preset));
            this.saved_connections.push(saved);
        };
        for kind in QP_KINDS {
            add(kind, format!("{kind:?} card"), None);
        }
        for preset in engine_connect::preset::PRESETS {
            add(preset.kind, format!("{} card", preset.label), Some(preset));
        }
    });
    for (kind, id, preset) in &made {
        let (card, row) = app.read_with(visual, |this, _| (this.connection_facts(id), this.quick_preview_row(&NavigatorNodeId::Connection { connection: id.clone() })));
        let card = card.unwrap_or_else(|| panic!("{kind:?} has a connection card"));
        assert!(row, "{kind:?}: the connection row shows it");
        for label in ["Type", "Driver", "Read only", "Agent access"] {
            assert!(card.value(label).is_some(), "{kind:?}: {label} in {}", card.text());
        }
        if let Some(preset) = preset {
            assert_eq!(card.value("Type"), Some(preset.label), "a preset rides on its driver's card and names itself");
        }
        assert!(!card.text().contains("card-secret"), "{kind:?}: {}", card.text());
        // The card of the objects of the kind.
        match qp_object_card(*kind) {
            QpObjectCard::Columns => assert!(crate::sql_ddl::dialect_for(*kind).is_some() || *kind == ConnectionKind::Elasticsearch, "{kind:?}: its tables are described through the SQL driver"),
            QpObjectCard::Collection => {
                let mut server = crate::app::quick_facts::FixtureMongo { indexes: Ok(vec![qp_index("_id_", &[("_id", "1")], false)]) };
                let facts = crate::app::quick_facts::read_collection(&mut server, "card", "things").expect("the fixture server answers");
                assert!(facts.value("Documents").is_some() && facts.list_heading.is_some(), "{}", facts.text());
            }
            QpObjectCard::Key => {
                let facts = crate::app::quick_facts::redis_facts("card:1", "0", &qp_key_info("list", 3, Some(100)));
                assert_eq!(facts.value("Elements"), Some("3 items"), "{}", facts.text());
            }
        }
    }
}

/// Schema Compare, the finders and the query builder are N/A on Cassandra and ScyllaDB (see `schema_compare_supported`), but Quick Preview
/// and the Data Dictionary only describe tables: they stay.
#[gpui::test]
fn cassandra_keeps_the_quick_preview_and_the_data_dictionary_without_the_schema_compare(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let id = app.update(visual, |this, _| {
        let saved = SavedConnection {
            id: uuid::Uuid::new_v4(),
            name: "cql".into(),
            uri: "cassandra://db.example.test/shop".into(),
            kind: ConnectionKind::Cassandra,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        };
        let id = saved.id.to_string();
        this.saved_connections.push(saved);
        id
    });
    app.read_with(visual, |this, _| {
        assert!(this.sql_describe_supported(&id));
        assert!(!this.schema_compare_supported(&id));
        let keyspace = NavigatorNodeId::Database { connection: id.clone(), database: "shop".into() };
        assert!(this.schema_compare_namespace_of(&keyspace).is_none(), "no schema compare of a keyspace");
        let namespace = this.sql_describe_namespace_of(&keyspace).expect("a keyspace is a scope of the dictionary");
        assert_eq!((namespace.database.as_str(), namespace.schema.as_str()), ("shop", "shop"));
        assert!(matches!(this.data_dictionary_scope_of(&keyspace), Some(crate::app::data_dictionary::Scope::Sql(_))));
    });
}

// ---- live: the real MongoDB driver against a private server ------------------------------------------------------------------------------
//
//   TABLEX_TEST_MONGO_URI=mongodb://127.0.0.1:<port> cargo nextest run -p tablex-gpui live_mongodb_the_collection_card --run-ignored all
//
// Data lives in one database of this process's own name, dropped at the end.

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MONGO_URI (a MongoDB container)"]
fn live_mongodb_the_collection_card_reads_stats_indexes_and_a_view(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_MONGO_URI") else {
        eprintln!("skipped: set TABLEX_TEST_MONGO_URI to a dedicated container URI");
        return;
    };
    let rig = nav_rig(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let session = rig.session.clone();
    let database = format!("tablex_qp_live_{}", std::process::id());
    let run = |command: serde_json::Value| {
        let runner = session.query_runner().expect("a runner");
        let request = serde_json::json!({ "operation_id": runner.operation_id().0, "database": database, "command": command, "read_only": false });
        runner.mongo_command(&request.to_string()).unwrap_or_else(|error| panic!("{command}: {error}"))
    };
    run(serde_json::json!({ "insert": "things", "documents": [{ "_id": 1, "name": "a" }, { "_id": 2, "name": "b" }, { "_id": 3, "name": "c" }] }));
    run(serde_json::json!({ "createIndexes": "things", "indexes": [{ "key": { "name": 1 }, "name": "name_1", "unique": true }] }));
    run(serde_json::json!({ "create": "things_view", "viewOn": "things", "pipeline": [{ "$match": { "_id": { "$gt": 1 } } }] }));
    let mut source = crate::app::data_dictionary::job::SessionMongo::new(session.clone(), database.clone(), None);
    let collection = crate::app::quick_facts::read_collection(&mut source, &database, "things");
    let view = crate::app::quick_facts::read_collection(&mut source, &database, "things_view");
    run(serde_json::json!({ "dropDatabase": 1 }));
    let collection = collection.expect("the collection card");
    assert_eq!(collection.value("Type"), Some("Collection"), "{}", collection.text());
    assert_eq!(collection.value("Documents"), Some("3"), "{}", collection.text());
    assert!(collection.value("Data size").is_some() && collection.value("Storage size").is_some(), "{}", collection.text());
    assert!(collection.value("Validator").is_none(), "{}", collection.text());
    assert_eq!(collection.list.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), ["_id_", "name_1"], "{:?}", collection.list);
    assert_eq!(collection.list[1].marks, ["unique"]);
    assert!(collection.notes.is_empty(), "{:?}", collection.notes);
    let view = view.expect("the view card");
    assert_eq!((view.value("Type"), view.value("View on"), view.value("Pipeline")), (Some("View"), Some("things"), Some("1 stage")), "{}", view.text());
}
