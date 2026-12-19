// Live verification of the Elasticsearch and OpenSearch integration of the app, through the REAL driver and the real UI.
// `#[ignore]`d: it needs a cluster of its own that may create indices (never a real one):
//
//   TABLEX_TEST_ELASTICSEARCH_URI='elasticsearch://elastic:<password>@127.0.0.1:19200?secure=true&ca_cert=/path/http_ca.crt'
//   TABLEX_TEST_OPENSEARCH_URI='opensearch://admin:<password>@127.0.0.1:19201?secure=true&ca_cert=/path/root-ca.pem'
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_elasticsearch
//
// Every index the tests make is named `cf_vcs_<random>`, and is deleted again, pass or fail.

const SEARCH_DRIVER: (&str, &str) = ("dbengine-elasticsearch", "");

/// Deletes the indices the test made, on success and on a panic alike.
struct SearchCleanup(std::sync::Arc<engine_driver_host::SharedDriverSession>, Vec<String>);

impl Drop for SearchCleanup {
    fn drop(&mut self) {
        for index in &self.1 {
            try_exec(&self.0, &format!("DELETE {index}?ignore_unavailable=true"));
        }
    }
}

const SEARCH_NAMES: [&str; 5] = ["alpha", "beta", "gamma", "delta", "epsilon"];

/// The scratch index: five documents `d1` .. `d5` (`qty` 1 .. 5), a geo point and a nested field (both read-only in the grid).
fn search_make(rig: &mut SqlRig<'_>, index: &str) {
    assert!(
        try_exec(
            &rig.session,
            &format!(
                "PUT {index}\n{{\"mappings\":{{\"properties\":{{\"name\":{{\"type\":\"keyword\"}},\"qty\":{{\"type\":\"integer\"}},\"price\":{{\"type\":\"double\"}},\"seen\":{{\"type\":\"date\"}},\"loc\":{{\"type\":\"geo_point\"}},\"parts\":{{\"type\":\"nested\"}}}}}}}}"
            )
        ),
        "the index is made"
    );
    let mut bulk = format!("POST {index}/_bulk?refresh=true\n");
    for (at, name) in SEARCH_NAMES.iter().enumerate() {
        let n = at + 1;
        bulk.push_str(&format!(
            "{{\"index\":{{\"_id\":\"d{n}\"}}}}\n{{\"name\":\"{name}\",\"qty\":{n},\"price\":{n}.5,\"seen\":\"2024-02-29T13:14:15Z\",\"loc\":\"41.12,-71.34\",\"parts\":[{{\"a\":{n}}}]}}\n"
        ));
    }
    assert!(try_exec(&rig.session, &bulk), "the documents are written");
}

/// Turns the rig's tab into the table tab of `index` the way the sidebar does: the structure is read by the app (it adds `_id`).
fn search_open(rig: &mut SqlRig<'_>, cluster: &str, index: &str) {
    let tab = rig.tab;
    let (cluster, index) = (cluster.to_owned(), index.to_owned());
    rig.app.update(rig.visual, |this, cx| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.database = cluster.clone();
        target.schema = Some(cluster);
        target.collection = index.clone();
        target.query_mode = Some(QueryMode::SqlTable);
        target.applied_where.clear();
        target.applied_order_by.clear();
        this.workspace.runtime_mut(tab).unwrap().structure_columns.clear();
        this.workspace.runtime_mut(tab).unwrap().pagination.reset();
        this.run_active_tab_query(cx);
    });
    rig.wait_status("the search request", |status| matches!(status, crate::query::QueryStatus::Ready { .. } | crate::query::QueryStatus::Failed(_)));
    vl_ok(rig, "the table tab");
    rig.wait_structure();
}

fn search_cells(rig: &SqlRig<'_>, column: &str) -> Vec<String> {
    let rows = rig.grid_rows();
    let names: Vec<String> = rig.app.read_with(rig.visual, |this, _| (0..this.active_grid().column_count()).filter_map(|at| this.active_grid().column_name(at).map(str::to_owned)).collect());
    let at = names.iter().position(|name| name == column).unwrap_or_else(|| panic!("no column {column} in {names:?}"));
    rows.iter().map(|row| row[at].clone()).collect()
}

fn search_live_verify(cx: &mut TestAppContext, uri: &str) {
    let index = vc_name("cf_vcs");
    let big = format!("{index}_big");
    let mut rig = nav_rig(cx, ConnectionKind::Elasticsearch, SEARCH_DRIVER, uri);
    let key = rig.key.clone();
    let _cleanup = SearchCleanup(rig.session.clone(), vec![index.clone(), big.clone()]);
    search_make(&mut rig, &index);
    assert_eq!(dt_select(&rig.session, &format!("SELECT COUNT(*) FROM {index}")), "5");

    // 1. The navigator: one database, the cluster; its tables are the indices.
    rig.expand(&connection_node(&key));
    let clusters = rig.tree_children(&connection_node(&key));
    assert_eq!(clusters.len(), 1, "{clusters:?}");
    let cluster = clusters[0].clone();
    rig.expand(&database_node(&key, &cluster));
    let schema = schema_node(&key, &cluster, &cluster);
    rig.expand(&schema);
    let groups = rig.tree_children(&schema);
    eprintln!("--- groups ---\n{groups:?}");
    assert_eq!(groups, ["Tables", "Views"]);
    let tables = group_node(&key, &cluster, &cluster, ObjectGroup::Tables);
    rig.expand(&tables);
    assert!(rig.tree_children(&tables).contains(&index), "{:?}", rig.tree_children(&tables));
    let node = object_node(&key, &cluster, &cluster, &index);
    // The row of an index offers the truncate and the removal as requests, and New Index on its group.
    let actions = |rig: &SqlRig<'_>, id: &NavigatorNodeId| rig.app.read_with(rig.visual, |this, _| this.search_menu_actions(id));
    assert_eq!(actions(&rig, &node), [crate::app::object_actions::search::SearchAction::Truncate, crate::app::object_actions::search::SearchAction::Drop]);
    assert_eq!(actions(&rig, &tables).len(), 2);

    // 2. Browsing: a table tab runs `GET index/_search`, whose first column is the `_id` an edit addresses; the geo point and the nested
    // field are read-only, the dates are instants.
    search_open(&mut rig, &cluster, &index);
    let statement = rig.app.read_with(rig.visual, |this, _| this.sql_table_statement(this.workspace.tab(this.workspace.active_tab().unwrap().id).unwrap())).unwrap();
    assert_eq!(statement, format!("GET {index}/_search"));
    assert_eq!(rig.rows(), 5);
    let mut ids = search_cells(&rig, "_id");
    ids.sort();
    assert_eq!(ids, ["d1", "d2", "d3", "d4", "d5"]);
    let first_column = rig.app.read_with(rig.visual, |this, _| this.active_grid().column_name(0).map(str::to_owned));
    assert_eq!(first_column.as_deref(), Some("_id"));
    let tab = rig.tab;
    let (loc, parts, qty, id_column) = (ca_column(&mut rig, "loc"), ca_column(&mut rig, "parts"), ca_column(&mut rig, "qty"), ca_column(&mut rig, "_id"));
    for column in [loc, parts] {
        assert!(rig.app.read_with(rig.visual, |this, _| this.sql_column_read_only_reason(tab, column)).is_some(), "column {column}");
    }
    assert!(rig.app.read_with(rig.visual, |this, _| this.sql_column_read_only_reason(tab, qty)).is_none());
    let structure_keys: Vec<(String, bool)> = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().structure_columns.iter().map(|column| (column.name.clone(), column.primary_key)).collect());
    assert_eq!(structure_keys.iter().filter(|(_, key)| *key).map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["_id"]);

    // 3. The query and sort boxes: a Lucene query string and `field [ASC|DESC]`.
    rig.rerun_table("qty:>2", "qty DESC");
    assert_eq!(search_cells(&rig, "qty"), ["5", "4", "3"]);
    rig.rerun_table("name:alpha OR name:beta", "qty");
    assert_eq!(search_cells(&rig, "name"), ["alpha", "beta"]);
    rig.rerun_table("", "");
    assert_eq!(rig.rows(), 5);

    // 4. Editing by `_id`: a cell, an insert without an `_id` (the server makes one), a delete; one batch.
    let row_of = |rig: &SqlRig<'_>, id: &str| search_cells(rig, "_id").iter().position(|cell| cell == id).unwrap();
    let (d2, d5) = (row_of(&rig, "d2"), row_of(&rig, "d5"));
    rig.edit_cell(d2, qty, "20");
    assert_eq!(rig.staged(), (1, 0), "{:?}", rig.detail_error());
    rig.delete_row(d5);
    assert_eq!(rig.staged(), (1, 1), "the delete: {:?}", rig.detail_error());
    rig.stage_insert(r#"{"name":"new","qty":7}"#);
    assert_eq!(rig.staged(), (1, 2), "the insert: {:?}", rig.detail_error());
    let request = rig.batch_request();
    eprintln!("--- batch ---\n{}", request.payload);
    assert_eq!((request.kind.as_str(), request.object.as_deref()), ("batch", Some(index.as_str())));
    let changes = request.payload["changes"].as_array().unwrap().clone();
    assert!(changes.iter().any(|change| change["key"] == serde_json::json!({"_id": "d2"})), "{changes:?}");
    assert!(changes.iter().any(|change| change["key"] == serde_json::json!({"_id": "d5"})), "{changes:?}");
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(rig.staged(), (0, 0));
    assert_eq!(dt_select(&rig.session, &format!("SELECT name, qty FROM {index} ORDER BY qty")), "alpha|1\ngamma|3\ndelta|4\nnew|7\nbeta|20");
    // The page was read again: the new document is in it, with the `_id` the server made, and the deleted one is gone.
    for _ in 0..200 {
        settle(rig.visual);
        if search_cells(&rig, "name").contains(&"new".to_owned()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let ids = search_cells(&rig, "_id");
    assert_eq!(ids.len(), 5, "{ids:?}");
    assert!(!ids.contains(&"d5".to_owned()) && ids.iter().all(|id| !id.is_empty()), "{ids:?}");
    // A key column is the row's address: it is not edited.
    rig.edit_cell(0, id_column, "other");
    assert_eq!(rig.staged(), (0, 0), "the `_id` is not an editable cell");

    // 5. A request in the editor: a read runs as it is, a write asks first (and writes when it is confirmed). The tab is an editor tab
    // again: a table tab runs its own table when asked to run text.
    rig.app.update(rig.visual, |this, _| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.query_mode = None;
        target.collection.clear();
    });
    run_confirmed(&mut rig, &format!("GET {index}/_search\n{{\"query\": {{\"term\": {{\"name\": \"gamma\"}}}}}}"));
    vl_ok(&mut rig, "the search request");
    assert_eq!(rig.rows(), 1);
    run_confirmed(&mut rig, &format!("POST {index}/_doc?refresh=true\n{{\"name\": \"typed\", \"qty\": 9}}"));
    vl_ok(&mut rig, "the document request");
    assert_eq!(dt_select(&rig.session, &format!("SELECT COUNT(*) FROM {index} WHERE name = 'typed'")), "1");

    // 6. The requests of the object menu run as they are: truncate empties the index, drop removes it.
    let truncate = crate::app::object_actions::search::SearchAction::Truncate.template(Some(&index)).text;
    run_confirmed(&mut rig, &truncate);
    vl_ok(&mut rig, "the truncate request");
    assert_eq!(dt_select(&rig.session, &format!("SELECT COUNT(*) FROM {index}")), "0");
    let new_index = crate::app::object_actions::search::SearchAction::NewIndex.template(None).text.replace("index_name", &big);
    run_confirmed(&mut rig, &new_index);
    vl_ok(&mut rig, "the new index request");
    assert!(try_exec(&rig.session, &format!("HEAD {big}")), "the index the template made exists");
    let drop = crate::app::object_actions::search::SearchAction::Drop.template(Some(&big)).text;
    run_confirmed(&mut rig, &drop);
    vl_ok(&mut rig, "the drop request");
    assert!(!try_exec(&rig.session, &format!("HEAD {big}")), "the index is gone");

    // 7. A reply the server cut at its size limit (OpenSearch's SQL, 200 rows by default) says so in the page.
    if uri.starts_with("opensearch://") {
        let mut bulk = format!("POST {big}/_bulk?refresh=true\n");
        for n in 0..300 {
            bulk.push_str(&format!("{{\"index\":{{}}}}\n{{\"n\":{n}}}\n"));
        }
        assert!(try_exec(&rig.session, &format!("PUT {big}\n{{\"mappings\":{{\"properties\":{{\"n\":{{\"type\":\"integer\"}}}}}}}}")));
        assert!(try_exec(&rig.session, &bulk));
        rig.set_page_size(500);
        run_confirmed(&mut rig, &format!("SELECT n, COUNT(*) FROM {big} GROUP BY n"));
        vl_ok(&mut rig, "the grouped select");
        let (rows, cut) = (rig.rows(), rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().pagination.cut_by_server()));
        assert!(rows < 300, "the server cut the reply: {rows} rows");
        assert!(cut, "the page says the server cut it ({rows} rows)");
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_ELASTICSEARCH_URI (an Elasticsearch cluster of its own that may create indices)"]
fn live_verify_elasticsearch_browses_queries_edits_by_id_and_runs_requests(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_ELASTICSEARCH_URI") else { return };
    search_live_verify(cx, &uri);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_OPENSEARCH_URI (an OpenSearch cluster of its own that may create indices)"]
fn live_verify_opensearch_browses_queries_edits_by_id_and_runs_requests(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_OPENSEARCH_URI") else { return };
    search_live_verify(cx, &uri);
}
