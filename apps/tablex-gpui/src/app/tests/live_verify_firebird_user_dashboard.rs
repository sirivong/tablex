// The Server Dashboard of the app as accounts that are not SYSDBA (see `live_verify_firebird_user.rs` for the servers it needs). Included in the
// module of `dashboard.rs`, whose rig it uses.

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_USER_URI (a plain account) and TABLEX_TEST_FIREBIRD_RDBADMIN_URI"]
fn live_verify_firebird_user_the_dashboard_works_for_a_plain_account_with_what_the_monitoring_tables_give_it(cx: &mut TestAppContext) {
    for env in ["TABLEX_TEST_FIREBIRD_USER_URI", "TABLEX_TEST_FIREBIRD_RDBADMIN_URI"] {
        let Some(uri) = vc_uri(env) else { return };
        let rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
        let SqlRig { app, visual, key, handle, .. } = rig;
        let mut rig = DbRig { app, visual, server: Default::default() };
        rig.open(&key);
        let first = rig.snapshot();
        assert_eq!(first.error, None, "{env}: {first:?}");
        assert!(first.charts.iter().any(|chart| chart.current.iter().any(Option::is_some)), "{env}: gauges have values: {first:?}");
        // Load from a second session of the account, and its rates move (an account sees its own sessions' counters).
        let mut worker = handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map(crate::app::accounts::DriverCatalog::of_session).unwrap_or_else(|error| panic!("a second connection: {error}"));
        let table = vc_name("cf_vu_dash").to_uppercase();
        let load = [format!("SELECT COUNT(*) FROM RDB$RELATION_FIELDS A, RDB$RELATION_FIELDS B WHERE A.RDB$FIELD_POSITION + B.RDB$FIELD_POSITION < 0 /* {table} */")];
        rig.click("dashboard-interval");
        rig.visual.simulate_keystrokes("up up enter");
        settle(rig.visual);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let running = stop.clone();
        let thread = std::thread::spawn(move || {
            while !running.load(std::sync::atomic::Ordering::Relaxed) {
                for statement in &load {
                    let _ = worker.run(statement);
                }
            }
        });
        let moved = live_wait_for(&mut rig, "the rates move under load", |snapshot| {
            ["rows_read"].iter().all(|id| snapshot.charts.iter().find(|chart| chart.id == *id).is_some_and(|chart| chart.current.iter().any(|value| value.is_some_and(|value| value > 0.0))))
        });
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        thread.join().unwrap();
        assert!(moved.charts.iter().all(|chart| chart.values[0].len() >= 2), "{env}");
        let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
        rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
        settle(rig.visual);
    }
}

