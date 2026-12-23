// Text outside ASCII on a real SQL Server: a literal without `N` is converted to the database's code page, where '東京' and '🙂'
// become '??' (a row of its own here, so a lossy literal finds the wrong one). `#[ignore]`d, and needs a server of its own:
//
//   TABLEX_TEST_MSSQL_URI='sqlserver://sa:<password>@HOST:PORT/tablex?trustServerCertificate=true'   (database `tablex` exists)
//     cargo nextest run -p tablex-gpui --run-ignored only -E 'test(live_verify_mssql_text)'
//
// The two tables and the copy have a unique `cf_text_` name and are dropped again, pass or fail.

/// Runs `rules` from the filter builder on the table tab and answers the `k` of the rows it shows, sorted.
fn mt_filtered(rig: &mut SqlRig<'_>, rules: &[(&str, crate::sql_filter::SqlFilterMode, &str)]) -> (String, Vec<String>) {
    let (app, tab) = (rig.app.clone(), rig.tab);
    let rules: Vec<crate::sql_filter::SqlFilterRule> = rules
        .iter()
        .enumerate()
        .map(|(at, (column, mode, value))| crate::sql_filter::SqlFilterRule { id: at as u64 + 1, column: (*column).into(), mode: *mode, value: (*value).into(), ..Default::default() })
        .collect();
    rig.visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.workspace.tab_mut(tab).unwrap().table_filter.rules = rules;
            this.apply_sql_filter(tab, window, cx);
        })
    });
    rig.wait_status("the filtered rows", |status| matches!(status, crate::query::QueryStatus::Ready { .. }));
    let filter = rig.app.read_with(rig.visual, |this, _| this.workspace.tab(tab).unwrap().applied_where.clone());
    let mut keys: Vec<String> = rig.grid_rows().into_iter().map(|row| row[0].clone()).collect();
    keys.sort();
    (filter, keys)
}

fn mt_sorted(keys: &[&str]) -> Vec<String> {
    let mut keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
    keys.sort();
    keys
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (a SQL Server of its own, database tablex)"]
fn live_verify_mssql_text_outside_ascii_filters_counts_and_copies_exactly(cx: &mut TestAppContext) {
    use crate::app::results::copy::{CopyFormat, CopyScope};
    use crate::sql_filter::SqlFilterMode::{Equals, In, Like};
    let Some(uri) = vc_uri("TABLEX_TEST_MSSQL_URI") else { return };
    let database = vc_database(&uri);
    let parent = vc_name("cf_text");
    let child = format!("{parent}_child");
    let copy = format!("{parent}_copy");
    let mut rig = nav_rig(cx, ConnectionKind::Mssql, ("dbengine-mssql", ""), &uri);
    let key = rig.key.clone();
    let drop_all = [&child, &parent, &copy].map(|table| format!("DROP TABLE IF EXISTS dbo.{table}"));
    let _cleanup = OaCleanup(rig.session.clone(), drop_all.to_vec());

    // The `_SC` collation gives an emoji a weight, so that "contains" can tell one from nothing.
    let shape = "(k nvarchar(20) COLLATE Latin1_General_100_CI_AS_SC NOT NULL PRIMARY KEY, v varchar(20) NOT NULL)";
    for sql in [
        format!("CREATE TABLE dbo.{parent} {shape}"),
        format!("CREATE TABLE dbo.{copy} {shape}"),
        format!("INSERT INTO dbo.{parent} VALUES (N'Đặng', 'Dang'), (N'東京', 'tokyo'), (N'🙂', 'smile'), (N'Dang', N'café'), (N'??', 'decoy')"),
        format!("CREATE TABLE dbo.{child} (id int PRIMARY KEY, k nvarchar(20) COLLATE Latin1_General_100_CI_AS_SC NOT NULL REFERENCES dbo.{parent} (k))"),
        format!("INSERT INTO dbo.{child} VALUES (1, N'Đặng'), (2, N'Đặng'), (3, N'東京'), (4, N'🙂'), (5, N'🙂'), (6, N'🙂'), (7, N'Dang'), (8, N'??'), (9, N'??'), (10, N'??'), (11, N'??')"),
    ] {
        exec_confirmed(&rig.session, &sql);
    }

    let (app, query_tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, cx| this.open_sql_table_data_tab(&parent, &key, &database, "dbo", &parent, cx));
    rig.tab = app.read_with(rig.visual, |this, _| this.active_id());
    rig.wait_structure();
    rig.wait_status("the table", |status| matches!(status, crate::query::QueryStatus::Ready { .. }));
    let tab = rig.tab;
    assert_eq!(rig.rows(), 5);

    // Equality, IN and contains, from the filter builder.
    for wanted in ["Đặng", "東京", "🙂", "Dang"] {
        let (filter, keys) = mt_filtered(&mut rig, &[("k", Equals, wanted)]);
        eprintln!("{filter} -> {keys:?}");
        assert_eq!(keys, mt_sorted(&[wanted]), "{filter}");
        assert_eq!(filter.contains("N'"), !wanted.is_ascii(), "{filter}");
    }
    let (filter, keys) = mt_filtered(&mut rig, &[("k", In, "Đặng, 東京, 🙂, Dang")]);
    eprintln!("{filter} -> {keys:?}");
    assert_eq!(keys, mt_sorted(&["Đặng", "東京", "🙂", "Dang"]), "{filter}");
    for (needle, wanted) in [("ặ", "Đặng"), ("京", "東京"), ("🙂", "🙂"), ("Dan", "Dang")] {
        let (filter, keys) = mt_filtered(&mut rig, &[("k", Like, needle)]);
        eprintln!("{filter} -> {keys:?}");
        assert_eq!(keys, mt_sorted(&[wanted]), "{filter}");
    }
    // The `varchar` column: ASCII without `N`, and what its code page holds with it.
    for (value, wanted) in [("Dang", "Đặng"), ("café", "Dang")] {
        let (filter, keys) = mt_filtered(&mut rig, &[("v", Equals, value)]);
        eprintln!("{filter} -> {keys:?}");
        assert_eq!(keys, mt_sorted(&[wanted]), "{filter}");
    }

    // Related rows: each selected key counts its own children.
    let (_, keys) = mt_filtered(&mut rig, &[("k", In, "Đặng, 東京, 🙂, Dang, ??")]);
    assert_eq!(keys.len(), 5);
    let shown: Vec<String> = rig.grid_rows().into_iter().map(|row| row[0].clone()).collect();
    for (wanted, count) in [("Đặng", "2"), ("東京", "1"), ("🙂", "3"), ("Dang", "1")] {
        let row = shown.iter().position(|k| k == wanted).expect("the row is shown");
        rr_open(&app, rig.visual, row, CellDetailTab::Row);
        rr_debounce(rig.visual);
        rr_counted(&app, rig.visual, tab);
        let lines = rr_lines(&app, rig.visual, tab);
        eprintln!("{wanted} -> {lines:?}");
        assert!(lines.len() == 1 && lines[0].2.starts_with(count), "{wanted}: {lines:?}");
    }

    // Copy as SQL INSERT, run back into the empty copy: the same code units in every cell.
    let sql = app.update(rig.visual, |this, _| {
        this.view_mut(tab).grid_ui.context_cell = Some(CellPosition { row: 0, column: 0 });
        this.copy_context_scope(tab, CopyScope::Page, CopyFormat::SqlInsert)
    });
    let sql = sql.expect("an INSERT");
    eprintln!("{sql}");
    exec_confirmed(&rig.session, &sql.replace(&parent, &copy));
    // The rest runs from the query tab.
    rig.tab = query_tab;
    let exact = |table: &str| format!("SELECT CAST(k AS varbinary(40)) AS k, CAST(v AS varbinary(20)) AS v FROM dbo.{table}");
    let differing = oa_scalar(
        &mut rig,
        &format!(
            "SELECT CONCAT((SELECT COUNT(*) FROM dbo.{copy}), ' ', (SELECT COUNT(*) FROM ({a} EXCEPT {b}) AS d), ' ', (SELECT COUNT(*) FROM ({b} EXCEPT {a}) AS e))",
            a = exact(&parent),
            b = exact(&copy)
        ),
    );
    assert_eq!(differing, "5 0 0", "rows copied, rows lost, rows made up");

    // A parameter typed in the editor's dialog, bound for this connection.
    let select = format!("SELECT k FROM dbo.{parent} WHERE k = :k");
    for wanted in ["東京", "🙂"] {
        let parameters = crate::sql_params::find(&select, &engine_driver_kit::sql::SqlLexOptions::postgres());
        let values = std::collections::HashMap::from([("k".to_owned(), crate::sql_params::Value { kind: crate::sql_params::ValueKind::Text, text: wanted.to_owned() })]);
        app.update(rig.visual, |this, cx| this.submit_parameters(query_tab, &select, &parameters, values, crate::app::params::AfterParams::Run, cx)).expect("bound");
        rig.wait_status("the bound SELECT", |status| matches!(status, crate::query::QueryStatus::Ready { .. }));
        assert_eq!(rig.grid_rows(), [[wanted.to_owned()]]);
    }
}
