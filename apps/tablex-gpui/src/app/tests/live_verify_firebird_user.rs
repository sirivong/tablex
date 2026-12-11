// Live verification of the Firebird integration of the app as an account that is not SYSDBA (see
// `rust-engine/crates/dbengine-firebird/tests/live_user.rs` for how the accounts are made):
//
//   TABLEX_TEST_FIREBIRD_URI='firebird://SYSDBA:<password>@HOST:PORT//var/lib/firebird/data/test.fdb'        (makes the objects)
//   TABLEX_TEST_FIREBIRD_USER_URI='firebird://TXPLAIN:<password>@HOST:PORT//var/lib/firebird/data/test.fdb'  (a plain account)
//   TABLEX_TEST_FIREBIRD_RDBADMIN_URI='firebird://TXADMIN:<password>@HOST:PORT//var/lib/firebird/data/test.fdb?role=RDB$ADMIN'
//   TABLEX_TEST_FIREBIRD_GBAK=<a gbak that reaches the server>                                                  (the backup test)
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_firebird_user

/// The account (upper case) and the password of a Firebird URI.
fn fb_account(uri: &str) -> (String, String) {
    let (account, password) = uri
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('@'))
        .and_then(|(credentials, _)| credentials.split_once(':'))
        .expect("a URI with an account and a password");
    (account.to_uppercase(), password.to_owned())
}

/// A session of SYSDBA that makes the objects of a test and drops them again, pass or fail.
struct FirebirdAdmin(crate::app::accounts::DriverCatalog, Vec<String>);

impl FirebirdAdmin {
    fn new(rig: &SqlRig<'_>, sysdba_uri: &str) -> Self {
        let session = rig
            .handle
            .connect(&serde_json::json!({ "uri": sysdba_uri }).to_string())
            .map(crate::app::accounts::DriverCatalog::of_session)
            .unwrap_or_else(|error| panic!("a SYSDBA connection: {error}"));
        Self(session, Vec::new())
    }

    /// Makes an object; `drop` undoes it (run newest first at the end).
    fn make(&mut self, create: &str, drop: &str) {
        self.0.run(create).unwrap_or_else(|error| panic!("{create}: {error}"));
        self.1.push(drop.to_owned());
    }

    fn run(&mut self, sql: &str) {
        self.0.run(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

impl Drop for FirebirdAdmin {
    fn drop(&mut self) {
        for sql in self.1.iter().rev() {
            let _ = self.0.run(sql);
        }
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (SYSDBA) and TABLEX_TEST_FIREBIRD_USER_URI (a plain account)"]
fn live_verify_firebird_user_a_plain_account_browses_reads_edits_and_explains_what_it_may_and_is_told_what_it_may_not(cx: &mut TestAppContext) {
    use engine_plan::ExplainDialect;
    let (Some(plain_uri), Some(sysdba_uri)) = (vc_uri("TABLEX_TEST_FIREBIRD_USER_URI"), vc_uri("TABLEX_TEST_FIREBIRD_URI")) else { return };
    let (account, password) = fb_account(&plain_uri);
    let database = fb_label(&plain_uri);
    let s = vc_name("cf_vu").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &plain_uri);
    let key = rig.key.clone();
    let mut admin = FirebirdAdmin::new(&rig, &sysdba_uri);
    for table in ["OPEN", "RW", "CLOSED"] {
        admin.make(&format!("CREATE TABLE {s}_{table} (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(20))"), &format!("DROP TABLE {s}_{table}"));
        admin.run(&format!("INSERT INTO {s}_{table} VALUES (1, 'row of {table}')"));
    }
    admin.run(&format!("GRANT SELECT ON {s}_OPEN TO {account}"));
    admin.run(&format!("GRANT ALL ON {s}_RW TO {account}"));
    admin.make(&format!("CREATE VIEW {s}_VIEW AS SELECT ID, V FROM {s}_OPEN"), &format!("DROP VIEW {s}_VIEW"));
    admin.run(&format!("GRANT SELECT ON {s}_VIEW TO {account}"));
    admin.make(
        &format!("CREATE PROCEDURE {s}_P_CLOSED RETURNS (B INTEGER) AS BEGIN B = 1; SUSPEND; END"),
        &format!("DROP PROCEDURE {s}_P_CLOSED"),
    );
    rig.set_page_size(1000);

    // 1. The navigator is the catalog, which every account reads: the tables it may not read are listed, and so are their columns.
    rig.expand(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    rig.expand(&schema_node(&key, &database, ""));
    rig.expand(&group_node(&key, &database, "", ObjectGroup::Tables));
    let mine: Vec<String> = rig.tree_children(&group_node(&key, &database, "", ObjectGroup::Tables)).into_iter().filter(|name| name.starts_with(&s)).collect();
    assert_eq!(mine, [format!("{s}_CLOSED"), format!("{s}_OPEN"), format!("{s}_RW")]);
    assert!(rig.navigator_errors().iter().all(Option::is_none), "{:?}", rig.navigator_errors());
    let closed = object_node(&key, &database, "", &format!("{s}_CLOSED"));
    rig.expand(&closed);
    rig.expand(&closed.table_folder(crate::navigator::TableFolder::Columns).expect("a table"));
    assert_eq!(rig.tree_children(&closed.table_folder(crate::navigator::TableFolder::Columns).unwrap()), ["ID", "V"]);
    rig.click_node(&closed, "nav-disclosure");

    // 2. What it was not granted says so, in the server's words, and the next run works. (Before a table is opened: a table tab runs its own SELECT.)
    rig.run(&format!("SELECT * FROM {s}_CLOSED"));
    rig.wait_not_running("the select of a table it may not read");
    match rig.status() {
        crate::query::QueryStatus::Failed(message) => {
            assert!(message.contains(&format!("no permission for SELECT access to TABLE {s}_CLOSED")), "{message}");
            assert!(!message.contains(&password), "the password is not in the message: {message}");
        }
        other => panic!("{other:?}"),
    }
    rig.run(&format!("SELECT * FROM {s}_RW"));
    rig.wait_not_running("the next select");
    assert_eq!(rig.rows(), 1);
    rig.run(&format!("SELECT B FROM {s}_P_CLOSED"));
    rig.wait_not_running("the procedure it may not execute");
    assert!(matches!(rig.status(), crate::query::QueryStatus::Failed(message) if message.contains(&format!("no permission for EXECUTE access to PROCEDURE {s}_P_CLOSED"))), "{:?}", rig.status());
    rig.run(&format!("CREATE TABLE {s}_NEW (A INTEGER)"));
    rig.wait_not_running_or_confirm();
    assert!(matches!(rig.status(), crate::query::QueryStatus::Failed(message) if message.to_lowercase().contains("no permission") || message.contains("no privilege")), "{:?}", rig.status());

    // 4. Explain: the plan of what it may read, and the server's refusal for what it may not.
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, cx| {
        this.workspace.activate_tab(tab);
        cx.notify();
    });
    settle(rig.visual);
    rig.set_sql(&format!("SELECT * FROM {s}_OPEN WHERE ID = 1"));
    rig.click("explain-query");
    rig.wait_not_running("the explain run");
    assert!(rig.plan_nodes().is_some_and(|nodes| nodes >= 2), "{:?} {:?}", rig.status(), rig.log_text());
    app.read_with(rig.visual, |this, _| assert_eq!(this.workspace.runtime(tab).unwrap().plan.as_ref().unwrap().dialect, ExplainDialect::Firebird));
    rig.set_sql(&format!("SELECT * FROM {s}_CLOSED"));
    rig.click("explain-query");
    rig.wait_not_running("the explain run of a table it may not read");
    assert!(
        matches!(rig.status(), crate::query::QueryStatus::Failed(message) if message.contains(&format!("no permission for SELECT access to TABLE {s}_CLOSED"))),
        "{:?}",
        rig.status()
    );

    // 3. What it was granted opens in the grid.
    rig.open_table_in(&database, None, &format!("{s}_OPEN"));
    rig.wait_structure();
    assert_eq!(rig.grid_rows(), [["1", "row of OPEN"]]);
    rig.open_table_in(&database, None, &format!("{s}_VIEW"));
    assert_eq!(rig.rows(), 1);

    // 4. An edit of a table it may only read: the Apply fails with the server's words, and the edit is still staged.
    rig.rerun_table("", "");
    rig.open_table_in(&database, None, &format!("{s}_OPEN"));
    rig.wait_structure();
    rig.edit_cell(0, 1, "changed");
    rig.apply();
    rig.wait_apply_finished_or_error();
    let log = rig.log_text().join("\n");
    assert!(log.contains(&format!("no permission for UPDATE access to TABLE {s}_OPEN")), "{log}");
    assert!(!log.contains(&password), "{log}");
    assert_eq!(rig.staged(), (1, 0));
    assert_eq!(dt_select(&rig.session, &format!("SELECT V FROM {s}_OPEN")), "row of OPEN");
    // The one it has every right on takes an edit, an insert and a delete.
    rig.open_table_in(&database, None, &format!("{s}_RW"));
    rig.wait_structure();
    rig.edit_cell(0, 1, "edited");
    rig.stage_insert(r#"{"ID": 2, "V": "new"}"#);
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(dt_select(&rig.session, &format!("SELECT V FROM {s}_RW WHERE ID = 1")), "edited");
    assert_eq!(dt_select(&rig.session, &format!("SELECT COUNT(*) FROM {s}_RW")), "2");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_USER_URI (a plain account), TABLEX_TEST_FIREBIRD_GBAK and TABLEX_TEST_FIREBIRD_RDBADMIN_URI"]
fn live_verify_firebird_user_a_backup_by_an_account_that_does_not_own_the_database_ends_with_gbaks_own_words(cx: &mut TestAppContext) {
    use crate::backup::command::FirebirdBackupOptions;
    use crate::backup::job::{run_backup, BackupJob, DumpOptions, Outcome, ToolConnection};
    use crate::backup::process::{CancelToken, RunState};
    use crate::backup::secrets::PrivateDirs;
    use crate::backup::tools::{Locator, ToolPaths};
    let (Some(plain_uri), Ok(gbak)) = (vc_uri("TABLEX_TEST_FIREBIRD_USER_URI"), std::env::var("TABLEX_TEST_FIREBIRD_GBAK")) else { return };
    let (_, password) = fb_account(&plain_uri);
    for (label, uri, completes) in [
        ("a plain account", plain_uri.clone(), false),
        ("an account with RDB$ADMIN", std::env::var("TABLEX_TEST_FIREBIRD_RDBADMIN_URI").unwrap_or_default(), true),
    ] {
        if uri.is_empty() {
            continue;
        }
        let rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
        let saved = rig.app.read_with(rig.visual, |this, _| this.saved_connections.iter().find(|saved| saved.matches_id(&rig.key)).cloned().expect("the connection"));
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("by-user.fbk");
        let (state, cancel) = (RunState::new(), std::sync::Arc::new(CancelToken::default()));
        let report = run_backup(
            BackupJob {
                connection: ToolConnection { saved, live_uri: Some(engine_connect::records::RuntimeUri::new(uri.clone())), tunnel: None },
                database: fb_label(&uri),
                options: DumpOptions::Firebird(FirebirdBackupOptions::default()),
                output: file.clone(),
                paths: ToolPaths { gbak: gbak.clone(), ..ToolPaths::default() },
                server_major: None,
                dirs: PrivateDirs::default(),
            },
            &Locator::system(),
            &state,
            &cancel,
            &|| {},
        );
        eprintln!("{label}: {report:?}");
        let log: String = state.range(0..400).iter().map(|line| line.text.clone()).collect::<Vec<_>>().join("\n");
        assert!(!format!("{report:?}{log}").contains(&password), "{label}: the password is in no report or log");
        match (&report.outcome, completes) {
            (Outcome::Completed, true) => assert!(file.is_file() && report.bytes > 0, "{label}: {report:?}"),
            (Outcome::Failed(message), false) => {
                assert!(!message.trim().is_empty() && message.to_lowercase().contains("gbak"), "{label}: gbak's words: {message}");
                assert!(!file.exists(), "{label}: no file is left");
                assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 0, "{label}: no half file beside it");
            }
            (other, _) => panic!("{label}: {other:?}"),
        }
    }

}
