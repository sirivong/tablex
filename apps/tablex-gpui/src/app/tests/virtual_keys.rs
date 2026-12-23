// Virtual keys: the keys a user declares in tablex on a table or view that the server does not know. The tests run the REAL
// SQLite driver behind a real host session (the grid edits, the Apply batch and the rollback of a change that does not hit exactly
// one row), the REAL navigator and context menu (the "Virtual Keys…" dialog with real clicks on its selects and buttons), and the
// real cell menu (a virtual foreign key followed). The live tests at the end are `#[ignore]`d (dedicated `tablex-live-*`
// containers only): PostgreSQL 17 and MySQL 8.4.

use engine_storage::virtual_keys::{Kind as VkKind, VirtualKey};

const VK_SEED: &str = "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT); \
     INSERT INTO customers VALUES (7,'ada'),(8,'bob'); \
     CREATE TABLE journal(code TEXT, customer_id INTEGER, msg TEXT); \
     INSERT INTO journal VALUES ('a',7,'one'),('b',8,'two'),('c',7,'three');";
const VK_DUMP: &str = "SELECT group_concat(code || ':' || customer_id || ':' || msg, '|') FROM (SELECT * FROM journal ORDER BY rowid)";

fn vk_key(kind: VkKind, table: &str, columns: &[&str]) -> VirtualKey {
    VirtualKey {
        id: 0,
        database: "main".into(),
        schema: "main".into(),
        table: table.into(),
        kind,
        name: format!("vk_{table}"),
        columns: columns.iter().map(|name| (*name).to_owned()).collect(),
        ref_database: String::new(),
        ref_schema: String::new(),
        ref_table: String::new(),
        ref_columns: Vec::new(),
    }
}

fn vk_foreign(table: &str, columns: &[&str], ref_table: &str, ref_columns: &[&str]) -> VirtualKey {
    VirtualKey {
        ref_database: "main".into(),
        ref_schema: "main".into(),
        ref_table: ref_table.into(),
        ref_columns: ref_columns.iter().map(|name| (*name).to_owned()).collect(),
        ..vk_key(VkKind::Foreign, table, columns)
    }
}

/// Declares `key` on the rig's connection (in memory: the registry has no database in a test).
fn vk_declare(rig: &mut SqlRig<'_>, key: VirtualKey) {
    let connection = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| this.add_virtual_key(&connection, key, cx));
    settle(rig.visual);
}

/// Removes every key of the rig's connection.
fn vk_forget_all(rig: &mut SqlRig<'_>) {
    let connection = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| {
        let storage = crate::connections::storage_connection_id(&connection);
        let ids: Vec<i64> = this.virtual_keys.of(&storage).iter().map(|key| key.id).collect();
        for id in ids {
            this.remove_virtual_key(&connection, id, cx);
        }
    });
    settle(rig.visual);
}

fn vk_declared(rig: &SqlRig<'_>) -> Vec<VirtualKey> {
    let storage = crate::connections::storage_connection_id(&rig.key);
    rig.app.read_with(rig.visual, |this, _| this.virtual_keys.of(&storage).to_vec())
}

fn vk_no_key() -> Result<String, String> {
    Err("A single primary key is required".into())
}

fn vk_key_is(column: &str) -> Result<String, String> {
    Ok(column.into())
}

fn vk_edit_key(rig: &SqlRig<'_>) -> Result<String, String> {
    let tab = rig.tab;
    rig.app.read_with(rig.visual, |this, _| this.sql_edit_key(tab).map(|column| column.name.clone()).map_err(|error| error.to_string()))
}

#[gpui::test]
fn a_table_without_a_key_is_edited_by_the_virtual_key_and_the_apply_dialog_says_so(cx: &mut TestAppContext) {
    let db = SqliteDb::new(VK_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table_in("main", Some("main"), "journal");
    assert_eq!(vk_edit_key(&rig), vk_no_key(), "no key: read-only, as before");

    vk_declare(&mut rig, vk_key(VkKind::Primary, "journal", &["msg"]));
    assert_eq!(vk_edit_key(&rig), vk_key_is("msg"), "the virtual key is the row key now");
    // The table is edited through the real inline editor; the update is addressed by the virtual key.
    rig.edit_cell(0, 1, "70");
    assert_eq!(rig.staged(), (1, 0));
    assert_eq!(
        rig.batch_request().payload,
        serde_json::json!({"changes": [{"op": "update", "key": {"msg": "one"}, "values": {"customer_id": 70}}], "report_inserted_keys": true}),
        "the virtual key is the WHERE of the update"
    );
    assert_eq!(db.sql(VK_DUMP), "a:7:one|b:8:two|c:7:three", "nothing is written before Apply");

    // The Apply dialog says that the key is virtual.
    let tab = rig.tab;
    rig.app.update_in(rig.visual, |this, window, cx| this.confirm_apply_sql_changes(tab, window, cx));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("virtual-key-notice").is_some(), "the dialog names the virtual key");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    rig.wait_apply_finished();
    assert_eq!(db.sql(VK_DUMP), "a:70:one|b:8:two|c:7:three");
    assert!(rig.log().is_empty(), "{:?}", rig.log());

    // A table with a real key never shows the notice, and removing the key makes the table read-only again.
    vk_forget_all(&mut rig);
    assert_eq!(vk_edit_key(&rig), vk_no_key());
    rig.app.update_in(rig.visual, |this, window, cx| {
        let tab = this.workspace.active_tab().cloned().unwrap();
        this.begin_inline_edit(tab.id, 0, 1, window, cx);
        assert!(this.av().grid_ui.inline_edit.is_none(), "no editor without a key");
    });
}

#[gpui::test]
fn a_virtual_key_that_matches_several_rows_rolls_the_whole_batch_back(cx: &mut TestAppContext) {
    let db = SqliteDb::new(
        "CREATE TABLE journal(code TEXT, customer_id INTEGER, msg TEXT); \
         INSERT INTO journal VALUES ('a',7,'one'),('b',8,'two'),('b',9,'three');",
    );
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table_in("main", Some("main"), "journal");
    // `code` is not unique: 'b' is on two rows.
    vk_declare(&mut rig, vk_key(VkKind::Unique, "journal", &["code"]));
    assert_eq!(vk_edit_key(&rig), vk_key_is("code"), "a unique key serves when there is no primary one");
    rig.edit_cell(0, 2, "ONE");
    rig.edit_cell(1, 2, "TWO");
    assert_eq!(rig.staged(), (2, 0));

    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(db.sql(VK_DUMP), "a:7:one|b:8:two|b:9:three", "the update that fit was rolled back with the one that did not");
    assert_eq!(rig.staged(), (2, 0), "everything stays staged for a retry");
    let log = rig.log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].0.as_deref(), Some(engine_driver_api::sql::codes::MUTATION_IDENTITY_NOT_UNIQUE));
    assert!(rig.detail_error().is_some_and(|error| error.contains("identity_not_unique")), "{:?}", rig.detail_error());
}

#[gpui::test]
fn a_real_key_wins_over_a_virtual_one(cx: &mut TestAppContext) {
    let db = SqliteDb::new(VK_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    vk_declare(&mut rig, vk_key(VkKind::Primary, "customers", &["name"]));
    rig.open_table_in("main", Some("main"), "customers");
    assert_eq!(vk_edit_key(&rig), vk_key_is("id"), "the table's own primary key is used");
    let tab = rig.tab;
    assert!(!rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().structure_virtual_key));
    assert!(rig.app.read_with(rig.visual, |this, _| this.virtual_key_notice(tab)).is_none());
}

#[gpui::test]
fn a_virtual_foreign_key_is_followed_from_a_cell_and_marked(cx: &mut TestAppContext) {
    let db = SqliteDb::new(VK_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table_in("main", Some("main"), "journal");
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    vk_declare(&mut rig, vk_foreign("journal", &["customer_id"], "customers", &["id"]));
    let (app, tab) = (rig.app.clone(), rig.tab);
    wait_until(rig.visual, "the table's keys", |visual| {
        app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().columns_panel.props.status == crate::properties_model::LoadStatus::Loaded)
    });
    settle(rig.visual);
    app.read_with(rig.visual, |this, _| {
        assert!(this.fk_columns(tab).is_some_and(|columns| columns.contains("customer_id")), "the header shows the link icon of a virtual key too");
        let menu = this.fk_menu(tab, CellPosition { row: 1, column: 1 }).expect("a link on the column");
        assert_eq!(menu.referenced.len(), 1);
        assert!(menu.referenced[0].label.contains(&t!("virtual_keys.mark").to_string()), "{}", menu.referenced[0].label);
        assert!(menu.referencing.is_empty());
    });

    // Open Referenced Row: the customer of row 1 (customer_id 8).
    let before = fk_tab_count(&app, rig.visual);
    fk_right_click(rig.visual, 1, 1);
    fk_click(rig.visual, "fk-open-referenced");
    assert_eq!(fk_tab_count(&app, rig.visual), before + 1, "another table: a new tab");
    let (_, collection, schema, filter) = fk_active(&app, rig.visual);
    assert_eq!((collection.as_str(), schema.as_deref(), filter.as_str()), ("customers", Some("main"), "\"id\" = 8"));

    // From the customers' side the key is followed the other way: the rows that hold the customer.
    let customers = app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    wait_until(rig.visual, "the customers' keys", |visual| {
        app.read_with(visual, |this, _| this.workspace.runtime(customers).unwrap().columns_panel.props.status == crate::properties_model::LoadStatus::Loaded)
    });
    app.read_with(rig.visual, |this, _| {
        let menu = this.fk_menu(customers, CellPosition { row: 0, column: 0 }).expect("a link on `id`");
        assert_eq!(menu.referencing.len(), 1);
        assert!(menu.referencing[0].label.contains("journal"), "{}", menu.referencing[0].label);
    });
}

#[gpui::test]
fn virtual_foreign_keys_are_listed_in_properties_and_drawn_in_the_diagram_data(cx: &mut TestAppContext) {
    let db = SqliteDb::new(VK_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table_in("main", Some("main"), "journal");
    vk_declare(&mut rig, vk_foreign("journal", &["customer_id"], "customers", &["id"]));
    let (app, tab) = (rig.app.clone(), rig.tab);
    wait_until(rig.visual, "the table's keys", |visual| {
        app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().columns_panel.props.status == crate::properties_model::LoadStatus::Loaded)
    });
    let (leaving, reaching) = app.read_with(rig.visual, |this, _| this.tab_virtual_foreign_keys(this.workspace.tab(tab).unwrap()));
    assert_eq!(leaving.len(), 1);
    assert!(reaching.is_empty());
    // The Foreign Keys list builds with the virtual key after the driver's own, its name marked.
    let table = app.read_with(rig.visual, |this, _| {
        let data = this.workspace.runtime(tab).unwrap().columns_panel.props.data.clone().expect("loaded");
        crate::properties_model::PropertyTable::build_with(crate::columns_panel::PropertiesTab::ForeignKeys, &data, &leaving)
    });
    let table = table.expect("a Foreign Keys list even for a driver that reported none");
    assert_eq!(table.rows.len(), 1);
    assert!(table.rows[0].cells[0].contains(&t!("virtual_keys.mark").to_string()), "{}", table.rows[0].cells[0]);
}

#[gpui::test]
fn the_dialog_lists_adds_suggests_and_removes_virtual_keys_with_real_clicks(cx: &mut TestAppContext) {
    let db = SqliteDb::new(VK_SEED);
    let mut rig = oa_rig(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1280.0), gpui::px(900.0)));
    rig.visual.update(|_, cx| cx.set_reduce_motion(true));
    let journal = oa_table(&rig, "journal");
    oa_menu(&mut rig, &journal, "object-menu-virtual-keys");
    assert!(rig.visual.debug_bounds("virtual-keys-empty").is_some(), "no key yet");
    // `customer_id` names the table `customers`, whose key is the one column `id`: proposed, one click adds it.
    wait_until(rig.visual, "the suggestion", |visual| visual.debug_bounds("virtual-key-suggest-0").is_some());
    diagram_click(rig.visual, "virtual-key-suggest-0");
    let declared = vk_declared(&rig);
    assert_eq!(declared.len(), 1, "{declared:?}");
    assert_eq!((declared[0].kind, declared[0].columns.clone(), declared[0].ref_table.as_str(), declared[0].ref_columns.clone()), (VkKind::Foreign, vec!["customer_id".to_owned()], "customers", vec!["id".to_owned()]));
    assert!(rig.visual.debug_bounds("virtual-keys-empty").is_none());
    assert!(rig.visual.debug_bounds("virtual-keys-suggestions").is_none(), "an accepted suggestion goes away");
    let id = declared[0].id;
    assert!(rig.visual.debug_bounds(Box::leak(format!("virtual-key-row-{id}").into_boxed_str())).is_some(), "listed");

    // A primary key, picked by hand: the kind select starts on Primary key; the column is the first of the select's list.
    diagram_click(rig.visual, "virtual-key-column-0");
    pe_option_below(rig.visual, "virtual-key-column-0", 0, PE_SEARCH);
    diagram_click(rig.visual, "virtual-keys-add");
    let declared = vk_declared(&rig);
    let primary = declared.iter().find(|key| key.kind == VkKind::Primary).expect("the primary key was added");
    assert_eq!(primary.columns, ["code"]);
    assert_eq!(declared.len(), 2);
    // The same click twice keeps one key.
    diagram_click(rig.visual, "virtual-keys-add");
    assert_eq!(vk_declared(&rig).len(), 2, "the same key is kept once");

    // A foreign key: kind, column, the target's schema and table, and the target column.
    diagram_click(rig.visual, "virtual-key-kind");
    pe_option_below(rig.visual, "virtual-key-kind", 2, 0.0);
    diagram_click(rig.visual, "virtual-keys-add");
    assert!(rig.visual.debug_bounds("virtual-keys-error").is_some(), "a foreign key with nothing picked says what is missing");
    diagram_click(rig.visual, "virtual-key-column-0");
    pe_option_below(rig.visual, "virtual-key-column-0", 2, PE_SEARCH); // msg
    wait_until(rig.visual, "the target tables", |visual| visual.debug_bounds("virtual-key-target-table").is_some());
    diagram_click(rig.visual, "virtual-key-target-table");
    pe_option_below(rig.visual, "virtual-key-target-table", 0, PE_SEARCH); // customers
    diagram_click(rig.visual, "virtual-key-target-column-0");
    pe_option_below(rig.visual, "virtual-key-target-column-0", 1, PE_SEARCH); // name
    diagram_click(rig.visual, "virtual-keys-add");
    let declared = vk_declared(&rig);
    let foreign = declared.iter().find(|key| key.kind == VkKind::Foreign && key.columns == ["msg"]).unwrap_or_else(|| panic!("the foreign key was added: {declared:?}"));
    assert_eq!((foreign.ref_schema.as_str(), foreign.ref_table.as_str(), foreign.ref_columns.clone()), ("main", "customers", vec!["name".to_owned()]));

    // Remove: the primary key goes, the others stay.
    let id = primary.id;
    diagram_click(rig.visual, Box::leak(format!("virtual-key-remove-{id}").into_boxed_str()));
    let declared = vk_declared(&rig);
    assert!(declared.iter().all(|key| key.kind != VkKind::Primary), "{declared:?}");
    assert_eq!(declared.len(), 2);
    diagram_click(rig.visual, "virtual-keys-close");
    assert!(rig.visual.debug_bounds("virtual-keys-add").is_none(), "the dialog closed");
}

#[test]
fn a_virtual_foreign_key_is_a_marked_relation_of_the_diagram_from_either_end() {
    use super::results::diagram::model::{DiagramGraph, RelatedProperties, TableRef};
    use engine_driver_api::sql::{TableColumn, TableProperties};
    let column = |name: &str| TableColumn { name: name.into(), data_type: "integer".into(), nullable: true, ..TableColumn::default() };
    let table = |name: &str| TableRef { database: "main".into(), schema: Some("main".into()), table: name.into() };
    let keys = [vk_foreign("journal", &["customer_id"], "customers", &["id"])];
    let place = |table: &'static str| crate::virtual_keys::Place { database: "main", schema: "main", table };
    let with_keys = |name: &'static str, columns: &[&str]| {
        let mut properties = TableProperties { columns: columns.iter().map(|name| column(name)).collect(), ..TableProperties::default() };
        crate::virtual_keys::with_foreign_keys(&mut properties, &keys, place(name));
        std::sync::Arc::new(properties)
    };
    // Focus on the child: the key leaves it.
    let (journal, customers) = (with_keys("journal", &["code", "customer_id"]), with_keys("customers", &["id", "name"]));
    let graph = DiagramGraph::build(&table("journal"), &journal, &|related| {
        assert_eq!(related.table, "customers");
        RelatedProperties::Ready(customers.clone())
    });
    assert_eq!((graph.entities.len(), graph.relations.len()), (2, 1));
    assert!(graph.relations[0].name.contains(&t!("virtual_keys.mark").to_string()), "{}", graph.relations[0].name);
    // Focus on the parent: the same key reaches it, and the child is drawn.
    let graph = DiagramGraph::build(&table("customers"), &customers, &|related| {
        assert_eq!(related.table, "journal");
        RelatedProperties::Ready(journal.clone())
    });
    assert_eq!((graph.entities.len(), graph.relations.len()), (2, 1));
}

#[gpui::test]
fn generate_sql_writes_the_where_of_a_keyless_table_by_its_virtual_key(cx: &mut TestAppContext) {
    let db = SqliteDb::new(VK_SEED);
    let mut rig = oa_rig(cx, &db);
    let journal = oa_table(&rig, "journal");
    let before = gs_tab_count(&rig.app, rig.visual);
    gs_pick(&rig.app, rig.visual, &journal, "object-generate-update");
    let (.., sql) = gs_tab(&rig.app, rig.visual, before);
    assert!(sql.contains("WHERE <condition>"), "no key: the placeholder, as before: {sql}");

    vk_declare(&mut rig, vk_key(VkKind::Primary, "journal", &["code"]));
    let before = gs_tab_count(&rig.app, rig.visual);
    gs_pick(&rig.app, rig.visual, &journal, "object-generate-update");
    let (.., sql) = gs_tab(&rig.app, rig.visual, before);
    assert!(sql.contains("WHERE \"code\" = :code"), "{sql}");
    assert!(!sql.contains("\"code\" = :code,") && !sql.contains("SET \"code\""), "the key is not assigned: {sql}");
}

#[gpui::test]
fn the_menu_offers_virtual_keys_on_tables_and_views_only(cx: &mut TestAppContext) {
    let db = SqliteDb::new(&format!("{VK_SEED} CREATE VIEW journal_view AS SELECT code, msg FROM journal;"));
    let rig = oa_rig(cx, &db);
    for (id, offered) in [(oa_table(&rig, "journal"), true), (oa_table(&rig, "journal_view"), true)] {
        rig.app.update(rig.visual, |this, _| {
            assert_eq!(this.object_menu_items(&id).contains(&crate::app::object_actions::ObjectMenuItem::VirtualKeys), offered, "{id:?}");
        });
    }
    let schema = schema_node(&rig.key, "main", "main");
    rig.app.update(rig.visual, |this, _| assert!(!this.object_menu_items(&schema).contains(&crate::app::object_actions::ObjectMenuItem::VirtualKeys)));
}

#[gpui::test]
fn virtual_keys_are_stored_in_the_app_database_and_read_back_at_start(cx: &mut TestAppContext) {
    let db = SqliteDb::new(VK_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join(engine_storage::app_db::FILE_NAME);
    let (connection, storage) = (rig.key.clone(), crate::connections::storage_connection_id(&rig.key));
    // Each load and write runs on a thread of its own, which `settle` does not wait for. The key of another connection
    // says when the first load has landed: it would replace what is declared before it does.
    engine_storage::virtual_keys::add(&store, "another", &vk_key(VkKind::Primary, "journal", &["code"]), 0.0).unwrap();
    rig.app.update(rig.visual, |this, cx| this.load_virtual_keys_from(store.clone(), cx));
    let app = rig.app.clone();
    wait_until(rig.visual, "the stored keys are read", |visual| app.read_with(visual, |this, _| !this.virtual_keys.of("another").is_empty()));
    vk_declare(&mut rig, vk_key(VkKind::Primary, "journal", &["msg"]));
    vk_declare(&mut rig, vk_foreign("journal", &["customer_id"], "customers", &["id"]));
    // A key is in the registry once the write of it has answered, so none of the two can arrive after the clear below.
    wait_until(rig.visual, "the keys are written", |visual| app.read_with(visual, |this, _| this.virtual_keys.of(&storage).len()) == 2);

    // A new start reads them back, with the row ids the database gave.
    rig.app.update(rig.visual, |this, cx| {
        this.virtual_keys.set_all(Vec::new());
        assert!(this.virtual_keys.of(&storage).is_empty());
        this.load_virtual_keys_from(store.clone(), cx);
    });
    wait_until(rig.visual, "the keys are read back", |visual| app.read_with(visual, |this, _| this.virtual_keys.of(&storage).len()) == 2);
    let loaded = vk_declared(&rig);
    assert_eq!(loaded.len(), 2, "{loaded:?}");
    assert!(loaded.iter().all(|key| key.id > 0));

    // Removing one removes it from the database too.
    let first = loaded[0].id;
    rig.app.update(rig.visual, |this, cx| this.remove_virtual_key(&connection, first, cx));
    settle(rig.visual);
    let path = store.clone();
    let storage_id = storage.clone();
    wait_until(rig.visual, "the key is removed", |_| engine_storage::virtual_keys::list(&path, &storage_id).map_or(0, |keys| keys.len()) == 1);
}

// --- live: PostgreSQL 17 and MySQL 8.4 containers (`tablex-live-*`) -----------------------------------------------------

/// A keyless table edited by a virtual key, a view edited by one (where the server allows it) and a virtual foreign key followed,
/// on a live server. `schema` is the tab's schema (`None` on MySQL), `database` the connection's database.
fn vk_live(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str, (database, schema): (&str, Option<&str>)) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated tablex-live-* container URI");
        return;
    };
    let mut rig = SqlRig::new(cx, kind, driver, &uri);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    const TABLE: &str = "tablex_vk_journal";
    const VIEW: &str = "tablex_vk_journal_v";
    const PARENT: &str = "tablex_vk_parent";
    let _guards = [DropScratchTable(rig.session.clone(), TABLE), DropScratchTable(rig.session.clone(), PARENT)];
    exec_confirmed(&rig.session, &format!("DROP VIEW IF EXISTS {VIEW}"));
    for table in [TABLE, PARENT] {
        exec_confirmed(&rig.session, &format!("DROP TABLE IF EXISTS {table}"));
    }
    exec_confirmed(&rig.session, &format!("CREATE TABLE {PARENT} (id integer, label varchar(20))"));
    exec_confirmed(&rig.session, &format!("INSERT INTO {PARENT} VALUES (1,'x'),(2,'y')"));
    exec_confirmed(&rig.session, &format!("CREATE TABLE {TABLE} (code varchar(10), parent_id integer, msg varchar(20))"));
    exec_confirmed(&rig.session, &format!("INSERT INTO {TABLE} VALUES ('a',1,'one'),('b',2,'two'),('c',1,'three')"));
    exec_confirmed(&rig.session, &format!("CREATE VIEW {VIEW} AS SELECT code, parent_id, msg FROM {TABLE}"));
    let schema_text = schema.unwrap_or_default().to_owned();
    let key_on = |kind: VkKind, table: &str, columns: &[&str]| VirtualKey { database: database.into(), schema: schema_text.clone(), ..vk_key(kind, table, columns) };
    let msgs = |rig: &SqlRig<'_>| -> Vec<String> { rig.grid_rows().into_iter().map(|row| row[2].clone()).collect() };
    let place = (database, schema.unwrap_or_default());

    // 1. The keyless table: read-only, then edited by the virtual key; a key that is not unique rolls the batch back.
    rig.open_restored_table(place, TABLE, "", "code");
    rig.wait_structure();
    assert_eq!(vk_edit_key(&rig), vk_no_key());
    vk_declare(&mut rig, key_on(VkKind::Primary, TABLE, &["code"]));
    assert_eq!(vk_edit_key(&rig), vk_key_is("code"));
    rig.edit_cell(0, 2, "ONE");
    rig.apply();
    rig.wait_apply_finished();
    assert!(rig.log().is_empty(), "{:?}", rig.log());
    rig.wait_not_running("the reload after Apply");
    assert_eq!(msgs(&rig), ["ONE", "two", "three"], "the update by the virtual key landed on its row only");
    vk_forget_all(&mut rig);
    vk_declare(&mut rig, key_on(VkKind::Unique, TABLE, &["parent_id"]));
    rig.edit_cell(0, 2, "NOPE");
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.staged(), (1, 0), "kept for a retry");
    assert!(rig.log().iter().any(|entry| entry.0.as_deref() == Some(engine_driver_api::sql::codes::MUTATION_IDENTITY_NOT_UNIQUE)), "{:?}", rig.log());
    rig.app.update(rig.visual, |this, cx| {
        let tab = this.active_id();
        this.workspace.runtime_mut(tab).unwrap().pending_edits.clear();
        cx.notify();
    });
    rig.rerun_table("", "code");
    assert_eq!(msgs(&rig), ["ONE", "two", "three"], "parent_id 1 is on two rows: nothing was written");

    // 2. The view: edited by a virtual key (both servers update a simple view).
    vk_forget_all(&mut rig);
    rig.open_restored_table(place, VIEW, "", "code");
    rig.wait_structure();
    assert_eq!(vk_edit_key(&rig), vk_no_key(), "a view has no key");
    vk_declare(&mut rig, key_on(VkKind::Primary, VIEW, &["code"]));
    let logged = rig.log().len();
    rig.edit_cell(1, 2, "TWO-VIA-VIEW");
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.log().len(), logged, "no new error: {:?}", rig.log());
    rig.open_restored_table(place, TABLE, "", "code");
    assert_eq!(msgs(&rig), ["ONE", "TWO-VIA-VIEW", "three"], "the view update reached the table");
    exec_confirmed(&rig.session, &format!("DROP VIEW IF EXISTS {VIEW}"));

    // 3. A virtual foreign key followed from a cell.
    rig.open_restored_table((database, schema.unwrap_or_default()), TABLE, "", "code");
    rig.wait_structure();
    vk_declare(&mut rig, VirtualKey { ref_database: database.into(), ref_schema: schema_text.clone(), ref_table: PARENT.into(), ref_columns: vec!["id".into()], ..key_on(VkKind::Foreign, TABLE, &["parent_id"]) });
    let (app, tab) = (rig.app.clone(), rig.tab);
    wait_until(rig.visual, "the table's keys", |visual| {
        app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().columns_panel.props.status == crate::properties_model::LoadStatus::Loaded)
    });
    settle(rig.visual);
    fk_right_click(rig.visual, 1, 1);
    fk_click(rig.visual, "fk-open-referenced");
    let (_, collection, _, filter) = fk_active(&app, rig.visual);
    assert_eq!(collection, PARENT);
    assert!(filter.ends_with("= 2"), "row 1 is `b`, parent_id 2: {filter}");
    let target = app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    wait_until(rig.visual, "the parent's rows", |visual| app.read_with(visual, |this, _| matches!(this.workspace.runtime(target).unwrap().query.status(), crate::query::QueryStatus::Ready { .. })));
    assert_eq!(app.read_with(rig.visual, |this, _| this.active_grid().row_count()), 1, "the parent table shows exactly the referenced row");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a tablex-live-* PostgreSQL 17 container)"]
fn live_postgresql_virtual_keys_edit_a_keyless_table_and_a_view_and_follow_a_foreign_key(cx: &mut TestAppContext) {
    vk_live(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI", ("tablex", Some("public")));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a tablex-live-* MySQL 8.4 container)"]
fn live_mysql_virtual_keys_edit_a_keyless_table_and_a_view_and_follow_a_foreign_key(cx: &mut TestAppContext) {
    vk_live(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI", ("tablex", None));
}
