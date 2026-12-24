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
    wait_until(visual, "the hover card", |visual| visual.debug_bounds("quick-preview").is_some());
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

// ---- the card under the pointer ------------------------------------------------------------------------------------------------------

use crate::app::quick_preview::CARD_RENDERS;

fn qp_card_renders() -> u64 {
    CARD_RENDERS.with(std::cell::Cell::get)
}

fn qp_advance(visual: &mut gpui::VisualTestContext, millis: u64) {
    visual.executor().advance_clock(Duration::from_millis(millis));
    visual.run_until_parked();
}

/// Moves the pointer onto the row at `index`, and lets no time pass.
fn qp_point_at(visual: &mut gpui::VisualTestContext, index: usize) {
    let row = visual.debug_bounds(d3_sel(format!("sidebar-row-{index}"))).expect("the row is drawn");
    visual.simulate_mouse_move(gpui::point(row.left() + gpui::px(80.0), row.center().y), None, Default::default());
    visual.run_until_parked();
}

fn qp_move(visual: &mut gpui::VisualTestContext, x: gpui::Pixels, y: gpui::Pixels) {
    visual.simulate_mouse_move(gpui::point(x, y), None, Default::default());
    visual.run_until_parked();
}

/// The pointer goes far from the tree and stays until the card it left has gone.
fn qp_away(visual: &mut gpui::VisualTestContext) {
    qp_move(visual, gpui::px(900.0), gpui::px(2.0));
    qp_advance(visual, 250);
}

fn qp_index_of(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) -> usize {
    app.read_with(visual, |this, _| this.navigator.visible_index(id)).expect("a visible row")
}

/// The card on screen says `name` at its top.
fn qp_shows(visual: &mut gpui::VisualTestContext, name: &str) -> bool {
    visual.debug_bounds("quick-preview").is_some() && ns_has(visual, format!("sidebar-tooltip-name {name}"))
}

fn qp_name(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, index: usize) -> String {
    app.read_with(visual, |this, _| this.quick_preview_title(&this.navigator.visible_rows()[index].id))
}

/// A MongoDB connection over a server that answers at once, or when the gate opens.
fn qp_mongo(cx: &mut TestAppContext, gated: bool) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, FakeMongo, usize) {
    let (app, visual) = mongo_admin_app(cx);
    let mut server = FakeMongo::new(serde_json::json!({ "name": "things", "type": "collection", "options": {} }), Ok(Some(qp_stats())));
    server.gate = gated.then(Default::default);
    qp_serve(&app, visual, &server);
    let first = connection_row_index(&app, visual, "fixture_collection_00");
    qp_away(visual);
    (app, visual, server, first)
}

fn qp_open_gate(server: &FakeMongo) {
    let (open, changed) = &**server.gate.as_ref().expect("a gated server");
    *open.lock().unwrap() = true;
    changed.notify_all();
}

#[gpui::test]
fn the_hover_card_is_beside_the_tree_level_with_its_row_and_stays_inside_the_window(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let orders = oa_pg_object("orders");
    let index = qp_index_of(&app, visual, &orders);
    hover_row(visual, index);
    let (row, card) = (qp_row_bounds(&app, visual, &orders), visual.debug_bounds("quick-preview").expect("the card is drawn"));
    assert!(card.left() >= row.right() + gpui::px(7.0) && card.left() <= row.right() + gpui::px(9.0), "8 px right of the tree: {card:?} against {row:?}");
    assert!((card.top() - row.top()).abs() <= gpui::px(1.0), "level with its row: {card:?} against {row:?}");
    assert!(card.size.width >= gpui::px(200.0) && card.size.width <= gpui::px(520.0), "as wide as its columns: {card:?}");

    // A window too short for the card below its row: it moves up as far as it must, still beside the tree.
    qp_away(visual);
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    let height = qp_row_bounds(&app, visual, &orders).bottom() + gpui::px(10.0);
    visual.simulate_resize(gpui::size(gpui::px(1280.0), height));
    settle(visual);
    let index = qp_index_of(&app, visual, &orders);
    hover_row(visual, index);
    let (row, card) = (qp_row_bounds(&app, visual, &orders), visual.debug_bounds("quick-preview").expect("the card is drawn"));
    assert!(card.bottom() <= height - gpui::px(7.0) && card.top() < row.top(), "moved up into the window: {card:?} against {row:?} in {height:?}");
    assert!(card.left() >= row.right(), "not over the tree: {card:?}");

    // Facts: no wider than their card's maximum, whatever the values are.
    qp_away(visual);
    app.update(visual, |this, cx| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().uri =
            format!("postgres://app@{}.example.test:5432/shop", "a-very-long-host-label".repeat(12));
        cx.notify();
    });
    settle(visual);
    let index = qp_index_of(&app, visual, &connection);
    hover_row(visual, index);
    let card = visual.debug_bounds("quick-preview").expect("the connection card");
    assert!(card.size.width > gpui::px(300.0) && card.size.width <= gpui::px(440.0), "a long value is cut at the maximum: {card:?}");
}

#[gpui::test]
fn with_a_card_open_the_next_row_takes_its_place_without_closing_and_without_the_delay(cx: &mut TestAppContext) {
    let (app, visual, _server, first) = qp_mongo(cx, false);
    let (a, b) = (qp_name(&app, visual, first), qp_name(&app, visual, first + 1));
    qp_point_at(visual, first);
    qp_advance(visual, 500);
    wait_until(visual, "the first card", |visual| qp_shows(visual, &a));

    // Not read yet: the old card stays while the pointer rests and the new one is read, and there is never a moment without a card.
    qp_point_at(visual, first + 1);
    assert!(qp_shows(visual, &a), "the old card waits for the new one");
    qp_advance(visual, 100);
    let start = std::time::Instant::now();
    while !qp_shows(visual, &b) {
        assert!(visual.debug_bounds("quick-preview").is_some() && visual.debug_bounds("quick-preview-loading").is_none(), "no gap and no loading frame");
        assert!(start.elapsed() < Duration::from_secs(10), "the second card never came");
        std::thread::sleep(Duration::from_millis(2));
        visual.run_until_parked();
    }
    assert_eq!(qp_reads(&app, visual), 2);

    // Read already: as soon as the pointer is still on it.
    qp_point_at(visual, first);
    qp_advance(visual, 99);
    assert!(qp_shows(visual, &b), "the pointer may only be passing");
    qp_advance(visual, 1);
    assert!(qp_shows(visual, &a));
    assert_eq!(qp_reads(&app, visual), 2);
}

#[gpui::test]
fn a_quick_answer_shows_no_loading_frame_and_a_slow_one_shows_the_name_after_a_while(cx: &mut TestAppContext) {
    let (app, visual, server, first) = qp_mongo(cx, true);
    let a = qp_name(&app, visual, first);
    qp_point_at(visual, first);
    qp_advance(visual, 500);
    assert!(visual.debug_bounds("quick-preview").is_none(), "nothing until the answer");
    qp_advance(visual, 250);
    assert!(visual.debug_bounds("quick-preview").is_none());
    qp_advance(visual, 100);
    assert!(qp_shows(visual, &a) && visual.debug_bounds("quick-preview-loading").is_some(), "a slow read shows the frame with the name");
    qp_open_gate(&server);
    wait_until(visual, "the facts", |visual| visual.debug_bounds("quick-preview-facts").is_some());
    assert!(visual.debug_bounds("quick-preview-loading").is_none());

    // A connection needs no read: its card is whole as soon as the pointer has rested.
    let reads = qp_reads(&app, visual);
    qp_away(visual);
    let connection = qp_index_of(&app, visual, &NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
    qp_point_at(visual, connection);
    qp_advance(visual, 499);
    assert!(visual.debug_bounds("quick-preview").is_none(), "the pointer has not rested yet");
    qp_advance(visual, 1);
    assert!(visual.debug_bounds("quick-preview-facts").is_some() && visual.debug_bounds("quick-preview-loading").is_none());
    assert_eq!(qp_reads(&app, visual), reads);

    // What was read is whole at once too.
    qp_away(visual);
    qp_point_at(visual, first);
    qp_advance(visual, 500);
    assert!(qp_shows(visual, &a) && visual.debug_bounds("quick-preview-facts").is_some());
}

#[gpui::test]
fn a_sweep_over_many_rows_reads_only_the_row_the_pointer_rests_on(cx: &mut TestAppContext) {
    let (app, visual, _server, first) = qp_mongo(cx, false);
    for index in first..first + 10 {
        qp_point_at(visual, index);
        qp_advance(visual, 30);
    }
    assert_eq!(qp_reads(&app, visual), 0, "no read while the pointer moves");
    qp_advance(visual, 500);
    wait_until(visual, "the card", |visual| visual.debug_bounds("quick-preview-facts").is_some());
    assert_eq!(qp_reads(&app, visual), 1);

    // With a card open, back up the list to the first collection.
    for index in (first..first + 9).rev() {
        qp_point_at(visual, index);
        qp_advance(visual, 30);
    }
    assert_eq!(qp_reads(&app, visual), 1);
    let last = qp_name(&app, visual, first);
    qp_advance(visual, 100);
    wait_until(visual, "the card of the row the pointer stopped on", |visual| qp_shows(visual, &last));
    assert_eq!(qp_reads(&app, visual), 2);
}

#[gpui::test]
fn the_hover_card_goes_on_a_press_a_scroll_a_key_a_lost_focus_and_when_the_pointer_leaves(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let row = NavigatorNodeId::Connection { connection: OA_PG.into() };
    let index = qp_index_of(&app, visual, &row);
    let folder = app.read_with(visual, |this, _| this.navigator.visible_rows().iter().position(|row| row.label == "Tables")).expect("a row with no card");
    let at = qp_row_bounds(&app, visual, &row).center();
    type Act<'a> = (&'a str, &'a dyn Fn(&mut gpui::VisualTestContext));
    let gone: [Act; 7] = [
        ("leaving the tree", &|visual| qp_away(visual)),
        ("a row with no card", &|visual| {
            qp_point_at(visual, folder);
            qp_advance(visual, 200);
        }),
        ("a press", &|visual| visual.simulate_mouse_down(at, gpui::MouseButton::Left, Default::default())),
        ("a right press", &|visual| visual.simulate_mouse_down(at, gpui::MouseButton::Right, Default::default())),
        ("a scroll", &|visual| visual.simulate_event(gpui::ScrollEvent { position: at, delta: gpui::ScrollDelta::Lines(gpui::point(0.0, -1.0)), ..Default::default() })),
        ("a key", &|visual| visual.simulate_keystrokes("shift-f7")),
        ("the window losing the focus", &|visual| visual.deactivate_window()),
    ];
    for (what, act) in gone {
        visual.update(|window, _| window.activate_window());
        qp_away(visual);
        hover_row(visual, index);
        assert!(visual.debug_bounds("quick-preview").is_some(), "{what}: the card is open");
        act(visual);
        visual.run_until_parked();
        assert!(visual.debug_bounds("quick-preview").is_none(), "{what} closes it");
        visual.simulate_mouse_up(at, gpui::MouseButton::Left, Default::default());
        visual.simulate_keystrokes("escape");
        settle(visual);
    }

    // A key before the pointer has rested: no card comes.
    qp_away(visual);
    qp_point_at(visual, index);
    visual.simulate_keystrokes("shift-f7");
    qp_advance(visual, 1000);
    assert!(visual.debug_bounds("quick-preview").is_none());

    // The arrows scroll the tree under a still pointer: the rows that pass under it get no card.
    visual.update(|window, _| window.activate_window());
    qp_away(visual);
    qp_click(&app, visual, &row);
    qp_away(visual);
    qp_point_at(visual, index);
    for _ in 0..60 {
        visual.simulate_keystrokes("down");
    }
    visual.run_until_parked();
    qp_advance(visual, 1000);
    assert!(visual.debug_bounds("quick-preview").is_none());
}

#[gpui::test]
fn an_unrelated_change_in_the_app_does_not_redraw_the_card(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let index = qp_index_of(&app, visual, &NavigatorNodeId::Connection { connection: OA_PG.into() });
    qp_point_at(visual, index);
    qp_advance(visual, 500);
    assert!(visual.debug_bounds("quick-preview").is_some());
    let renders = qp_card_renders();
    for _ in 0..3 {
        app.update(visual, |_, cx| cx.notify());
        visual.run_until_parked();
    }
    assert_eq!(qp_card_renders(), renders, "the card replays its last frame");
    assert!(visual.debug_bounds("quick-preview").is_some(), "and is still there");

    // The same for the card Space opened.
    qp_away(visual);
    qp_click(&app, visual, &NavigatorNodeId::Connection { connection: OA_PG.into() });
    qp_away(visual);
    visual.simulate_keystrokes("space");
    visual.run_until_parked();
    let renders = qp_card_renders();
    app.update(visual, |_, cx| cx.notify());
    visual.run_until_parked();
    assert_eq!(qp_card_renders(), renders);
}

/// A catalog whose estimates arrive when the gate opens.
struct QpEstimates(std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl crate::sql_account::catalog::CatalogSession for QpEstimates {
    fn rows(&mut self, _sql: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let (open, changed) = &*self.0;
        let mut open = open.lock().unwrap();
        while !*open {
            open = changed.wait(open).unwrap();
        }
        Ok(vec![["items", "r", "1200000", "47185920", "Things in stock"].iter().map(|part| Some(part.to_string())).collect()])
    }
}

#[gpui::test]
fn estimates_that_arrive_late_redraw_the_card_that_is_open(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ACTIONS_SEED);
    let mut rig = oa_rig(cx, &db);
    let items = oa_table(&rig, "items");
    let (app, key) = (rig.app.clone(), rig.key.clone());
    let gate: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)> = Default::default();
    let answer = gate.clone();
    app.update(rig.visual, |this, _| {
        // The tree is the SQLite one; the connection says PostgreSQL, which is what decides that estimates are read.
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().kind = ConnectionKind::Postgres;
        this.table_stats_injected = Some(std::sync::Arc::new(move |_: Option<&str>| -> Box<dyn crate::sql_account::catalog::CatalogSession + Send> { Box::new(QpEstimates(answer.clone())) }));
    });
    rig.click_node(&items, "sidebar-row");
    rig.visual.simulate_keystrokes("space");
    wait_until(rig.visual, "the columns", |visual| qp_columns(&app, visual).is_some());
    settle(rig.visual);
    let (renders, before) = (qp_card_renders(), rig.visual.debug_bounds("quick-preview").expect("the card"));
    {
        let (open, changed) = &*gate;
        *open.lock().unwrap() = true;
        changed.notify_all();
    }
    wait_until(rig.visual, "the estimates on the card", |visual| visual.debug_bounds("quick-preview").is_some_and(|card| card.size.height > before.size.height));
    assert!(qp_card_renders() > renders);
}

#[gpui::test]
fn with_the_setting_off_resting_on_a_row_shows_nothing_and_reads_nothing_but_space_still_opens_the_card(cx: &mut TestAppContext) {
    let (app, visual, _server, first) = qp_mongo(cx, false);
    tools_save_settings(&app, visual, |settings| settings.navigation.show_hover_details = false);
    settle(visual);
    let name = qp_name(&app, visual, first);
    hover_row(visual, first);
    assert!(visual.debug_bounds("quick-preview").is_none(), "no card");
    assert_eq!(qp_reads(&app, visual), 0, "and no read");
    // A tooltip refreshes the window when it opens, even an empty one: a name that fits has none to open.
    qp_away(visual);
    qp_point_at(visual, first);
    let renders = crate::app::navigator_ui::sidebar_renders();
    qp_advance(visual, 1000);
    assert_eq!(crate::app::navigator_ui::sidebar_renders(), renders, "a name that fits has no tooltip");
    let collection = qp_collection(&app, visual);
    qp_click(&app, visual, &collection);
    visual.simulate_keystrokes("space");
    wait_until(visual, "Space's card", |visual| qp_shows(visual, &name));
    visual.simulate_keystrokes("escape");

    // A name the sidebar cuts is said whole.
    let long = "a_connection_with_a_name_far_wider_than_the_sidebar_can_hold".to_owned();
    app.update(visual, |this, cx| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::MONGO_ID)).unwrap().name = long.clone();
        let saved = this.saved_connections.to_vec();
        this.navigator.set_connections(saved);
        cx.notify();
    });
    settle(visual);
    let index = qp_index_of(&app, visual, &NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
    qp_away(visual);
    hover_row(visual, index);
    assert!(visual.debug_bounds("quick-preview").is_none());
    assert!(ns_has(visual, format!("sidebar-tooltip-name {long}")), "the plain tooltip has the whole name");

    // Back on, at once.
    tools_save_settings(&app, visual, |settings| settings.navigation.show_hover_details = true);
    qp_away(visual);
    hover_row(visual, index);
    assert!(visual.debug_bounds("quick-preview-facts").is_some());
}

#[test]
fn the_hover_details_setting_is_on_without_its_key_and_with_a_value_it_cannot_read() {
    let read = |json: &str| serde_json::from_str::<crate::settings::Settings>(json).expect("the file still loads").navigation;
    assert!(read("{}").show_hover_details);
    assert!(read(r#"{"navigation":{"single_click_opens":true}}"#).show_hover_details);
    assert!(!read(r#"{"navigation":{"show_hover_details":false}}"#).show_hover_details);
    let odd = read(r#"{"navigation":{"show_hover_details":"sometimes","single_click_opens":true}}"#);
    assert!(odd.show_hover_details && odd.single_click_opens, "the rest of the file is kept");
    let found = crate::settings::registry::registry().iter().filter(|setting| setting.matches("hovering")).map(|setting| setting.id).collect::<Vec<_>>();
    assert!(found.contains(&"navigation.show_hover_details"), "{found:?}");
}

/// The card of the connection row, open, with the row's and the card's bounds.
fn qp_open_connection_card(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> (gpui::Bounds<gpui::Pixels>, gpui::Bounds<gpui::Pixels>) {
    let row = NavigatorNodeId::Connection { connection: OA_PG.into() };
    qp_away(visual);
    let index = qp_index_of(app, visual, &row);
    qp_point_at(visual, index);
    qp_advance(visual, 500);
    (qp_row_bounds(app, visual, &row), visual.debug_bounds("quick-preview").expect("the card is open"))
}

#[gpui::test]
fn the_pointer_can_go_from_its_row_onto_the_card_which_stays_until_the_pointer_leaves_both(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let (row, card) = qp_open_connection_card(&app, visual);
    // Between the tree and the card: the pointer is on neither for a moment.
    qp_move(visual, card.left() - gpui::px(4.0), row.center().y);
    qp_advance(visual, 150);
    assert!(visual.debug_bounds("quick-preview").is_some(), "a grace to get there");
    qp_move(visual, card.center().x, card.center().y);
    qp_advance(visual, 5000);
    assert!(visual.debug_bounds("quick-preview").is_some(), "it stays while the pointer is on it");

    // Presses and a scroll on the card are its own.
    visual.simulate_click(card.center(), Default::default());
    visual.simulate_mouse_down(card.center(), gpui::MouseButton::Right, Default::default());
    visual.simulate_mouse_up(card.center(), gpui::MouseButton::Right, Default::default());
    visual.simulate_event(gpui::ScrollEvent { position: card.center(), delta: gpui::ScrollDelta::Lines(gpui::point(0.0, -3.0)), ..Default::default() });
    visual.run_until_parked();
    assert!(visual.debug_bounds("quick-preview").is_some());

    // Back to its row and onto it again, then away from both.
    qp_move(visual, row.left() + gpui::px(80.0), row.center().y);
    qp_advance(visual, 1000);
    assert!(visual.debug_bounds("quick-preview").is_some());
    qp_move(visual, card.center().x, card.center().y);
    qp_advance(visual, 1000);
    qp_move(visual, gpui::px(900.0), gpui::px(600.0));
    qp_advance(visual, 199);
    assert!(visual.debug_bounds("quick-preview").is_some(), "the same grace on the way out");
    qp_advance(visual, 1);
    assert!(visual.debug_bounds("quick-preview").is_none());

    // What closes it at once does so during the grace and on the card.
    let (row, _) = qp_open_connection_card(&app, visual);
    qp_move(visual, gpui::px(900.0), row.center().y + gpui::px(300.0));
    visual.simulate_mouse_down(gpui::point(gpui::px(900.0), row.center().y + gpui::px(300.0)), gpui::MouseButton::Left, Default::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("quick-preview").is_none(), "a press outside it");
    visual.simulate_mouse_up(gpui::point(gpui::px(900.0), row.center().y + gpui::px(300.0)), gpui::MouseButton::Left, Default::default());
    settle(visual);
    let (_, card) = qp_open_connection_card(&app, visual);
    qp_move(visual, card.center().x, card.center().y);
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    assert!(visual.debug_bounds("quick-preview").is_none(), "a key");
    visual.update(|window, _| window.activate_window());
    let (_, card) = qp_open_connection_card(&app, visual);
    qp_move(visual, card.center().x, card.center().y);
    visual.deactivate_window();
    visual.run_until_parked();
    assert!(visual.debug_bounds("quick-preview").is_none(), "the window losing the focus");
}

#[gpui::test]
fn rows_crossed_on_the_way_to_the_card_do_not_take_its_place(cx: &mut TestAppContext) {
    let (app, visual, _server, first) = qp_mongo(cx, false);
    let (a, b) = (qp_name(&app, visual, first), qp_name(&app, visual, first + 1));
    // Both read, so that nothing but the pointer's rest is in the way.
    for (index, name) in [(first + 1, &b), (first, &a)] {
        qp_away(visual);
        qp_point_at(visual, index);
        qp_advance(visual, 500);
        wait_until(visual, "a card", |visual| qp_shows(visual, name));
    }
    let card = visual.debug_bounds("quick-preview").expect("the card");
    let row = |visual: &mut gpui::VisualTestContext, index: usize| visual.debug_bounds(d3_sel(format!("sidebar-row-{index}"))).expect("the row");

    // Slantwise to the card: slowly, so longer in the second row than a still pointer would need.
    let y = row(visual, first + 1).center().y;
    for step in 0..8 {
        qp_move(visual, gpui::px(80.0 + 20.0 * step as f32), y);
        qp_advance(visual, 60);
        assert!(qp_shows(visual, &a), "a moving pointer takes no card's place (step {step})");
    }
    let third = row(visual, first + 2).center().y;
    qp_move(visual, gpui::px(250.0), third);
    qp_move(visual, card.left() - gpui::px(3.0), third);
    qp_move(visual, card.left() + gpui::px(30.0), third);
    qp_advance(visual, 1000);
    assert!(qp_shows(visual, &a), "on the card: it is the one the pointer set out for");

    // Back on the tree, still on the second row: its card.
    qp_move(visual, gpui::px(80.0), y);
    qp_advance(visual, 100);
    assert!(qp_shows(visual, &b));
}

#[gpui::test]
fn the_card_takes_the_mouse_from_what_lies_under_it(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "populated");
    visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(800.0)));
    settle(visual);
    let connection = app.read_with(visual, |this, _| this.navigator.visible_rows().into_iter().map(|row| row.id).find(|id| matches!(id, NavigatorNodeId::Connection { .. }))).expect("a connection row");
    qp_click(&app, visual, &connection);
    visual.simulate_keystrokes("space");
    settle(visual);
    let card = visual.debug_bounds("quick-preview").expect("Space's card");
    let under = (0..20)
        .flat_map(|row| (0..4).map(move |column| (row, column)))
        .find(|(row, column)| visual.debug_bounds(d3_sel(format!("grid-body-cell-{row}-{column}"))).is_some_and(|cell| card.contains(&cell.center())));
    let (row, column) = under.expect("a grid cell under the card");
    let at = drag_cell(visual, row, column);
    app.update(visual, |this, _| this.av().grid_ui.selection.borrow_mut().clear());
    visual.simulate_click(at, Default::default());
    visual.run_until_parked();
    assert_eq!(drag_range(&app, visual), None, "the click stops at the card");
    visual.simulate_event(gpui::ScrollEvent { position: at, delta: gpui::ScrollDelta::Lines(gpui::point(0.0, -5.0)), ..Default::default() });
    settle(visual);
    assert_eq!(drag_cell(visual, row, column), at, "and so does a scroll");
    assert!(visual.debug_bounds("quick-preview").is_some(), "a press on it does not close it");

    // Without the card the same press and scroll reach the grid.
    visual.simulate_keystrokes("escape");
    qp_click(&app, visual, &connection);
    visual.simulate_keystrokes("escape");
    qp_away(visual);
    visual.simulate_click(at, Default::default());
    visual.run_until_parked();
    assert_eq!(drag_range(&app, visual), Some(((row, column), (row, column))));
    visual.simulate_event(gpui::ScrollEvent { position: at, delta: gpui::ScrollDelta::Lines(gpui::point(0.0, -5.0)), ..Default::default() });
    settle(visual);
    assert!(visual.debug_bounds(d3_sel(format!("grid-body-cell-{row}-{column}"))).is_none_or(|cell| cell.center() != at), "the grid scrolled");
}

#[gpui::test]
fn text_too_long_for_its_column_wraps_and_the_columns_stay_in_step(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let long = format!("{}.example.test", "a-very-long-host-label".repeat(5));
    app.update(visual, |this, cx| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().uri = format!("postgres://app@{long}:5432/shop");
        cx.notify();
    });
    settle(visual);
    let (_, card) = qp_open_connection_card(&app, visual);
    let (label, value) = (visual.debug_bounds("quick-preview-label Host").unwrap(), visual.debug_bounds("quick-preview-fact Host").unwrap());
    assert!(value.size.height > gpui::px(18.0) && value.size.height <= gpui::px(54.0), "two or three lines: {value:?}");
    assert!(value.right() <= card.right() && label.top() == value.top(), "inside the card, beside its label: {label:?} {value:?} {card:?}");
    let (user, type_value) = (visual.debug_bounds("quick-preview-fact User").unwrap(), visual.debug_bounds("quick-preview-fact Type").unwrap());
    assert!(user.size.height == gpui::px(18.0) && user.left() == value.left() && type_value.left() == value.left(), "one column of values: {user:?} {type_value:?} {value:?}");
    assert!(user.top() >= value.bottom(), "the next row starts below the wrapped one");

    // A table: a long column name and a long comment, each on more lines, the columns still in step.
    let orders = oa_pg_object("orders");
    let mut properties = crate::ui_fixture_properties::table_properties(FixtureKind::Sample, OA_PG, "public", "orders").expect("the fixture table");
    properties.columns[1].comment = Some("Lifecycle state of the order, as the checkout service last reported it. ".repeat(3));
    properties.columns[2].name = "payload_of_the_checkout_request_as_received_from_the_shop".into();
    let (plain, commented, named) = (properties.columns[0].name.clone(), properties.columns[1].name.clone(), properties.columns[2].name.clone());
    app.update(visual, |this, _| this.quick_preview_seed(&orders, properties));
    qp_away(visual);
    let index = qp_index_of(&app, visual, &orders);
    hover_row(visual, index);
    let card = visual.debug_bounds("quick-preview").expect("the table card");
    let row = |visual: &mut gpui::VisualTestContext, name: &str| visual.debug_bounds(d3_sel(format!("quick-preview-column {name}"))).unwrap_or_else(|| panic!("{name}"));
    let data_type = |visual: &mut gpui::VisualTestContext, name: &str| visual.debug_bounds(d3_sel(format!("quick-preview-type {name}"))).unwrap_or_else(|| panic!("{name}"));
    assert!(card.size.width <= gpui::px(520.0));
    assert_eq!(row(visual, &plain).size.height, gpui::px(18.0));
    assert_eq!(row(visual, &commented).size.height, gpui::px(36.0), "a comment takes two lines at most");
    assert!(row(visual, &named).size.height > gpui::px(18.0) && row(visual, &named).size.height <= gpui::px(54.0));
    assert!(data_type(visual, &plain).left() == data_type(visual, &commented).left() && data_type(visual, &plain).left() == data_type(visual, &named).left());
}

#[gpui::test]
fn the_warning_triangle_s_tooltip_wins_over_the_card(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let row = NavigatorNodeId::Connection { connection: OA_PG.into() };
    app.update(visual, |this, cx| {
        this.sessions.disconnect(OA_PG);
        let attempt = this.sessions.begin_connect(OA_PG).expect("a connect starts");
        this.sessions.finish_connect(OA_PG, attempt, Err("connection refused".into()));
        this.sync_sidebar_connections(cx);
    });
    settle(visual);
    let index = qp_index_of(&app, visual, &row);
    let triangle = visual.debug_bounds(d3_sel(format!("sidebar-problem-{index}"))).expect("the triangle").center();
    let tooltip = |visual: &mut gpui::VisualTestContext| ns_has(visual, "sidebar-problem-tooltip connection refused".into());

    // Straight onto the triangle: its tooltip and no card.
    qp_away(visual);
    qp_move(visual, triangle.x, triangle.y);
    qp_advance(visual, 1000);
    assert!(tooltip(visual) && visual.debug_bounds("quick-preview").is_none());

    // The card open, then a rest on the triangle: the card makes way.
    qp_away(visual);
    qp_point_at(visual, index);
    qp_advance(visual, 500);
    assert!(visual.debug_bounds("quick-preview").is_some());
    qp_move(visual, triangle.x, triangle.y);
    assert!(visual.debug_bounds("quick-preview").is_some(), "crossing it on the way to the card changes nothing");
    qp_advance(visual, 500);
    assert!(tooltip(visual) && visual.debug_bounds("quick-preview").is_none(), "one of the two");

    // Off the triangle before its tooltip, the row's card comes after all.
    qp_away(visual);
    qp_move(visual, triangle.x, triangle.y);
    qp_advance(visual, 100);
    qp_point_at(visual, index);
    qp_advance(visual, 500);
    assert!(visual.debug_bounds("quick-preview").is_some() && !tooltip(visual));
}

/// The card is inside the window, no taller than it may be, and its "and N more" line is whole inside it.
fn qp_assert_fits(visual: &mut gpui::VisualTestContext, window_height: f32) -> gpui::Bounds<gpui::Pixels> {
    let card = visual.debug_bounds("quick-preview").expect("the card");
    let more = visual.debug_bounds("quick-preview-more").expect("the line that counts the rest");
    let limit = gpui::px(420.0_f32.min(window_height - 16.0));
    assert!(card.size.height <= limit, "{card:?} against {limit:?}");
    assert!(card.top() >= gpui::px(8.0) && card.bottom() <= gpui::px(window_height - 8.0), "inside the window: {card:?}");
    assert!(more.bottom() <= card.bottom() - gpui::px(10.0) && more.size.height == gpui::px(18.0), "nothing is cut: {more:?} in {card:?}");
    card
}

fn qp_entries(visual: &mut gpui::VisualTestContext, prefix: &str, names: impl Iterator<Item = String>) -> usize {
    names.filter(|name| visual.debug_bounds(d3_sel(format!("{prefix} {name}"))).is_some()).count()
}

#[gpui::test]
fn a_collection_with_many_indexes_lists_as_many_as_the_card_holds(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    let mut server = FakeMongo::new(serde_json::json!({ "name": "things", "type": "collection", "options": {} }), Ok(Some(qp_stats())));
    let name = |index: usize| format!("orders_by_customer_and_placement_date_{index:02}");
    server.indexes = Ok((0..64)
        .map(|index| qp_index(&name(index), &[("customer.account.identifier", "1"), ("placement.timestamp.utc", "-1"), ("fulfilment.warehouse.region", "1")], index % 3 == 0))
        .collect());
    qp_serve(&app, visual, &server);
    let first = connection_row_index(&app, visual, "fixture_collection_00");
    for height in [800.0, 400.0] {
        visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(height)));
        settle(visual);
        app.update(visual, |this, _| this.quick_preview.forget());
        qp_away(visual);
        qp_point_at(visual, first);
        qp_advance(visual, 500);
        wait_until(visual, "the card", |visual| visual.debug_bounds("quick-preview-facts").is_some());
        settle(visual);
        qp_assert_fits(visual, height);
        let listed = qp_entries(visual, "quick-preview-index", (0..64).map(name));
        assert!(listed > 0 && listed < 8, "fewer of the long entries, at {height}: {listed}");
        for index in 0..listed {
            let entry = visual.debug_bounds(d3_sel(format!("quick-preview-index {}", name(index)))).expect("the entries are the first ones");
            assert!(entry.size.height <= gpui::px(36.0), "two lines at most: {entry:?}");
        }
    }
    let facts = app.read_with(visual, |this, _| this.connection_facts(crate::ui_fixture::MONGO_ID).map(|facts| facts.list_total));
    assert_eq!(facts, Some(0), "a connection has no list");

    // Short ones: eight, the rest counted.
    server.indexes = Ok((0..64).map(|index| qp_index(&format!("i{index:02}"), &[("a", "1")], false)).collect());
    qp_serve(&app, visual, &server);
    visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(800.0)));
    app.update(visual, |this, _| this.quick_preview.forget());
    qp_away(visual);
    qp_point_at(visual, first);
    qp_advance(visual, 500);
    wait_until(visual, "the card", |visual| visual.debug_bounds("quick-preview-facts").is_some());
    settle(visual);
    qp_assert_fits(visual, 800.0);
    assert_eq!(qp_entries(visual, "quick-preview-index", (0..64).map(|index| format!("i{index:02}"))), 8);
}

#[gpui::test]
fn a_table_with_very_many_columns_lists_as_many_as_the_card_holds(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let orders = oa_pg_object("orders");
    let mut properties = crate::ui_fixture_properties::table_properties(FixtureKind::Sample, OA_PG, "public", "orders").expect("the fixture table");
    let template = properties.columns[1].clone();
    let name = |index: usize| format!("column_{index:03}");
    properties.columns = (0..300)
        .map(|index| {
            let mut column = template.clone();
            column.name = name(index);
            column.comment = Some("What the checkout service last reported for this order, kept as it arrived. ".repeat(3));
            column
        })
        .collect();
    app.update(visual, |this, _| this.quick_preview_seed(&orders, properties));
    for height in [800.0, 400.0] {
        visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(height)));
        settle(visual);
        qp_away(visual);
        // The row may be below a short window's tree: Space's card is placed the same way.
        app.update(visual, |this, cx| {
            this.navigator.select_visible(&orders, false, false);
            this.close_quick_preview(cx);
            this.toggle_quick_preview(cx);
        });
        settle(visual);
        qp_assert_fits(visual, height);
        let listed = qp_entries(visual, "quick-preview-column", (0..300).map(name));
        assert!(listed > 3 && listed < 16, "at {height}: {listed} columns of two lines of comment each");
        assert_eq!(visual.debug_bounds(d3_sel(format!("quick-preview-column {}", name(0)))).map(|row| row.size.height), Some(gpui::px(36.0)));
    }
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
