// The Process List of the app as accounts that are not SYSDBA (see `live_verify_firebird_user.rs` for the servers it needs). Included in the
// module of `process_list.rs`, whose rig it uses.

/// A statement that runs for minutes, on a session of its own, tagged so that the Process List finds it. It ends with the session.
struct FirebirdBusy {
    done: std::sync::mpsc::Receiver<(Result<(), String>, std::time::Duration)>,
    tag: String,
}

impl FirebirdBusy {
    fn start(rig_handle: &std::sync::Arc<engine_driver_host::DriverHandle>, uri: &str) -> Self {
        let tag = format!("tagfu{}", &uuid::Uuid::new_v4().to_simple().to_string()[..10]);
        let mut worker = rig_handle
            .connect(&serde_json::json!({ "uri": uri }).to_string())
            .map(crate::app::accounts::DriverCatalog::of_session)
            .unwrap_or_else(|error| panic!("a connection for the long statement: {error}"));
        let (sender, done) = std::sync::mpsc::channel();
        let statement = format!("EXECUTE BLOCK AS DECLARE I BIGINT = 0; BEGIN /* {tag} */ WHILE (I < 4000000000) DO I = I + 1; END");
        let started = std::time::Instant::now();
        std::thread::spawn(move || {
            let result = worker.run(&statement).map_err(|error| error.to_string());
            let _ = sender.send((result, started.elapsed()));
        });
        Self { done, tag }
    }

    /// Whether the statement has ended, and how.
    fn ended(&self) -> Option<(Result<(), String>, std::time::Duration)> {
        self.done.try_recv().ok()
    }
}

/// Ends every session that runs a statement with `tag` in it (the clean-up of a test that left one running), as SYSDBA.
fn firebird_end_tagged(admin: &mut FirebirdAdmin, tags: &[&str]) {
    for tag in tags {
        let _ = admin.0.run(&format!(
            "DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID IN (SELECT MON$ATTACHMENT_ID FROM MON$STATEMENTS WHERE MON$SQL_TEXT CONTAINING '{tag}') AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION"
        ));
    }
}

/// The users in the list of the Process List, as shown.
fn firebird_listed_users(rig: &mut PlRig<'_>) -> Vec<String> {
    let mut users: Vec<String> = rig.snapshot().cells.iter().map(|cells| cells[1].clone()).collect();
    users.sort();
    users.dedup();
    users
}

/// Types `text` in the filter of the Process List.
fn firebird_filter(rig: &mut PlRig<'_>, text: &str) {
    let filter = rig.visual.debug_bounds("process-list-filter").expect("the filter");
    rig.visual.simulate_click(filter.center(), Default::default());
    rig.visual.simulate_keystrokes("secondary-a backspace");
    if !text.is_empty() {
        oa_type(rig.visual, "process-list-filter", text);
    }
    settle(rig.visual);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (SYSDBA) and TABLEX_TEST_FIREBIRD_USER_URI (a plain account)"]
fn live_verify_firebird_user_the_process_list_of_a_plain_account_lists_its_own_sessions_and_says_why_it_cannot_end_one(cx: &mut TestAppContext) {
    let (Some(plain_uri), Some(sysdba_uri)) = (vc_uri("TABLEX_TEST_FIREBIRD_USER_URI"), vc_uri("TABLEX_TEST_FIREBIRD_URI")) else { return };
    let (account, _) = fb_account(&plain_uri);
    let rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &plain_uri);
    let mut admin = FirebirdAdmin::new(&rig, &sysdba_uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    // A session of SYSDBA and one of the plain account, each in a long statement.
    let others = FirebirdBusy::start(&handle, &sysdba_uri);
    let own = FirebirdBusy::start(&handle, &plain_uri);
    let mut rig = PlRig { app, visual, server: Default::default() };
    rig.open(&key);
    rig.click("process-list-hide-idle");
    // The account sees its own sessions: the app's two, and the long statement. Not the one of SYSDBA, which is running all the same.
    firebird_filter(&mut rig, &own.tag);
    let mut found = false;
    for _ in 0..40 {
        rig.click("process-list-refresh");
        rig.wait_idle();
        if rig.snapshot().keys.len() == 1 {
            found = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(found, "its own long statement is listed: {:?}", rig.snapshot());
    assert_eq!(firebird_listed_users(&mut rig), std::slice::from_ref(&account));
    firebird_filter(&mut rig, &others.tag);
    rig.click("process-list-refresh");
    rig.wait_idle();
    assert_eq!(rig.snapshot().keys.len(), 0, "the statement of SYSDBA is not listed for an account that is not SYSDBA or the owner: {:?}", rig.snapshot());
    firebird_filter(&mut rig, "");
    rig.click("process-list-refresh");
    rig.wait_idle();
    assert_eq!(firebird_listed_users(&mut rig), std::slice::from_ref(&account), "every session shown is the account's own");
    assert!(rig.snapshot().cells.iter().any(|cells| cells[0].contains("(this app)")));
    assert!(rig.snapshot().error.is_none(), "{:?}", rig.snapshot());

    // End and Cancel on its own session are refused by the server (the account has no right on the monitoring tables): the tab says so in the
    // server's words, nothing ends, and the list is read again.
    firebird_filter(&mut rig, &own.tag);
    rig.click("process-list-refresh");
    rig.wait_idle();
    rig.select(0);
    for (button, table) in [("process-list-cancel", "MON$STATEMENTS"), ("process-list-kill", "MON$ATTACHMENTS")] {
        assert!(rig.snapshot().cancel_enabled && rig.snapshot().kill_enabled);
        rig.click(button);
        assert!(rig.dialog_open(), "{button}: the dialog asks");
        rig.click("process-confirm-run");
        let mut notice = None;
        for _ in 0..80 {
            rig.visual.run_until_parked();
            rig.wait_idle();
            notice = rig.snapshot().notice;
            if notice.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let (message, failed) = notice.unwrap_or_else(|| panic!("{button}: the tab says what happened"));
        assert!(failed && message.contains(&format!("no permission for DELETE access to TABLE {table}")), "{button}: {message}");
        assert!(rig.snapshot().keys.len() == 1, "{button}: the statement is still listed");
    }
    assert!(own.ended().is_none() && others.ended().is_none(), "no statement was ended");
    firebird_end_tagged(&mut admin, &[&own.tag, &others.tag]);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (SYSDBA) and TABLEX_TEST_FIREBIRD_RDBADMIN_URI (an account with the role RDB$ADMIN)"]
fn live_verify_firebird_user_the_process_list_of_an_rdb_admin_account_lists_every_session_and_ends_one_of_sysdba(cx: &mut TestAppContext) {
    let (Some(admin_uri), Some(sysdba_uri)) = (vc_uri("TABLEX_TEST_FIREBIRD_RDBADMIN_URI"), vc_uri("TABLEX_TEST_FIREBIRD_URI")) else { return };
    let (account, _) = fb_account(&admin_uri);
    let rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &admin_uri);
    let mut sysdba = FirebirdAdmin::new(&rig, &sysdba_uri);
    let SqlRig { app, visual, key, handle, .. } = rig;
    let others = FirebirdBusy::start(&handle, &sysdba_uri);
    let mut rig = PlRig { app, visual, server: Default::default() };
    rig.open(&key);
    rig.click("process-list-hide-idle");
    firebird_filter(&mut rig, &others.tag);
    let mut found = false;
    for _ in 0..40 {
        rig.click("process-list-refresh");
        rig.wait_idle();
        if rig.snapshot().keys.len() == 1 {
            found = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(found, "the statement of SYSDBA is listed for the account with RDB$ADMIN: {:?}", rig.snapshot());
    assert_eq!(firebird_listed_users(&mut rig), ["SYSDBA".to_owned()]);
    firebird_filter(&mut rig, "");
    rig.click("process-list-refresh");
    rig.wait_idle();
    let users = firebird_listed_users(&mut rig);
    assert!(users.contains(&"SYSDBA".to_owned()) && users.contains(&account), "{users:?}");
    // Cancel stops the statement and keeps the session; End removes the session.
    firebird_filter(&mut rig, &others.tag);
    rig.click("process-list-refresh");
    rig.wait_idle();
    rig.select(0);
    let started = std::time::Instant::now();
    rig.click("process-list-cancel");
    rig.click("process-confirm-run");
    let ended = loop {
        rig.visual.run_until_parked();
        if let Some(ended) = others.ended() {
            break ended;
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "the statement did not end");
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert!(ended.0.is_err(), "the statement was cancelled, not finished: {ended:?}");
    rig.wait_idle();
    assert!(rig.snapshot().notice.is_some_and(|(_, failed)| !failed), "the tab says it was sent");
    firebird_end_tagged(&mut sysdba, &[&others.tag]);
}

