// The master password in the app: Settings > Security turns it on, changes it and turns it off; a
// locked vault makes the first connect ask for it; "Lock now" and the idle lock drop the key while
// open connections stay open. The store is the REAL encrypted store and key home over a temporary
// directory, with an in-memory OS store and cheap key-derivation parameters: nothing here reaches
// the Keychain, `~/Library/Application Support` or any real data directory.

use engine_connect::credentials::fake::SyncMemoryStore;
use engine_connect::credentials::VaultStatus;

const MASTER: &str = "correct horse battery";

/// The store of a test: files in a temp dir, the OS store in memory.
struct VaultKit {
    _dir: tempfile::TempDir,
    os: std::sync::Arc<SyncMemoryStore>,
    store: std::sync::Arc<engine_connect::secret_store::EncryptedStore>,
}

impl VaultKit {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let os = std::sync::Arc::new(SyncMemoryStore::default());
        let homes = engine_connect::key_home::KeyHomeStore::new(std::sync::Arc::clone(&os), Some(dir.path().to_owned()), false)
            .with_vault_params(engine_connect::vault::KdfParams::FOR_TESTS);
        let store = std::sync::Arc::new(engine_connect::secret_store::EncryptedStore::new(
            Box::new(std::sync::Arc::new(homes)),
            Some(dir.path().join(engine_storage::app_db::FILE_NAME)),
        ));
        Self { _dir: dir, os, store }
    }

    fn status(&self) -> VaultStatus {
        use crate::credentials::CredentialStore as _;
        self.store.vault_status()
    }

    fn for_app(&self) -> std::sync::Arc<dyn crate::credentials::CredentialStore + Send + Sync> {
        self.store.clone()
    }

    fn vault_file(&self) -> std::path::PathBuf {
        self._dir.path().join(engine_connect::key_home::VAULT_FILE)
    }
}

/// A click on the left edge of a row, where a check box is.
fn vault_click_left(visual: &mut gpui::VisualTestContext, selector: &'static str) {
    settle(visual);
    let bounds = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is rendered"));
    visual.simulate_click(gpui::point(bounds.left() + gpui::px(8.0), bounds.center().y), Default::default());
    settle(visual);
}

fn vault_rendered(visual: &mut gpui::VisualTestContext, selector: &'static str) -> bool {
    settle(visual);
    visual.debug_bounds(selector).is_some()
}

fn vault_wait(visual: &mut gpui::VisualTestContext, label: &'static str, mut ready: impl FnMut(&mut gpui::VisualTestContext) -> bool) {
    wait_until(visual, label, |visual| {
        settle(visual);
        ready(visual)
    });
}

/// The Settings tab on its Security page, over `kit`'s store.
fn vault_settings<'a>(cx: &'a mut TestAppContext, kit: &VaultKit) -> (gpui::Entity<AppRoot>, &'a mut gpui::VisualTestContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    let store = kit.for_app();
    app.update(visual, |this, _| this.connection_ui.credentials = store);
    open_settings_page(&app, visual);
    settings_nav(visual, "security");
    assert!(vault_rendered(visual, "settings-master-password"));
    (app, visual)
}

#[gpui::test]
fn the_settings_page_turns_the_master_password_on_changes_it_and_turns_it_off(cx: &mut TestAppContext) {
    use crate::credentials::{CredentialError, CredentialStore as _, SecretKind};
    let kit = VaultKit::new();
    kit.store.write(SecretKind::Database, "c1", "db-secret").unwrap();
    let (_app, visual) = vault_settings(cx, &kit);

    // Off by default: no lock buttons, the check box is the way in.
    assert_eq!(kit.status(), VaultStatus::Off);
    assert!(!vault_rendered(visual, "vault-lock-now") && vault_rendered(visual, "vault-toggle"));

    // Turning it on asks twice. Too short and different are refused with the modal kept open.
    vault_click_left(visual, "vault-toggle");
    assert!(vault_rendered(visual, "vault-new") && vault_rendered(visual, "vault-confirm"));
    assert!(!vault_rendered(visual, "vault-current"), "nothing to be asked about a password that does not exist yet");
    tls_type(visual, "vault-new", "short");
    assert!(vault_rendered(visual, "vault-strength"), "the hint follows what is typed");
    tls_type(visual, "vault-confirm", "short");
    click(visual, "vault-ok".into());
    assert!(vault_rendered(visual, "vault-error"), "eight characters at least");
    assert_eq!(kit.status(), VaultStatus::Off);
    tls_type(visual, "vault-new", MASTER);
    tls_type(visual, "vault-confirm", "another long one");
    click(visual, "vault-ok".into());
    assert!(vault_rendered(visual, "vault-error"), "the two have to match");
    assert_eq!(kit.status(), VaultStatus::Off);
    assert!(!kit.vault_file().exists());

    // Both typed: the vault is made (off the UI thread), the modal closes and the page shows it.
    tls_type(visual, "vault-confirm", MASTER);
    click(visual, "vault-ok".into());
    // (Between the vault file and the key kept in memory the status is Locked for a moment.)
    vault_wait(visual, "the vault", |_| kit.status() == VaultStatus::Unlocked);
    assert!(!vault_rendered(visual, "vault-new"), "the modal closed");
    assert!(vault_rendered(visual, "vault-lock-now") && vault_rendered(visual, "vault-auto-lock"));
    assert!(kit.vault_file().is_file());
    assert!(!kit.os.items().keys().any(|(kind, _)| *kind == SecretKind::MasterKey), "the OS keeps no key");
    assert_eq!(kit.store.load(SecretKind::Database, "c1").unwrap().as_deref(), Some("db-secret"));

    // Lock now: the key leaves memory.
    click(visual, "vault-lock-now".into());
    assert_eq!(kit.status(), VaultStatus::Locked);
    assert_eq!(kit.store.load(SecretKind::Database, "c1"), Err(CredentialError::Locked));

    // Unlock: a wrong password keeps the modal and the lock; Enter with the right one opens it.
    click(visual, "vault-unlock".into());
    tls_type(visual, "vault-current", "not the password");
    click(visual, "vault-ok".into());
    vault_wait(visual, "the refusal", |visual| vault_rendered(visual, "vault-error"));
    assert_eq!(kit.status(), VaultStatus::Locked);
    tls_type(visual, "vault-current", MASTER);
    visual.simulate_keystrokes("enter");
    vault_wait(visual, "the unlock", |_| kit.status() == VaultStatus::Unlocked);
    assert!(!vault_rendered(visual, "vault-current"));

    // Change: old, new, new again.
    click(visual, "vault-change".into());
    tls_type(visual, "vault-current", "wrong old password");
    tls_type(visual, "vault-new", "another long one");
    tls_type(visual, "vault-confirm", "another long one");
    click(visual, "vault-ok".into());
    vault_wait(visual, "the refusal", |visual| vault_rendered(visual, "vault-error"));
    tls_type(visual, "vault-current", MASTER);
    click(visual, "vault-ok".into());
    vault_wait(visual, "the change", |visual| !vault_rendered(visual, "vault-current"));
    click(visual, "vault-lock-now".into());
    assert_eq!(kit.store.vault_unlock(MASTER), Err(CredentialError::WrongPassword));
    kit.store.vault_unlock("another long one").unwrap();

    // Turn off: the check box asks for the password and puts the key back in the OS store.
    vault_click_left(visual, "vault-toggle");
    assert!(vault_rendered(visual, "vault-current") && !vault_rendered(visual, "vault-new"));
    tls_type(visual, "vault-current", "not the password");
    click(visual, "vault-ok".into());
    vault_wait(visual, "the refusal", |visual| vault_rendered(visual, "vault-error"));
    assert_eq!(kit.status(), VaultStatus::Unlocked, "a wrong password turns nothing off");
    tls_type(visual, "vault-current", "another long one");
    click(visual, "vault-ok".into());
    vault_wait(visual, "the turn-off", |_| kit.status() == VaultStatus::Off);
    assert!(!kit.vault_file().exists());
    assert!(kit.os.items().keys().any(|(kind, _)| *kind == SecretKind::MasterKey));
    assert_eq!(kit.store.load(SecretKind::Database, "c1").unwrap().as_deref(), Some("db-secret"));
    assert!(!vault_rendered(visual, "vault-lock-now"));
}

#[gpui::test]
fn forgetting_the_password_warns_then_removes_the_vault_and_the_saved_passwords(cx: &mut TestAppContext) {
    use crate::credentials::{CredentialStore as _, SecretKind};
    let kit = VaultKit::new();
    kit.store.write(SecretKind::Database, "c1", "db-secret").unwrap();
    kit.store.vault_enable(MASTER).unwrap();
    kit.store.vault_lock();
    let (app, visual) = vault_settings(cx, &kit);
    assert!(vault_rendered(visual, "vault-forgot-settings"));
    click(visual, "vault-forgot-settings".into());
    app.read_with(visual, |this, _| assert!(this.tunnel_ui.opened_dialogs.contains(&"vault-forgot")));
    // Escape declines: nothing is touched.
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert_eq!(kit.status(), VaultStatus::Locked);
    assert!(kit.vault_file().exists());
    // Confirm: the vault and the secrets go, the master password is off.
    click(visual, "vault-forgot-settings".into());
    visual.simulate_keystrokes("enter");
    vault_wait(visual, "the reset", |_| kit.status() == VaultStatus::Off);
    assert!(!kit.vault_file().exists());
    assert_eq!(kit.store.load(SecretKind::Database, "c1").unwrap(), None);
    assert!(!vault_rendered(visual, "vault-lock-now"));
}

#[test]
fn the_warning_of_a_forgotten_password_says_what_goes_and_what_stays_in_both_languages() {
    let en = |key: &str, locale: &str| rust_i18n::t!(key, locale = locale).into_owned();
    let body = en("vault.forgot_body", "en");
    for needle in ["deletes the vault", "saved password", "cannot be recovered", "history", "cannot be undone"] {
        assert!(body.contains(needle), "{needle:?} in {body:?}");
    }
    for key in [
        "vault.heading", "vault.use", "vault.intro_off", "vault.state_off", "vault.state_locked", "vault.state_unlocked",
        "vault.lock_now", "vault.unlock", "vault.change", "vault.forgot", "vault.auto_lock", "vault.auto_lock_never",
        "vault.agents_note", "vault.older_note", "vault.unlock_title", "vault.enable_title", "vault.change_title",
        "vault.disable_title", "vault.unlock_body", "vault.enable_body", "vault.change_body", "vault.password",
        "vault.current", "vault.new", "vault.confirm", "vault.strength_weak", "vault.strength_fair", "vault.strength_strong",
        "vault.ok_unlock", "vault.ok_enable", "vault.ok_change", "vault.ok_disable", "vault.cancel", "vault.working",
        "vault.enter_password", "vault.too_short", "vault.mismatch", "vault.wrong_password", "vault.enabled_notice",
        "vault.changed_notice", "vault.locked_notice", "vault.locked_idle_notice", "vault.locked_connect",
        "vault.forgot_title", "vault.forgot_body", "vault.forgot_ok", "command_palette.lock_now.title",
        "command_palette.lock_now.detail", "command_palette.unlock_now.title", "command_palette.unlock_now.detail",
    ] {
        for locale in ["en", "vi"] {
            let text = en(key, locale);
            assert!(!text.is_empty() && text != key && !text.starts_with("vault.") && !text.starts_with("command_palette."), "{key} {locale}: {text}");
        }
    }
    let after = rust_i18n::t!("vault.auto_lock_after", count = 15, locale = "en").into_owned();
    assert!(after.contains("15") && !after.contains("%{"), "{after}");
    for locale in ["en", "vi"] {
        let text = rust_i18n::t!("vault.disabled_notice", store = "keyring", locale = locale).into_owned();
        assert!(text.contains("keyring") && !text.contains("%{"), "{text}");
    }
    // The words of the product: lowercase, never the old spelling.
    for key in ["vault.intro_off", "vault.locked_notice", "vault.agents_note"] {
        assert!(en(key, "en").contains("tablex") && !en(key, "en").contains("TableX"), "{key}");
    }
}

#[gpui::test]
fn the_palette_offers_lock_only_when_unlocked_and_unlock_only_when_locked_and_lock_now_runs(cx: &mut TestAppContext) {
    use crate::credentials::CredentialStore as _;
    cx.dispatcher.allow_parking();
    let kit = VaultKit::new();
    let (app, visual) = palette_app(cx);
    let store = kit.for_app();
    app.update(visual, |this, _| this.connection_ui.credentials = store);
    let titles = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| app.update(visual, |this, _| this.palette_action_titles());
    let has = |titles: &[String], title: &str| titles.iter().any(|candidate| candidate == title);

    let off = titles(&app, visual);
    assert!(!has(&off, "Lock tablex") && !has(&off, "Unlock tablex"), "nothing to lock without a master password");
    kit.store.vault_enable(MASTER).unwrap();
    let unlocked = titles(&app, visual);
    assert!(has(&unlocked, "Lock tablex") && !has(&unlocked, "Unlock tablex"));

    // Through the palette itself.
    palette_open(visual);
    palette_type(visual, "lock tablex");
    visual.simulate_keystrokes("enter");
    palette_settle(visual);
    assert_eq!(kit.status(), VaultStatus::Locked);
    let locked = titles(&app, visual);
    assert!(has(&locked, "Unlock tablex") && !has(&locked, "Lock tablex"));
}

#[gpui::test]
fn the_idle_lock_follows_an_injected_clock_and_the_timer_needs_no_polling(cx: &mut TestAppContext) {
    use crate::credentials::CredentialStore as _;
    cx.dispatcher.allow_parking();
    let kit = VaultKit::new();
    kit.store.vault_enable(MASTER).unwrap();
    let (app, visual) = vault_settings(cx, &kit);
    // The clock the test holds: real time plus an offset it moves.
    let base = std::time::Instant::now();
    let offset = std::rc::Rc::new(std::cell::Cell::new(std::time::Duration::ZERO));
    let clock_offset = offset.clone();
    app.update(visual, |this, cx| {
        this.connection_ui.vault.clock = std::rc::Rc::new(move || base + clock_offset.get());
        let mut next = (**this.settings()).clone();
        next.security.auto_lock_minutes = 5;
        this.apply_settings(next, None, cx);
        this.schedule_auto_lock(cx);
    });
    settle(visual);
    assert_eq!(kit.status(), VaultStatus::Unlocked);
    // Four minutes: not yet.
    offset.set(std::time::Duration::from_secs(4 * 60));
    visual.executor().advance_clock(std::time::Duration::from_secs(4 * 60));
    settle(visual);
    assert_eq!(kit.status(), VaultStatus::Unlocked, "four idle minutes of five");
    // Six: the timer wakes, finds the key idle for longer than the limit and drops it.
    offset.set(std::time::Duration::from_secs(6 * 60));
    visual.executor().advance_clock(std::time::Duration::from_secs(2 * 60));
    settle(visual);
    assert_eq!(kit.status(), VaultStatus::Locked, "locked after the idle time");
    app.read_with(visual, |this, _| assert_eq!(this.settings().security.auto_lock_minutes, 5));
    assert!(kit.store.vault_idle_remaining(base, std::time::Duration::from_secs(60)).is_none(), "nothing left to time");
}

#[gpui::test]
fn the_idle_lock_select_opens_picks_a_value_updates_the_setting_and_keeps_it_on_reopening(cx: &mut TestAppContext) {
    use crate::credentials::CredentialStore as _;
    let kit = VaultKit::new();
    kit.store.vault_enable(MASTER).unwrap();
    let (app, visual) = vault_settings(cx, &kit);
    let minutes = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| this.settings().security.auto_lock_minutes)
    };
    let shown = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, cx| {
            let select = this.connection_ui.vault.select_for_tests().expect("the select exists");
            select.read(cx).selected_value().map(|value| value.to_string())
        })
    };
    assert_eq!(minutes(&app, visual), 0);
    assert_eq!(shown(&app, visual).as_deref(), Some("Never"));

    // Open it and click the second row.
    click(visual, "vault-auto-lock".into());
    click_select_option(visual, "vault-auto-lock", 22.0, 1);
    assert_eq!(minutes(&app, visual), 5, "the setting follows the pick");
    assert_eq!(shown(&app, visual).as_deref(), Some("After 5 minutes without using a saved password"));

    // Another page and back: the row still shows the saved value.
    settings_nav(visual, "appearance");
    settings_nav(visual, "security");
    assert!(vault_rendered(visual, "vault-auto-lock"));
    assert_eq!(shown(&app, visual).as_deref(), Some("After 5 minutes without using a saved password"));
    assert_eq!(app.read_with(visual, |this, _| this.settings().security.auto_lock_minutes), 5);
}

#[test]
fn the_idle_lock_setting_defaults_to_never_and_old_settings_files_still_load() {
    let defaults = crate::settings::Settings::default();
    assert_eq!(defaults.security.auto_lock_minutes, 0);
    assert_eq!(defaults.security.auto_lock(), None);
    let old: crate::settings::Settings = serde_json::from_str(r#"{"appearance": {"theme": "dark"}}"#).unwrap();
    assert_eq!(old.security.auto_lock_minutes, 0);
    let set: crate::settings::Settings = serde_json::from_str(r#"{"security": {"auto_lock_minutes": 15}}"#).unwrap();
    assert_eq!(set.security.auto_lock(), Some(std::time::Duration::from_secs(900)));
    assert!(crate::settings::SecuritySettings::AUTO_LOCK_CHOICES.contains(&0));
}

/// A Redis connection that saves its password, whose password is in `kit`'s store, behind the
/// master password and locked.
fn vaulted_connection(rig: &mut PasswordRig<'_>, kit: &VaultKit) -> String {
    use crate::credentials::{CredentialStore as _, SecretKind};
    let id = uuid::Uuid::new_v4();
    let mut form = ConnectionFormState {
        id: Some(id),
        name: format!("Vaulted {id}"),
        kind: ConnectionKind::Redis,
        uri: format!("redis://alice@127.0.0.1:{}", rig.redis.addr.port()),
        use_uri: true,
        save_password: true,
        ..Default::default()
    };
    form.parse_uri_fields();
    let mut record = form.to_record_saving(1.0, None, true).unwrap();
    record.save_password = true;
    assert!(!record.uri.contains(SERVER_PASSWORD), "no password in the record");
    engine_storage::connection::upsert_connection(&record).unwrap();
    kit.store.write(SecretKind::Database, &record.id, SERVER_PASSWORD).unwrap();
    let saved = SavedConnection::from_record(&record);
    let store = kit.for_app();
    rig.app.update(rig.visual, |this, cx| {
        this.connection_ui.credentials = store;
        this.saved_connections.push(saved);
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    kit.store.vault_enable(MASTER).unwrap();
    kit.store.vault_lock();
    rig.key = id.to_string();
    rig.key.clone()
}

#[gpui::test]
fn a_locked_connect_asks_for_the_master_password_cancel_leaves_it_locked_and_unlock_connects(cx: &mut TestAppContext) {
    use crate::credentials::{CredentialError, CredentialStore as _, SecretKind};
    let kit = VaultKit::new();
    let mut rig = PasswordRig::new(cx, Some(SERVER_PASSWORD));
    vaulted_connection(&mut rig, &kit);
    assert_eq!(kit.status(), VaultStatus::Locked);

    // Connecting asks first; nothing is sent to the server before the answer.
    rig.connect();
    assert_eq!(rig.status(), ConnectionStatus::Connecting);
    rig.wait_dialog("vault-current");
    rig.app.read_with(rig.visual, |this, _| assert!(this.tunnel_ui.opened_dialogs.contains(&"vault-unlock")));
    assert!(rig.last_auth().is_none());

    // Cancel: the vault stays locked, the connection stays disconnected, nobody is asked for the
    // database password instead.
    rig.click("vault-cancel");
    assert!(!rig.rendered("vault-current"));
    assert_eq!(kit.status(), VaultStatus::Locked);
    assert_ne!(rig.status(), ConnectionStatus::Connecting, "the attempt was dropped");
    assert!(rig.last_auth().is_none());
    assert_eq!(rig.prompts(), 0, "the password prompt of a connection that saves none is not the answer");

    // Again, and now the right password: the connect goes on and the server gets the saved password.
    rig.connect();
    rig.wait_dialog("vault-current");
    tls_type(rig.visual, "vault-current", "wrong password");
    rig.click("vault-ok");
    vault_wait(rig.visual, "the refusal", |visual| vault_rendered(visual, "vault-error"));
    assert_eq!(kit.status(), VaultStatus::Locked);
    assert!(rig.last_auth().is_none());
    tls_type(rig.visual, "vault-current", MASTER);
    rig.visual.simulate_keystrokes("enter");
    rig.wait_connected();
    assert_eq!(kit.status(), VaultStatus::Unlocked);
    assert_eq!(rig.last_auth().as_deref(), Some(SERVER_PASSWORD), "the saved password came out of the vault");
    assert!(!rig.log_text().contains(SERVER_PASSWORD) && !rig.log_text().contains(MASTER));

    // Lock now: the session stays open, the vault does not answer any more.
    rig.app.update_in(rig.visual, |this, window, cx| this.lock_vault_now(window, cx));
    settle(rig.visual);
    assert_eq!(kit.status(), VaultStatus::Locked);
    assert_eq!(rig.status(), ConnectionStatus::Connected, "open connections stay open");
    assert_eq!(kit.store.load(SecretKind::Database, &rig.key.to_uppercase()), Err(CredentialError::Locked));
}
