// Passwords of connections that do not save theirs: typed in the connection dialog or in the prompt,
// kept in memory for this run only. The database is the scripted `MiniRedis` behind the REAL Redis
// driver dylib (it sees every `AUTH`); the credential store is a fake of the test's own, so nothing
// here touches the Keychain, and the connection store is the test process's temporary data dir.

/// A thread-safe credential store of the test's own.
#[derive(Default)]
struct TestKeys(
    std::sync::Mutex<std::collections::HashMap<(crate::credentials::SecretKind, String), String>>,
    std::sync::atomic::AtomicUsize,
);

impl TestKeys {
    fn saved(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// How many secrets were written.
    fn writes(&self) -> usize {
        self.1.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn password_of(&self, id: &str) -> Option<String> {
        self.0.lock().unwrap().get(&(crate::credentials::SecretKind::Database, id.to_owned())).cloned()
    }
}

impl crate::credentials::CredentialStore for TestKeys {
    fn load(&self, kind: crate::credentials::SecretKind, account: &str) -> Result<Option<String>, crate::credentials::CredentialError> {
        Ok(self.0.lock().unwrap().get(&(kind, account.to_owned())).cloned())
    }
    fn write(&self, kind: crate::credentials::SecretKind, account: &str, password: &str) -> Result<(), crate::credentials::CredentialError> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.lock().unwrap().insert((kind, account.to_owned()), password.to_owned());
        Ok(())
    }
    fn delete(&self, kind: crate::credentials::SecretKind, account: &str) -> Result<(), crate::credentials::CredentialError> {
        self.0.lock().unwrap().remove(&(kind, account.to_owned()));
        Ok(())
    }
}

const SERVER_PASSWORD: &str = "srv-pw-needle-7";

/// An app with the real Redis driver installed, a server that wants `SERVER_PASSWORD` and no
/// connection yet.
struct PasswordRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    key: String,
    redis: MiniRedis,
    keys: std::sync::Arc<TestKeys>,
    store_dir: std::path::PathBuf,
}

impl<'a> PasswordRig<'a> {
    fn new(cx: &'a mut TestAppContext, server_password: Option<&str>) -> Self {
        let dylib = built_driver("dbengine-redis", "abi-v2");
        cx.dispatcher.allow_parking();
        cx.update(|cx| cx.set_reduce_motion(true));
        let (app, visual) = sidebar_test_app(cx);
        visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
        settle(visual);
        let store_dir = std::env::temp_dir().join(format!("tablex-password-store-{}", uuid::Uuid::new_v4()));
        let store = engine_driver_host::InstalledDriverStore::new(&store_dir);
        let sha256 = driver_sha256(&dylib);
        store
            .save(engine_driver_host::InstalledDriverRecord {
                id: "redis".into(),
                version: "0.0.0-test".into(),
                path: dylib,
                sha256,
                team_id: "TEST".into(),
                installed_at: "2026-10-11T00:00:00Z".into(),
                app_abi_version: 2,
                uri_schemes: vec!["redis".into(), "rediss".into()],
                license: "MIT".into(),
                source_repo: String::new(),
                disabled: false,
                ..Default::default()
            })
            .unwrap();
        let keys = std::sync::Arc::new(TestKeys::default());
        let keys_for_app: std::sync::Arc<dyn crate::credentials::CredentialStore + Send + Sync> = keys.clone();
        app.update(visual, |this, _| {
            this.scenario_ui.service = None;
            this.driver_ui.store = std::sync::Arc::new(store.clone());
            this.driver_ui.installed = drivers::DriverManagerUi::installed_ids(&store);
            this.connection_ui.credentials = keys_for_app;
        });
        Self { app, visual, key: String::new(), redis: MiniRedis::start_requiring(server_password), keys, store_dir }
    }

    /// A saved Redis connection (`user` empty: no user), with a record in the connection store when
    /// `stored`, that saves no password.
    fn add_connection(&mut self, user: &str, stored: bool) -> String {
        let id = uuid::Uuid::new_v4();
        let authority = if user.is_empty() { String::new() } else { format!("{user}@") };
        let mut form = ConnectionFormState {
            id: Some(id),
            name: format!("Cache {id}"),
            kind: ConnectionKind::Redis,
            uri: format!("redis://{authority}127.0.0.1:{}", self.redis.addr.port()),
            use_uri: true,
            save_password: false,
            ..Default::default()
        };
        form.parse_uri_fields();
        let record = form.to_record(1.0, None).unwrap();
        assert!(!record.save_password);
        if stored {
            engine_storage::connection::upsert_connection(&record).unwrap();
        }
        let saved = SavedConnection::from_record(&record);
        self.app.update(self.visual, |this, cx| {
            this.saved_connections.push(saved);
            this.navigator.set_connections(this.saved_connections.clone());
            this.sync_sidebar_connections(cx);
        });
        self.key = id.to_string();
        self.key.clone()
    }

    fn connect(&mut self) {
        let key = self.key.clone();
        self.app.update(self.visual, |this, cx| this.ensure_connected(key, None, cx));
        settle(self.visual);
    }

    fn status(&self) -> ConnectionStatus {
        self.app.read_with(self.visual, |this, _| this.sessions.status(&self.key))
    }

    fn wait_status(&mut self, label: &'static str, ready: impl Fn(&ConnectionStatus) -> bool) {
        let (app, key) = (self.app.clone(), self.key.clone());
        wait_until(self.visual, label, |visual| app.read_with(visual, |this, _| ready(&this.sessions.status(&key))));
        settle(self.visual);
    }

    fn wait_connected(&mut self) {
        self.wait_status("the connection", |status| matches!(status, ConnectionStatus::Connected));
    }

    fn wait_failed(&mut self) -> String {
        self.wait_status("the connect to fail", |status| matches!(status, ConnectionStatus::Failed(_)));
        let ConnectionStatus::Failed(message) = self.status() else { unreachable!() };
        message
    }

    fn wait_dialog(&mut self, selector: &'static str) {
        wait_until(self.visual, selector, |visual| {
            settle(visual);
            visual.debug_bounds(selector).is_some()
        });
    }

    fn rendered(&mut self, selector: &'static str) -> bool {
        settle(self.visual);
        self.visual.debug_bounds(selector).is_some()
    }

    fn click(&mut self, selector: &'static str) {
        settle(self.visual);
        click_debug_button(self.visual, selector);
        settle(self.visual);
    }

    /// How many password prompts have opened.
    fn prompts(&self) -> usize {
        self.app.read_with(self.visual, |this, _| this.tunnel_ui.opened_dialogs.iter().filter(|name| **name == "db-password").count())
    }

    fn remembered(&self) -> bool {
        self.app.read_with(self.visual, |this, _| this.connection_ui.session_passwords.contains(&self.key))
    }

    fn forget_session_passwords(&mut self) {
        let key = self.key.clone();
        self.app.update(self.visual, |this, _| this.connection_ui.session_passwords.clear(&key));
    }

    /// The last password the server was asked to accept.
    fn last_auth(&self) -> Option<String> {
        self.redis.auths().last().and_then(|args| args.last().cloned())
    }

    fn disconnect(&mut self) {
        let key = self.key.clone();
        self.app.update(self.visual, |this, cx| this.disconnect_connection(&key, cx));
        settle(self.visual);
    }

    fn log_text(&self) -> String {
        self.app.read_with(self.visual, |this, _| this.error_log.log.export_text())
    }

    fn errors_logged(&self) -> usize {
        self.app.read_with(self.visual, |this, _| this.error_log.log.len())
    }

    fn saved_record(&self) -> engine_storage::connection::SavedConnectionRecord {
        engine_storage::connection::get_connection(&self.key.to_uppercase()).unwrap().expect("a stored record")
    }
}

impl Drop for PasswordRig<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.store_dir);
    }
}

#[gpui::test]
fn a_password_typed_in_the_new_connection_dialog_and_not_saved_is_used_to_connect(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, Some(SERVER_PASSWORD));
    let url = format!("redis://alice@127.0.0.1:{}", rig.redis.addr.port());
    let name = format!("Typed {}", uuid::Uuid::new_v4());
    rig.app.update_in(rig.visual, |this, window, cx| this.open_connection_dialog(None, window, cx));
    settle(rig.visual);
    rig.click("connection-picker-category-docs-cache-search");
    rig.click("connection-picker-redis");
    rig.click("connection-picker-next");
    let inputs = rig.app.read_with(rig.visual, |this, _| this.connection_ui.last_inputs.clone().expect("the dialog opened"));
    tls_type(rig.visual, "connection-config-url", &url);
    tls_type(rig.visual, "connection-config-name", &name);
    tls_type(rig.visual, "connection-config-password", SERVER_PASSWORD);
    // "Save password" is on for a new connection: untick it with a real click.
    assert!(inputs.save_password.get());
    let row = rig.visual.debug_bounds("connection-config-save-password").unwrap();
    rig.visual.simulate_click(gpui::point(row.left() + gpui::px(crate::connection_dialog::LABEL_WIDTH + 12.0 + 8.0), row.center().y), Default::default());
    settle(rig.visual);
    assert!(!inputs.save_password.get(), "the box is unticked");
    rig.click("connection-save");

    let saved = rig
        .app
        .read_with(rig.visual, |this, _| this.saved_connections.iter().find(|saved| saved.name == name).cloned())
        .expect("the dialog saved the connection");
    rig.key = saved.id.to_string();
    assert!(!saved.save_password, "the record does not claim a saved password");
    assert!(!rig.saved_record().save_password);
    assert!(!rig.saved_record().uri.contains(SERVER_PASSWORD), "no password in the record");
    assert_eq!(rig.keys.saved(), 0, "nothing was written to the credential store");
    assert!(rig.remembered(), "the typed password is kept for this run");

    // The bug: Save, then connect later. The typed password is used; nobody is asked.
    rig.connect();
    rig.wait_connected();
    assert_eq!(rig.prompts(), 0);
    assert_eq!(rig.last_auth().as_deref(), Some(SERVER_PASSWORD), "the server got the typed password");
    assert_eq!(rig.keys.saved(), 0);
    assert!(!rig.log_text().contains(SERVER_PASSWORD));
}

#[gpui::test]
fn after_a_relaunch_connecting_asks_for_the_password_and_enter_connects(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, Some(SERVER_PASSWORD));
    rig.add_connection("alice", false);
    assert!(!rig.remembered(), "a new run of the app knows no password");
    rig.connect();
    // The attempt waits for the answer, and nothing is sent before it.
    assert_eq!(rig.status(), ConnectionStatus::Connecting);
    rig.wait_dialog("password-prompt-input");
    assert!(rig.rendered("password-prompt-save") && rig.rendered("password-prompt-ok") && rig.rendered("password-prompt-cancel"));
    assert_eq!(rig.redis.connections(), 0);
    // The masked input has the focus: typing needs no click.
    rig.visual.simulate_input(SERVER_PASSWORD);
    rig.visual.simulate_keystrokes("enter");
    rig.wait_connected();
    assert_eq!(rig.prompts(), 1);
    assert_eq!(rig.last_auth().as_deref(), Some(SERVER_PASSWORD));
    assert!(rig.remembered());
    assert_eq!(rig.keys.saved(), 0, "not saved without the box");
    assert!(!rig.rendered("password-prompt-input"), "the prompt closed");

    // Connecting again in this run does not ask again.
    rig.disconnect();
    rig.connect();
    rig.wait_connected();
    assert_eq!(rig.prompts(), 1);
    assert!(!rig.log_text().contains(SERVER_PASSWORD));
}

#[gpui::test]
fn cancelling_the_password_prompt_leaves_the_connection_disconnected_without_an_error(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, Some(SERVER_PASSWORD));
    rig.add_connection("alice", false);
    let before = rig.errors_logged();
    for (index, escape) in [true, false].into_iter().enumerate() {
        rig.connect();
        rig.wait_dialog("password-prompt-input");
        if escape {
            rig.visual.simulate_keystrokes("escape");
        } else {
            rig.click("password-prompt-cancel");
        }
        settle(rig.visual);
        assert_eq!(rig.status(), ConnectionStatus::Disconnected, "attempt {index}");
        assert!(!rig.rendered("password-prompt-input"));
        assert!(!rig.remembered());
    }
    assert_eq!(rig.prompts(), 2, "the next connect asks again");
    assert_eq!(rig.errors_logged(), before, "no error was reported");
    assert_eq!(rig.redis.connections(), 0, "nothing was sent");
}

#[gpui::test]
fn saving_the_password_in_the_prompt_stores_it_and_the_next_connect_does_not_ask(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, Some(SERVER_PASSWORD));
    rig.add_connection("alice", true);
    rig.connect();
    rig.wait_dialog("password-prompt-input");
    // The "Save password" box: a real click on its square, left of the label.
    let row = rig.visual.debug_bounds("password-prompt-save").unwrap();
    rig.visual.simulate_click(gpui::point(row.left() + gpui::px(8.0), row.center().y), Default::default());
    settle(rig.visual);
    rig.visual.simulate_input(SERVER_PASSWORD);
    rig.click("password-prompt-ok");
    rig.wait_connected();
    assert_eq!(rig.last_auth().as_deref(), Some(SERVER_PASSWORD));
    assert_eq!(rig.keys.password_of(&rig.key.to_uppercase()).as_deref(), Some(SERVER_PASSWORD), "in the credential store");
    assert!(rig.saved_record().save_password, "the record says so");
    let saved = rig.app.read_with(rig.visual, |this, _| this.saved_connections.iter().find(|saved| saved.matches_id(&rig.key)).cloned().unwrap());
    assert!(saved.save_password, "and so does the app's list");

    // After a relaunch (nothing in memory) the saved password is read, nobody is asked.
    rig.disconnect();
    rig.forget_session_passwords();
    rig.connect();
    rig.wait_connected();
    assert_eq!(rig.prompts(), 1);
    assert_eq!(rig.redis.auths().len(), 2);
    assert_eq!(rig.last_auth().as_deref(), Some(SERVER_PASSWORD));
}

#[gpui::test]
fn a_connection_without_a_user_connects_without_a_prompt(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, None);
    rig.add_connection("", false);
    rig.connect();
    rig.wait_connected();
    assert_eq!(rig.prompts(), 0);
    assert!(rig.redis.auths().is_empty());
}

#[gpui::test]
fn another_session_and_a_reconnect_use_the_session_password_and_a_background_reconnect_never_asks(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, Some(SERVER_PASSWORD));
    rig.add_connection("alice", false);
    rig.app.update(rig.visual, |this, _| this.connection_ui.session_passwords.set(&rig.key, SERVER_PASSWORD));
    rig.connect();
    rig.wait_connected();
    assert_eq!((rig.prompts(), rig.redis.auths().len()), (0, 1));

    // A second session of the connection (a tab in manual commit, a transfer, the structure editor)
    // resolves the address itself once the live one is forgotten (an edit does that).
    let (spec, key) = (rig.key.clone(), rig.key.clone());
    let opened = rig.app.update(rig.visual, |this, _| {
        this.driver_runtime.session_uris.remove(&key);
        let saved = this.saved_of(&spec).cloned().unwrap();
        let handle = this.driver_runtime.session_handles.get(&spec).cloned().unwrap();
        super::structure_edit::apply::SessionSpec {
            handle,
            uri: None,
            saved,
            connect_timeout: 0,
            tunnel: None,
            connector: this.connector(),
            prompts: this.tunnel_prompts(),
        }
    });
    let (session, _tunnel) = std::thread::spawn(move || opened.open()).join().unwrap().expect("the second session opens");
    drop(session);
    assert_eq!(rig.redis.auths().len(), 2, "it authenticated");
    assert_eq!(rig.last_auth().as_deref(), Some(SERVER_PASSWORD));

    // The session is lost: the reconnect uses the password, nobody is asked.
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, _| assert!(this.mark_connection_lost(&key)));
    rig.connect();
    rig.wait_connected();
    assert_eq!((rig.prompts(), rig.redis.auths().len()), (0, 3));

    // A relaunch's recovery has no password: "Password required", and no prompt.
    rig.app.update(rig.visual, |this, _| assert!(this.mark_connection_lost(&key)));
    rig.forget_session_passwords();
    rig.app.update(rig.visual, |this, cx| this.without_prompts(|this| this.ensure_connected(key.clone(), None, cx)));
    let message = rig.wait_failed();
    assert!(crate::connections::is_missing_password_error(&message), "{message}");
    assert_eq!(rig.prompts(), 0);
    assert_eq!(rig.redis.auths().len(), 3, "nothing was sent");
    // The overview offers to enter it, next to Edit Connection.
    let (key, name) = (rig.key.clone(), "Cache".to_owned());
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.open_or_activate_connection_tab(key, name);
        this.reset_active_view();
        cx.notify();
    });
    settle(rig.visual);
    assert!(rig.rendered("connection-enter-password") && rig.rendered("connection-edit-password"));
    rig.click("connection-enter-password");
    rig.wait_dialog("password-prompt-input");
    rig.visual.simulate_input(SERVER_PASSWORD);
    rig.visual.simulate_keystrokes("enter");
    rig.wait_connected();
    assert_eq!(rig.prompts(), 1);
}

#[gpui::test]
fn a_wrong_password_fails_forgets_it_and_the_enter_password_button_asks_again(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, Some(SERVER_PASSWORD));
    rig.add_connection("alice", false);
    rig.connect();
    rig.wait_dialog("password-prompt-input");
    rig.visual.simulate_input("not-the-password-9");
    rig.visual.simulate_keystrokes("enter");
    let message = rig.wait_failed();
    assert!(!message.contains("not-the-password-9"), "{message}");
    assert!(!rig.remembered(), "a refused password is forgotten");
    assert_eq!(rig.last_auth().as_deref(), Some("not-the-password-9"));
    assert!(!rig.log_text().contains("not-the-password-9"));

    // The overview shows the failure, with Enter Password next to Retry and Edit.
    let (key, name) = (rig.key.clone(), "Cache".to_owned());
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.open_or_activate_connection_tab(key, name);
        this.reset_active_view();
        cx.notify();
    });
    settle(rig.visual);
    for selector in ["connection-enter-password", "connection-failed-retry", "connection-failed-edit"] {
        assert!(rig.rendered(selector), "{selector}");
    }
    rig.click("connection-enter-password");
    rig.wait_dialog("password-prompt-input");
    rig.visual.simulate_input(SERVER_PASSWORD);
    rig.visual.simulate_keystrokes("enter");
    rig.wait_connected();
    assert_eq!(rig.prompts(), 2);
    assert_eq!(rig.last_auth().as_deref(), Some(SERVER_PASSWORD));

    // Retry on a refused password asks again too.
    rig.disconnect();
    rig.forget_session_passwords();
    rig.connect();
    rig.wait_dialog("password-prompt-input");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert_eq!(rig.prompts(), 3);
}

#[gpui::test]
fn editing_the_user_or_host_forgets_the_session_password_and_a_rename_keeps_it(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, None);
    let id = rig.add_connection("alice", true);
    rig.app.update(rig.visual, |this, _| this.connection_ui.session_passwords.set(&id, "kept-for-now"));
    let open_edit = |rig: &mut PasswordRig| {
        let id = rig.key.clone();
        rig.app.update_in(rig.visual, |this, window, cx| {
            let saved = this.saved_connections.iter().find(|saved| saved.matches_id(&id)).cloned().unwrap();
            this.open_connection_dialog(Some(saved), window, cx);
        });
        settle(rig.visual);
    };

    // A new name: the same connection, the password stays.
    open_edit(&mut rig);
    tls_type(rig.visual, "connection-config-name", "Renamed");
    rig.click("connection-save");
    assert!(rig.remembered(), "a rename keeps it");
    assert!(!rig.rendered("connection-save"), "the dialog closed");

    // Another user: it is a different connection, the password is gone.
    open_edit(&mut rig);
    tls_type(rig.visual, "connection-config-username", "bob");
    rig.click("connection-save");
    assert!(rig.saved_record().uri.contains("bob@"), "{}", rig.saved_record().uri);
    assert!(!rig.remembered(), "another user forgets it");

    // Deleting the connection forgets it too.
    rig.app.update(rig.visual, |this, _| this.connection_ui.session_passwords.set(&id, "kept-for-now"));
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| this.delete_connection(&key, cx).unwrap());
    settle(rig.visual);
    assert!(!rig.remembered(), "a deleted connection forgets it");
}

#[gpui::test]
fn testing_a_stored_connection_with_a_typed_password_keeps_it_for_this_run_only(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, Some(SERVER_PASSWORD));
    let id = rig.add_connection("alice", true);
    rig.app.update_in(rig.visual, |this, window, cx| {
        let saved = this.saved_connections.iter().find(|saved| saved.matches_id(&id)).cloned().unwrap();
        this.open_connection_dialog(Some(saved), window, cx);
    });
    settle(rig.visual);
    tls_type(rig.visual, "connection-config-password", SERVER_PASSWORD);
    rig.click("test-connection");
    // The test connects with the typed password and reports it inline.
    let status = rig.app.read_with(rig.visual, |this, _| this.connection_ui.last_inputs.clone().unwrap().test_status);
    wait_until(rig.visual, "the test to report", |_| matches!(*status.borrow(), crate::connection_dialog::TestStatus::Success { .. } | crate::connection_dialog::TestStatus::Failure(_)));
    assert!(matches!(*status.borrow(), crate::connection_dialog::TestStatus::Success { .. }), "{:?}", status.borrow());
    assert_eq!(rig.last_auth().as_deref(), Some(SERVER_PASSWORD));
    assert!(rig.remembered(), "kept for this run, so connecting right after works");
    assert_eq!(rig.keys.saved(), 0, "Test saves nothing");
    assert!(!rig.saved_record().save_password);
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    rig.connect();
    rig.wait_connected();
    assert_eq!(rig.prompts(), 0);
}

/// A credential store that cannot be read.
struct UnreadableKeys;

impl crate::credentials::CredentialStore for UnreadableKeys {
    fn load(&self, _: crate::credentials::SecretKind, _: &str) -> Result<Option<String>, crate::credentials::CredentialError> {
        Err(crate::credentials::CredentialError::NoKeyring)
    }
    fn write(&self, _: crate::credentials::SecretKind, _: &str, _: &str) -> Result<(), crate::credentials::CredentialError> {
        Ok(())
    }
    fn delete(&self, _: crate::credentials::SecretKind, _: &str) -> Result<(), crate::credentials::CredentialError> {
        Ok(())
    }
}

/// An app with a stored PostgreSQL connection that has `password` saved in `store`, and its edit
/// dialog open. Returns the app, the inputs and the record as stored.
fn edit_saved_postgres<'a>(
    cx: &'a mut TestAppContext,
    store: std::sync::Arc<dyn crate::credentials::CredentialStore + Send + Sync>,
    password: &str,
) -> (
    gpui::Entity<AppRoot>,
    &'a mut gpui::VisualTestContext,
    ConnectionDialogInputs,
    engine_storage::connection::SavedConnectionRecord,
) {
    cx.dispatcher.allow_parking();
    cx.update(|cx| cx.set_reduce_motion(true));
    let (app, visual) = sidebar_test_app(cx);
    visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
    settle(visual);
    let mut first = ConnectionFormState {
        id: Some(uuid::Uuid::new_v4()),
        name: format!("Orders {}", uuid::Uuid::new_v4()),
        kind: ConnectionKind::Postgres,
        host: "db.example.com".into(),
        username: "alice".into(),
        database: "shop".into(),
        password: password.into(),
        use_uri: false,
        ..Default::default()
    };
    let record = first.to_record(1.0, None).unwrap();
    assert!(record.save_password);
    engine_storage::connection::upsert_connection(&record).unwrap();
    store.write(crate::credentials::SecretKind::Database, &record.id, password).unwrap();
    let saved = SavedConnection::from_record(&record);
    let for_app = saved.clone();
    app.update(visual, |this, cx| {
        this.scenario_ui.service = None;
        this.connection_ui.credentials = store;
        this.saved_connections.push(for_app);
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    app.update_in(visual, |this, window, cx| this.open_connection_dialog(Some(saved), window, cx));
    settle(visual);
    let inputs = app.read_with(visual, |this, _| this.connection_ui.last_inputs.clone().expect("the dialog opened"));
    (app, visual, inputs, record)
}

fn value_of(visual: &mut gpui::VisualTestContext, input: &gpui::Entity<gpui_component::input::InputState>) -> String {
    visual.read(|cx| input.read(cx).value().to_string())
}

#[gpui::test]
fn editing_a_connection_loads_its_saved_password_and_an_untouched_save_leaves_the_secret_alone(cx: &mut TestAppContext) {
    let keys = std::sync::Arc::new(TestKeys::default());
    let (app, visual, inputs, record) = edit_saved_postgres(cx, keys.clone(), "s3cret");
    let mask = "\u{2022}".repeat(6);
    // The field holds the saved password, masked like any password; the URL shows the mask.
    wait_until(visual, "the saved password", |visual| !value_of(visual, &inputs.password).is_empty());
    assert_eq!(value_of(visual, &inputs.password), "s3cret");
    assert!(inputs.password.read_with(visual, |state, _| state.presentation().is_masked()));
    assert_eq!(value_of(visual, &inputs.uri), format!("postgresql://alice:{mask}@db.example.com/shop"));
    assert!(!visual.debug_bounds("connection-config-saved-password-error").is_some());
    // The Password field's own eye reveals it.
    let field = visual.debug_bounds("connection-config-password").unwrap();
    visual.simulate_click(gpui::point(field.right() - gpui::px(16.0), field.center().y), Default::default());
    settle(visual);
    assert!(!inputs.password.read_with(visual, |state, _| state.presentation().is_masked()));
    // The eye of the URL shows it there too.
    click_debug_button(visual, "connection-config-url-reveal");
    assert_eq!(value_of(visual, &inputs.uri), "postgresql://alice:s3cret@db.example.com/shop");
    click_debug_button(visual, "connection-config-url-reveal");
    assert_eq!(value_of(visual, &inputs.uri), format!("postgresql://alice:{mask}@db.example.com/shop"));
    // Saved as it is: the secret is not written again, the record keeps its flag.
    let writes = keys.writes();
    tls_type(visual, "connection-config-name", "Renamed");
    let form = visual.read(|cx| inputs.read_form(cx, ConnectionFormState::default()));
    assert_eq!(form.password, "", "nothing typed: the form leaves the secret to the store");
    click_debug_button(visual, "connection-save");
    settle(visual);
    assert!(!visual.debug_bounds("connection-save").is_some(), "the dialog closed");
    let stored = engine_storage::connection::get_connection(&record.id).unwrap().unwrap();
    assert_eq!((stored.name.as_str(), stored.save_password, stored.uri.as_str()), ("Renamed", true, record.uri.as_str()));
    assert_eq!(keys.writes(), writes, "the secret was not written again");
    assert_eq!(keys.password_of(&record.id).as_deref(), Some("s3cret"));
    let _ = app;
}

#[gpui::test]
fn a_changed_saved_password_is_saved_and_a_moved_server_takes_the_password_along(cx: &mut TestAppContext) {
    let keys = std::sync::Arc::new(TestKeys::default());
    let (_app, visual, inputs, record) = edit_saved_postgres(cx, keys.clone(), "s3cret");
    wait_until(visual, "the saved password", |visual| !value_of(visual, &inputs.password).is_empty());
    tls_type(visual, "connection-config-password", "n3w-secret");
    click_debug_button(visual, "connection-save");
    settle(visual);
    assert_eq!(keys.password_of(&record.id).as_deref(), Some("n3w-secret"));

    // Another server with the password in the field as loaded: it is saved for the new address.
    let (store, mut record) = (keys.clone(), engine_storage::connection::get_connection(&record.id).unwrap().unwrap());
    let saved = SavedConnection::from_record(&record);
    _app.update_in(visual, |this, window, cx| {
        this.saved_connections.retain(|other| !other.matches_id(&saved.id.to_string()));
        this.saved_connections.push(saved.clone());
        this.open_connection_dialog(Some(saved), window, cx);
    });
    settle(visual);
    let inputs = _app.read_with(visual, |this, _| this.connection_ui.last_inputs.clone().unwrap());
    wait_until(visual, "the saved password", |visual| !value_of(visual, &inputs.password).is_empty());
    assert_eq!(value_of(visual, &inputs.password), "n3w-secret");
    let writes = store.writes();
    tls_type(visual, "connection-config-host", "other.example.com");
    click_debug_button(visual, "connection-save");
    settle(visual);
    record = engine_storage::connection::get_connection(&record.id).unwrap().unwrap();
    assert!(record.uri.contains("other.example.com") && !record.uri.contains("n3w-secret"), "{}", record.uri);
    assert!(record.save_password);
    assert_eq!(store.writes(), writes + 1, "the password was saved for the new address");
    assert_eq!(store.password_of(&record.id).as_deref(), Some("n3w-secret"));
}

#[gpui::test]
fn emptying_the_loaded_password_keeps_the_saved_one_as_it_always_did(cx: &mut TestAppContext) {
    let keys = std::sync::Arc::new(TestKeys::default());
    let (_app, visual, inputs, record) = edit_saved_postgres(cx, keys.clone(), "s3cret");
    wait_until(visual, "the saved password", |visual| !value_of(visual, &inputs.password).is_empty());
    let bounds = visual.debug_bounds("connection-config-password").unwrap();
    visual.simulate_click(gpui::point(bounds.origin.x + gpui::px(200.0), bounds.origin.y + gpui::px(16.0)), Default::default());
    visual.simulate_keystrokes("secondary-a backspace");
    settle(visual);
    assert_eq!(value_of(visual, &inputs.password), "");
    assert_eq!(value_of(visual, &inputs.uri), "postgresql://alice@db.example.com/shop", "no password, no mask");
    click_debug_button(visual, "connection-save");
    settle(visual);
    let stored = engine_storage::connection::get_connection(&record.id).unwrap().unwrap();
    assert!(stored.save_password, "an empty field keeps the saved password");
    assert_eq!(keys.password_of(&record.id).as_deref(), Some("s3cret"));
}

#[gpui::test]
fn a_saved_password_that_cannot_be_read_leaves_the_field_empty_with_a_note_and_a_save_keeps_it(cx: &mut TestAppContext) {
    let (_app, visual, inputs, record) = edit_saved_postgres(cx, std::sync::Arc::new(UnreadableKeys), "s3cret");
    wait_until(visual, "the note", |visual| {
        settle(visual);
        visual.debug_bounds("connection-config-saved-password-error").is_some()
    });
    assert_eq!(value_of(visual, &inputs.password), "");
    assert_eq!(value_of(visual, &inputs.uri), "postgresql://alice@db.example.com/shop");
    tls_type(visual, "connection-config-name", "Renamed");
    click_debug_button(visual, "connection-save");
    settle(visual);
    let stored = engine_storage::connection::get_connection(&record.id).unwrap().unwrap();
    assert!(stored.save_password, "the saved password is kept");
    assert_eq!(stored.name, "Renamed");
}

#[gpui::test]
fn closing_the_edit_dialog_clears_the_loaded_password_and_frees_its_inputs(cx: &mut TestAppContext) {
    let keys = std::sync::Arc::new(TestKeys::default());
    let (app, visual, inputs, _record) = edit_saved_postgres(cx, keys, "s3cret");
    wait_until(visual, "the saved password", |visual| !value_of(visual, &inputs.password).is_empty());
    let password = inputs.password.clone();
    let weak = inputs.downgrade();
    assert!(weak.upgrade().is_some());
    app.update(visual, |this, _| this.connection_ui.last_inputs = None);
    drop(inputs);
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(visual.debug_bounds("connection-save").is_none(), "the dialog closed");
    assert_eq!(value_of(visual, &password), "", "the password does not stay in the closed dialog");
    assert!(weak.upgrade().is_none(), "nothing keeps the dialog's inputs (and the password) alive");
}

/// The form of a Kafka or NATS connection as the dialog holds it, for every way it can sign in: name, form, and whether it has a
/// secret. The secret holds what a URI reads as its own syntax.
fn broker_logins() -> Vec<(&'static str, ConnectionFormState, Option<&'static str>)> {
    use crate::connection_form::{KafkaSasl, NatsAuth};
    const SECRET: &str = "S3 cr@t:/?#%41&=+\u{e9}";
    // An NKey seed starts with its own two letters.
    const SEED: &str = "SU3 cr@t:/?#%41&=+\u{e9}";
    let form = |kind: ConnectionKind, host: &str| ConnectionFormState {
        id: Some(uuid::Uuid::new_v4()),
        name: format!("Broker {}", uuid::Uuid::new_v4()),
        kind,
        host: host.into(),
        use_uri: false,
        ..Default::default()
    };
    let kafka = |sasl: KafkaSasl| {
        let mut form = form(ConnectionKind::Kafka, "k1.example.test,k2.example.test");
        form.kafka_sasl = sasl;
        if sasl != KafkaSasl::None {
            form.username = "ops".into();
            form.password = SECRET.into();
            form.secure = true;
            form.ca_cert = "/etc/ssl/ca.pem".into();
        }
        form
    };
    let nats = |auth: NatsAuth| {
        let mut form = form(ConnectionKind::Nats, "nats.example.test");
        form.nats_auth = auth;
        form.nats_servers = "n2.example.test:4223".into();
        match auth {
            NatsAuth::Password => {
                form.username = "ops".into();
                form.password = SECRET.into();
            }
            NatsAuth::Token => form.password = SECRET.into(),
            NatsAuth::NKey => form.password = SEED.into(),
            NatsAuth::Credentials => form.nats_creds = "/home/me/a b.creds".into(),
            NatsAuth::None => {}
        }
        form
    };
    let with_secret = |form: ConnectionFormState| {
        let secret = (!form.password.is_empty()).then_some(if form.nats_auth == NatsAuth::NKey { SEED } else { SECRET });
        (form, secret)
    };
    [
        ("Kafka without a login", kafka(KafkaSasl::None)),
        ("Kafka PLAIN", kafka(KafkaSasl::Plain)),
        ("Kafka SCRAM-SHA-256", kafka(KafkaSasl::Scram256)),
        ("Kafka SCRAM-SHA-512", kafka(KafkaSasl::Scram512)),
        ("NATS without a login", nats(NatsAuth::None)),
        ("NATS password", nats(NatsAuth::Password)),
        ("NATS token", nats(NatsAuth::Token)),
        ("NATS NKey", nats(NatsAuth::NKey)),
        ("NATS credentials file", nats(NatsAuth::Credentials)),
    ]
    .into_iter()
    .map(|(name, form)| {
        let (form, secret) = with_secret(form);
        (name, form, secret)
    })
    .collect()
}

/// An app whose saved connections keep their passwords in `store`.
fn broker_app(cx: &mut TestAppContext, store: std::sync::Arc<dyn crate::credentials::CredentialStore + Send + Sync>) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    cx.dispatcher.allow_parking();
    cx.update(|cx| cx.set_reduce_motion(true));
    let (app, visual) = sidebar_test_app(cx);
    visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
    settle(visual);
    app.update(visual, |this, _| {
        this.scenario_ui.service = None;
        this.connection_ui.credentials = store;
    });
    (app, visual)
}

/// Saves `form` as a new connection (record, secret) and adds it to the app.
fn add_broker(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, store: &dyn crate::credentials::CredentialStore, mut form: ConnectionFormState) -> engine_storage::connection::SavedConnectionRecord {
    let record = form.to_record(1.0, None).unwrap_or_else(|error| panic!("{}: {error}", form.name));
    engine_storage::connection::upsert_connection(&record).unwrap();
    if record.save_password {
        store.write(crate::credentials::SecretKind::Database, &record.id, &form.password).unwrap();
    }
    let saved = SavedConnection::from_record(&record);
    app.update(visual, |this, cx| {
        this.saved_connections.push(saved);
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    record
}

fn open_broker_dialog(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &str) -> ConnectionDialogInputs {
    let id = id.to_owned();
    app.update_in(visual, |this, window, cx| {
        let saved = this.saved_connections.iter().find(|saved| saved.matches_id(&id)).cloned().unwrap();
        this.open_connection_dialog(Some(saved), window, cx);
    });
    settle(visual);
    app.read_with(visual, |this, _| this.connection_ui.last_inputs.clone().expect("the dialog opened"))
}

#[gpui::test]
fn saving_an_untouched_kafka_or_nats_connection_keeps_its_uri_and_secret_for_every_login(cx: &mut TestAppContext) {
    let keys = std::sync::Arc::new(TestKeys::default());
    let (app, visual) = broker_app(cx, keys.clone());
    for (name, form, secret) in broker_logins() {
        let kind = form.kind;
        let (auth, username) = (form.nats_auth, form.username.clone());
        let record = add_broker(&app, visual, keys.as_ref(), form);
        assert_eq!(record.save_password, secret.is_some(), "{name}");
        // The secret is not in the URI, and what connects carries it whole.
        if let Some(secret) = secret {
            let runtime = engine_connect::records::runtime_uri(&record.uri, secret).unwrap();
            let mut read = ConnectionFormState { kind, uri: runtime, ..Default::default() };
            read.parse_uri_fields();
            assert_eq!((read.password.as_str(), read.username.as_str()), (secret, username.as_str()), "{name}");
            if kind == ConnectionKind::Nats {
                assert_eq!(read.nats_auth, auth, "{name}");
            }
            assert!(!record.uri.contains("cr%40t") && !record.uri.contains("cr@t"), "{name}: {}", record.uri);
        }
        let inputs = open_broker_dialog(&app, visual, &record.id);
        if secret.is_some() {
            wait_until(visual, "the saved password", |visual| !value_of(visual, &inputs.password).is_empty());
        }
        let writes = keys.writes();
        click_debug_button(visual, "connection-save");
        settle(visual);
        assert!(visual.debug_bounds("connection-save").is_none(), "{name}: the dialog closed");
        let stored = engine_storage::connection::get_connection(&record.id).unwrap().unwrap();
        assert_eq!((stored.uri.as_str(), stored.save_password), (record.uri.as_str(), record.save_password), "{name}");
        assert_eq!(keys.writes(), writes, "{name}: the secret was not written again");
        assert_eq!(keys.password_of(&record.id).as_deref(), secret, "{name}");
    }
}

#[gpui::test]
fn a_kafka_or_nats_connection_whose_password_cannot_be_read_can_still_be_renamed(cx: &mut TestAppContext) {
    let (app, visual) = broker_app(cx, std::sync::Arc::new(UnreadableKeys));
    for (name, form, _) in broker_logins().into_iter().filter(|(_, _, secret)| secret.is_some()) {
        let record = add_broker(&app, visual, &UnreadableKeys, form);
        open_broker_dialog(&app, visual, &record.id);
        wait_until(visual, "the note", |visual| {
            settle(visual);
            visual.debug_bounds("connection-config-saved-password-error").is_some()
        });
        tls_type(visual, "connection-config-name", &format!("Renamed {name}"));
        click_debug_button(visual, "connection-save");
        settle(visual);
        assert!(visual.debug_bounds("connection-save").is_none(), "{name}: the dialog closed");
        let stored = engine_storage::connection::get_connection(&record.id).unwrap().unwrap();
        assert_eq!((stored.name.as_str(), stored.save_password, stored.uri.as_str()), (format!("Renamed {name}").as_str(), true, record.uri.as_str()), "{name}");
    }
}

#[gpui::test]
fn a_kafka_or_nats_secret_that_is_not_saved_is_asked_for_when_it_connects(cx: &mut TestAppContext) {
    let keys = std::sync::Arc::new(TestKeys::default());
    let (app, visual) = broker_app(cx, keys.clone());
    for (name, mut form, secret) in broker_logins() {
        form.save_password = false;
        let record = add_broker(&app, visual, keys.as_ref(), form);
        let id = SavedConnection::from_record(&record).id.to_string();
        app.update(visual, |this, cx| {
            this.tunnel_ui.opened_dialogs.clear();
            this.ensure_connected(id, None, cx);
        });
        settle(visual);
        let asked = app.read_with(visual, |this, _| this.tunnel_ui.opened_dialogs.contains(&"db-password"));
        assert_eq!(asked, secret.is_some(), "{name}");
        if let Some(secret) = secret {
            // Typed into the prompt, it is what connects, with no user name added for a token or a seed.
            let kind = record.db_type.clone();
            tls_type(visual, "password-prompt-input", secret);
            click_debug_button(visual, "password-prompt-ok");
            settle(visual);
            let saved = SavedConnection::from_record(&record);
            let typed = app.read_with(visual, |this, _| this.connection_ui.session_passwords.get(&saved.id.to_string())).expect("kept for this run");
            let uri = engine_connect::records::runtime_uri(&saved.uri, typed.expose()).unwrap();
            let mut read = ConnectionFormState { kind: saved.kind, uri: uri.clone(), ..Default::default() };
            read.parse_uri_fields();
            assert_eq!(read.password, secret, "{name} ({kind})");
            if matches!(read.nats_auth, crate::connection_form::NatsAuth::Token | crate::connection_form::NatsAuth::NKey) && saved.kind == ConnectionKind::Nats {
                assert_eq!(read.username, "", "{name}");
                assert!(uri.contains("auth=token") || uri.contains("auth=nkey"), "{name}");
            }
        }
        // Whatever opened after (the one for the missing driver) is closed before the next.
        visual.simulate_keystrokes("escape");
        settle(visual);
    }
}

#[gpui::test]
fn a_nats_user_without_a_password_is_saved_and_edited_as_a_password_login(cx: &mut TestAppContext) {
    let keys = std::sync::Arc::new(TestKeys::default());
    let (app, visual) = broker_app(cx, keys.clone());
    let (_, mut form, _) = broker_logins().into_iter().find(|(name, ..)| *name == "NATS password").unwrap();
    form.password.clear();
    let record = add_broker(&app, visual, keys.as_ref(), form);
    assert!(record.uri.contains("auth=password") && !record.save_password, "{}", record.uri);
    open_broker_dialog(&app, visual, &record.id);
    tls_type(visual, "connection-config-name", "Renamed NATS");
    click_debug_button(visual, "connection-save");
    settle(visual);
    assert!(visual.debug_bounds("connection-save").is_none(), "the dialog closed");
    let stored = engine_storage::connection::get_connection(&record.id).unwrap().unwrap();
    assert_eq!((stored.name.as_str(), stored.uri.as_str(), stored.save_password), ("Renamed NATS", record.uri.as_str(), false));
    assert_eq!(keys.writes(), 0);
}

/// DynamoDB temporary keys of a connection that saves nothing: after a relaunch both the secret key and the session token are
/// asked for, one after the other, and neither offers to be saved.
#[gpui::test]
fn a_dynamodb_connection_with_temporary_keys_asks_for_the_secret_key_and_then_the_session_token(cx: &mut TestAppContext) {
    let mut rig = PasswordRig::new(cx, Some(SERVER_PASSWORD));
    let id = uuid::Uuid::new_v4();
    let mut form = ConnectionFormState {
        id: Some(id),
        name: format!("Table {id}"),
        kind: ConnectionKind::Dynamodb,
        uri: "dynamodb://ASIAEXAMPLE@eu-west-1?session_token=".into(),
        use_uri: true,
        save_password: false,
        ..Default::default()
    };
    form.parse_uri_fields();
    let saved = SavedConnection::from_record(&form.to_record(1.0, None).unwrap());
    rig.app.update(rig.visual, |this, cx| {
        this.saved_connections.push(saved);
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    rig.key = id.to_string();
    rig.connect();
    for typed in ["the-secret-key", "the-session-token"] {
        rig.wait_dialog("password-prompt-input");
        assert!(!rig.rendered("password-prompt-save-box"));
        rig.visual.simulate_input(typed);
        rig.visual.simulate_keystrokes("enter");
        settle(rig.visual);
    }
    let (dialogs, secret, token) = rig.app.read_with(rig.visual, |this, _| {
        let session = &this.connection_ui.session_passwords;
        let secret = session.get(&rig.key).map(|secret| secret.expose().to_owned());
        let token = session.get(&engine_connect::session_passwords::token_key(&rig.key)).map(|secret| secret.expose().to_owned());
        (this.tunnel_ui.opened_dialogs.clone(), secret, token)
    });
    assert_eq!(dialogs.iter().filter(|name| matches!(**name, "db-password" | "session-token")).collect::<Vec<_>>(), [&"db-password", &"session-token"]);
    assert_eq!((secret.as_deref(), token.as_deref()), (Some("the-secret-key"), Some("the-session-token")));
}

/// A DynamoDB endpoint that says one session token has expired and takes any other (no signature is checked).
fn expiring_endpoint(expired: &'static str) -> String {
    use std::io::{BufRead as _, Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut stream = stream;
                let (mut length, mut refused, mut line) = (0, false, String::new());
                while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap_or(0);
                        }
                        refused |= name.eq_ignore_ascii_case("x-amz-security-token") && value.trim() == expired;
                    }
                    line.clear();
                }
                let _ = reader.read_exact(&mut vec![0; length]);
                let (status, body) = match refused {
                    true => ("403 Forbidden", r#"{"__type":"com.amazonaws.dynamodb.v20120810#ExpiredTokenException","message":"The security token included in the request has expired"}"#),
                    false => ("200 OK", r#"{"TableNames":[]}"#),
                };
                let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/x-amz-json-1.0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            });
        }
    });
    format!("http%3A%2F%2F127.0.0.1%3A{port}")
}

impl PasswordRig<'_> {
    /// Installs the real DynamoDB driver beside the Redis one.
    fn install_dynamodb(&mut self) {
        let dylib = built_driver("dbengine-dynamodb", "");
        let store = engine_driver_host::InstalledDriverStore::new(&self.store_dir);
        store
            .save(engine_driver_host::InstalledDriverRecord {
                id: "dynamodb".into(),
                version: "0.0.0-test".into(),
                sha256: driver_sha256(&dylib),
                path: dylib,
                team_id: "TEST".into(),
                installed_at: "2026-10-11T00:00:00Z".into(),
                app_abi_version: 2,
                uri_schemes: vec!["dynamodb".into()],
                license: "MIT".into(),
                source_repo: String::new(),
                disabled: false,
                ..Default::default()
            })
            .unwrap();
        self.app.update(self.visual, |this, _| this.driver_ui.installed = drivers::DriverManagerUi::installed_ids(&store));
    }

    /// A saved DynamoDB connection with temporary keys to `endpoint`; `saved`: its secrets in the credential store.
    fn add_temporary_keys(&mut self, endpoint: &str, save_password: bool, saved: &[(crate::credentials::SecretKind, &str)]) {
        let id = uuid::Uuid::new_v4();
        let mut form = ConnectionFormState {
            id: Some(id),
            name: format!("Table {id}"),
            kind: ConnectionKind::Dynamodb,
            uri: format!("dynamodb://ASIAEXAMPLE@eu-west-1?endpoint={endpoint}&session_token="),
            use_uri: true,
            save_password,
            ..Default::default()
        };
        form.parse_uri_fields();
        // A record says its password is saved only when one was typed for it, as in the dialog.
        if save_password {
            form.password = "typed-when-saved".into();
        }
        let record = form.to_record(1.0, None).unwrap();
        assert_eq!(record.save_password, save_password);
        engine_storage::connection::upsert_connection(&record).unwrap();
        for (kind, secret) in saved {
            crate::credentials::CredentialStore::write(&*self.keys, *kind, &record.id, secret).unwrap();
        }
        let connection = SavedConnection::from_record(&record);
        self.app.update(self.visual, |this, cx| {
            this.saved_connections.push(connection);
            this.navigator.set_connections(this.saved_connections.clone());
            this.sync_sidebar_connections(cx);
        });
        self.key = id.to_string();
    }

    /// Answers one prompt after the other, and says no other follows.
    fn answer(&mut self, typed: &[&str]) {
        for text in typed {
            self.wait_dialog("password-prompt-input");
            assert!(!self.rendered("password-prompt-save-box"), "temporary keys are not saved from a prompt");
            self.visual.simulate_input(text);
            self.visual.simulate_keystrokes("enter");
            settle(self.visual);
        }
    }
}

/// A session token DynamoDB says has expired (or the key it does not know) is an authentication failure: the next connect asks
/// for the secret key and the token again, whether the connection saves them or not, and "Enter Password" asks for both too.
#[gpui::test]
fn a_refused_dynamodb_session_token_is_asked_again_with_the_secret_key(cx: &mut TestAppContext) {
    use crate::credentials::SecretKind::{Database, SessionToken};
    let endpoint = expiring_endpoint("old-token");
    let mut rig = PasswordRig::new(cx, None);
    rig.install_dynamodb();
    let asked = |rig: &PasswordRig<'_>| rig.app.read_with(rig.visual, |this, _| this.tunnel_ui.opened_dialogs.iter().filter(|name| matches!(**name, "db-password" | "session-token")).copied().collect::<Vec<_>>());
    let both = ["db-password", "session-token"];

    // Nothing saved: both are typed, the old token is refused, and both are asked for again.
    rig.add_temporary_keys(&endpoint, false, &[]);
    rig.connect();
    rig.answer(&["secret", "old-token"]);
    let failed = rig.wait_failed();
    assert!(failed.contains("ExpiredTokenException"), "{failed}");
    assert!(!rig.remembered());
    rig.connect();
    rig.answer(&["secret", "new-token"]);
    rig.wait_connected();
    assert_eq!(asked(&rig), [both, both].concat());

    // Both saved: they are used without a prompt; refused, both are asked for and the typed ones win.
    let before = asked(&rig).len();
    rig.add_temporary_keys(&endpoint, true, &[(Database, "secret"), (SessionToken, "old-token")]);
    rig.connect();
    rig.wait_failed();
    assert_eq!(asked(&rig).len(), before);
    rig.connect();
    rig.answer(&["secret", "new-token"]);
    rig.wait_connected();
    assert_eq!(&asked(&rig)[before..], both);

    // The secret key saved and no token stored: the token is asked for.
    let before = asked(&rig).len();
    rig.add_temporary_keys(&endpoint, true, &[(Database, "secret")]);
    rig.connect();
    rig.answer(&["new-token"]);
    rig.wait_connected();
    assert_eq!(&asked(&rig)[before..], ["session-token"]);

    // "Enter Password" asks for both, although a token of this run is known.
    let before = asked(&rig).len();
    rig.add_temporary_keys(&endpoint, false, &[]);
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, _| this.connection_ui.session_passwords.set(&engine_connect::session_passwords::token_key(&key), "stale"));
    rig.app.update(rig.visual, |this, cx| this.enter_password(&key, cx));
    rig.answer(&["secret", "new-token"]);
    rig.wait_connected();
    assert_eq!(&asked(&rig)[before..], both);
}

/// A secret typed only to Test a DynamoDB connection does not stay for the run, where it would win over the saved one: not
/// after a Test that fails or succeeds, not after Cancel. Saving the dialog keeps it, as for any password that is not saved.
#[gpui::test]
fn a_dynamodb_secret_typed_for_test_alone_does_not_stay_for_the_run(cx: &mut TestAppContext) {
    use crate::credentials::SecretKind::{Database, SessionToken};
    let endpoint = expiring_endpoint("old-token");
    let mut rig = PasswordRig::new(cx, None);
    rig.install_dynamodb();
    for (saves, token, succeeds) in [(true, "new-token", true), (true, "old-token", false), (false, "new-token", true), (false, "old-token", false)] {
        let secrets: &[(crate::credentials::SecretKind, &str)] = if saves { &[(Database, "secret"), (SessionToken, "new-token")] } else { &[] };
        rig.add_temporary_keys(&endpoint, saves, secrets);
        let key = rig.key.clone();
        rig.app.update_in(rig.visual, |this, window, cx| {
            let saved = this.saved_connections.iter().find(|saved| saved.matches_id(&key)).cloned().unwrap();
            this.open_connection_dialog(Some(saved), window, cx);
        });
        settle(rig.visual);
        if saves {
            let row = rig.visual.debug_bounds("connection-config-save-password").unwrap();
            rig.visual.simulate_click(gpui::point(row.left() + gpui::px(crate::connection_dialog::LABEL_WIDTH + 12.0 + 8.0), row.center().y), Default::default());
            settle(rig.visual);
        }
        let inputs = rig.app.read_with(rig.visual, |this, _| this.connection_ui.last_inputs.clone().unwrap());
        assert!(!inputs.save_password.get(), "the box is unticked");
        tls_type(rig.visual, "connection-config-password", "typed-for-the-test");
        tls_type(rig.visual, "connection-config-dynamodb-session-token", token);
        rig.click("test-connection");
        let status = inputs.test_status.clone();
        wait_until(rig.visual, "the test to report", |_| matches!(*status.borrow(), crate::connection_dialog::TestStatus::Success { .. } | crate::connection_dialog::TestStatus::Failure(_)));
        assert_eq!(matches!(*status.borrow(), crate::connection_dialog::TestStatus::Success { .. }), succeeds, "{:?}", status.borrow());
        assert!(!rig.remembered(), "after a Test ({saves}, {token})");
        rig.visual.simulate_keystrokes("escape");
        settle(rig.visual);
        assert!(!rig.remembered(), "after Cancel ({saves}, {token})");
    }
    // Saved with the box unticked, the typed secret is this run's.
    let key = rig.key.clone();
    rig.app.update_in(rig.visual, |this, window, cx| {
        let saved = this.saved_connections.iter().find(|saved| saved.matches_id(&key)).cloned().unwrap();
        this.open_connection_dialog(Some(saved), window, cx);
    });
    settle(rig.visual);
    tls_type(rig.visual, "connection-config-password", "typed-and-saved");
    rig.click("connection-save");
    assert!(rig.remembered());
}
