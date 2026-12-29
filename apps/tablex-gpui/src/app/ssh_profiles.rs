//! SSH profiles in the app: the Settings page (list, add, edit, duplicate, delete, test), the editor
//! dialog (the Tunnel tab of the connection dialog with the remote host hidden), "Save as profile…"
//! of a connection's own tunnel, and the toast that offers to reconnect the open connections whose
//! route changed. The rows and what a route means are in `engine_storage::ssh_profiles` and
//! `engine_connect::tunnel::profile`; the secrets sit in the credential store under
//! `sshprofile:<id>` (see `engine_connect::credentials::profile_account`).

use super::tunnel_ui::{open_decision, Decision, RootCallback};
use super::*;
use crate::connection_dialog::{profile_editor_tab, SshTabInputs, TestStatus};
use crate::ssh_tunnel::{self, ConnectFailure, SshSecretInput, SshSecrets, SshSettings};
use engine_connect::credentials::{profile_account, CredentialStore};
use engine_connect::records::RuntimeUri;
use engine_connect::tunnel::profile::{self, SshProfile};
use gpui::SharedString;
use gpui_component::dialog::DialogFooter;
use gpui_component::notification::{Notification, NotificationType};
use gpui_component::ActiveTheme as _;
use std::cell::RefCell;
use std::rc::Rc;

/// Marks the reconnect toast, so a second one replaces the first.
struct ReconnectNotice;

/// Runs after an editor saved a profile.
pub(super) type SavedCallback = Rc<dyn Fn(&SshProfile, &mut Window, &mut gpui::App)>;

/// The profile `id` as the list shows it: a row whose settings cannot be read is still there (with the default route), so it
/// can be deleted ([`profile::get`] refuses it).
fn row_of(db: &std::path::Path, id: &str) -> Option<SshProfile> {
    profile::list(db).ok()?.into_iter().find(|profile| profile.id == id)
}

/// A profile with how many connections use it.
pub(super) struct ProfileRow {
    pub(super) profile: SshProfile,
    pub(super) used_by: usize,
}

/// The SSH Profiles page of Settings.
#[derive(Default)]
pub(super) struct SshProfilesUi {
    pub(super) rows: Vec<ProfileRow>,
    /// The result of each row's Test button.
    pub(super) tests: HashMap<String, Rc<RefCell<TestStatus>>>,
    /// Why the list could not be read.
    pub(super) error: Option<String>,
    /// What was last said in a toast (tests read it).
    #[cfg(test)]
    pub(super) toasts: Vec<String>,
}

/// What the editor dialog is opened for.
pub(super) struct EditorRequest {
    /// The profile being edited (`Some`) or the template of a new one.
    pub(super) profile: SshProfile,
    /// The profile is in the table already.
    pub(super) existing: bool,
    /// Runs after a save, with the saved profile (the connection dialog refreshes its tab).
    pub(super) on_saved: Option<SavedCallback>,
}

fn db_path() -> std::path::PathBuf {
    engine_storage::app_db::default_path()
}

fn user_at_host(settings: &SshSettings) -> String {
    let host = settings.host.trim();
    let port = settings.port.trim();
    let host = if port.is_empty() || port == "22" { host.to_owned() } else { format!("{host}:{port}") };
    if settings.user.trim().is_empty() {
        host
    } else {
        format!("{}@{host}", settings.user.trim())
    }
}

fn new_profile(name: &str, route: &SshSettings) -> SshProfile {
    SshProfile::new(uuid::Uuid::new_v4().to_string(), name.to_owned(), route, current_time())
}

impl AppRoot {
    // --- the list ------------------------------------------------------------------------------

    /// Reads the profiles and how many connections use each (when the page opens, and after a change).
    pub(super) fn reload_ssh_profiles(&mut self) {
        let db = db_path();
        let ui = &mut self.settings_ui.ssh_profiles;
        match (profile::list(&db), profile::link_counts(&db)) {
            (Ok(profiles), Ok(counts)) => {
                ui.rows = profiles
                    .into_iter()
                    .map(|profile| {
                        let used_by = counts.get(&profile.id).copied().unwrap_or(0);
                        ProfileRow { profile, used_by }
                    })
                    .collect();
                ui.error = None;
            }
            (Err(error), _) | (_, Err(error)) => ui.error = Some(error),
        }
    }

    pub(super) fn render_ssh_profiles_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let ui = &self.settings_ui.ssh_profiles;
        let mut page = div()
            .debug_selector(|| "settings-ssh-profiles".into())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(t!("ssh_profiles.description")),
            )
            .child(
                div().flex().py(px(4.0)).child(
                    Button::new("ssh-profile-add")
                        .debug_selector(|| "ssh-profile-add".into())
                        .label(t!("ssh_profiles.add"))
                        .compact()
                        .primary()
                        .on_click(cx.listener(|this, _, window, cx| this.add_ssh_profile(window, cx))),
                ),
            );
        if let Some(error) = &ui.error {
            page = page.child(
                div().px(px(12.0)).text_size(px(12.0)).text_color(theme::danger()).child(
                    t!("ssh_profiles.failed", error = error.clone()).into_owned(),
                ),
            );
        }
        if ui.rows.is_empty() && ui.error.is_none() {
            page = page.child(
                div()
                    .debug_selector(|| "ssh-profiles-empty".into())
                    .py(px(8.0))
                    .text_size(px(13.0))
                    .text_color(theme::text_muted())
                    .child(t!("ssh_profiles.empty")),
            );
        }
        let mut card = Vec::new();
        super::settings_view::push_card(&mut card, ui.rows.iter().map(|row| self.render_ssh_profile_row(row, cx)).collect());
        page.child(div().flex().flex_col().children(card)).into_any_element()
    }

    fn render_ssh_profile_row(&self, row: &ProfileRow, cx: &mut Context<Self>) -> AnyElement {
        let profile = &row.profile;
        let id = profile.id.clone();
        let mut facts = vec![user_at_host(&profile.settings)];
        match profile.settings.jumps.len() {
            0 => {}
            1 => facts.push(t!("ssh_profiles.jumps_one").into_owned()),
            count => facts.push(t!("ssh_profiles.jumps_other", count = count).into_owned()),
        }
        facts.push(match row.used_by {
            0 => t!("ssh_profiles.used_by_none").into_owned(),
            1 => t!("ssh_profiles.used_by_one").into_owned(),
            count => t!("ssh_profiles.used_by_other", count = count).into_owned(),
        });
        let status = self.settings_ui.ssh_profiles.tests.get(&id).map(|status| status.borrow().clone());
        let testing = status == Some(TestStatus::Running);
        let (status_text, status_color) = match &status {
            None | Some(TestStatus::Idle) => (String::new(), theme::text_muted()),
            Some(TestStatus::Running) => (t!("tunnel_dialog.testing_tunnel").into_owned(), theme::text_muted()),
            Some(TestStatus::Success { millis }) => {
                (t!("tunnel_dialog.tunnel_works", millis = millis).into_owned(), theme::success())
            }
            Some(TestStatus::Failure(message)) => (message.clone(), theme::danger()),
        };
        let button = |name: &'static str, label: std::borrow::Cow<'static, str>| {
            let selector = format!("ssh-profile-{name}-{id}");
            Button::new(SharedString::from(selector.clone()))
                .debug_selector(move || selector.clone())
                .label(label)
                .compact()
                .outline()
        };
        let (edit_id, copy_id, delete_id, test_id) = (id.clone(), id.clone(), id.clone(), id.clone());
        div()
            .debug_selector({
                let selector = format!("ssh-profile-row-{id}");
                move || selector.clone()
            })
            .flex()
            .flex_col()
            .gap(px(4.0))
            .px(px(12.0))
            .py(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().text_size(px(13.0)).text_color(theme::text()).child(profile.name.clone()))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme::text_muted())
                                    .child(facts.join(" \u{00b7} ")),
                            ),
                    )
                    .child(button("edit", t!("ssh_profiles.edit")).on_click(cx.listener(move |this, _, window, cx| {
                        this.edit_ssh_profile(&edit_id, window, cx)
                    })))
                    .child(button("duplicate", t!("ssh_profiles.duplicate")).on_click(cx.listener(
                        move |this, _, window, cx| this.duplicate_ssh_profile(&copy_id, window, cx),
                    )))
                    .child(
                        button("test", if testing { t!("ssh_profiles.testing") } else { t!("ssh_profiles.test") })
                            .disabled(testing)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.test_saved_ssh_profile(&test_id, window, cx)
                            })),
                    )
                    .child(button("delete", t!("ssh_profiles.delete")).on_click(cx.listener(
                        move |this, _, window, cx| this.delete_ssh_profile(&delete_id, window, cx),
                    ))),
            )
            .when(!status_text.is_empty(), |card| {
                card.child(
                    div()
                        .debug_selector({
                            let selector = format!("ssh-profile-test-status-{id}");
                            move || selector.clone()
                        })
                        .text_size(px(12.0))
                        .text_color(status_color)
                        .child(status_text.clone()),
                )
            })
            .into_any_element()
    }

    // --- add, edit, duplicate ----------------------------------------------------------------------

    fn add_ssh_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let route = SshSettings { enabled: true, ..SshSettings::default() };
        let profile = new_profile("", &route);
        self.open_ssh_profile_editor(EditorRequest { profile, existing: false, on_saved: None }, window, cx);
    }

    pub(super) fn edit_ssh_profile(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_ssh_profile_then(id, None, window, cx);
    }

    /// Opens the editor of profile `id`; `on_saved` runs after a save.
    pub(super) fn edit_ssh_profile_then(
        &mut self,
        id: &str,
        on_saved: Option<SavedCallback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match profile::get(&db_path(), id) {
            Ok(Some(profile)) => {
                self.open_ssh_profile_editor(EditorRequest { profile, existing: true, on_saved }, window, cx)
            }
            Ok(None) => self.settings_ui.ssh_profiles.error = Some(t!("tunnel_dialog.profile_missing", name = id).into_owned()),
            Err(error) => self.settings_ui.ssh_profiles.error = Some(error),
        }
        cx.notify();
    }

    fn duplicate_ssh_profile(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(Some(source)) = profile::get(&db_path(), id) else {
            return;
        };
        let name = t!("ssh_profiles.copy_suffix", name = source.name.clone()).into_owned();
        let copy = new_profile(&name, &source.settings);
        // The copy starts with the saved secrets of its source, so it connects without asking.
        if engine_connect::key_home::passwords_saved() {
            if let Err(error) = profile::copy_secrets(
                self.connection_ui.credentials.as_ref(),
                &source.settings,
                &profile_account(&source.id),
                &profile_account(&copy.id),
            ) {
                window.push_notification(t!("ssh_profiles.duplicate_secrets_failed", error = error.to_string()).into_owned(), cx);
            }
        }
        self.open_ssh_profile_editor(EditorRequest { profile: copy, existing: false, on_saved: None }, window, cx);
    }

    /// The editor: the name and the Tunnel tab of the connection dialog without the remote host.
    pub(super) fn open_ssh_profile_editor(
        &mut self,
        request: EditorRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let EditorRequest { profile, existing, on_saved } = request;
        let tab = profile_editor_tab(window, cx, &profile.settings);
        let name = cx.new(|cx| InputState::new(window, cx).default_value(profile.name.clone()));
        let error: Rc<RefCell<Option<String>>> = Rc::default();
        let account = profile_account(&profile.id);
        let root = cx.entity().downgrade();
        // The editor's Test: the route as typed, with what was typed for its secrets.
        {
            let (root, account) = (root.clone(), account.clone());
            tab.set_tab_test_handler(Rc::new(move |tab, window, cx| {
                let settings = tab.read(cx);
                let secrets = tab.read_secrets(cx).secrets(&settings);
                let (status, account, window_handle) =
                    (tab.test_status.clone(), account.clone(), window.window_handle());
                let _ = root.update(cx, |this, cx| {
                    this.start_profile_test(settings, secrets, account, window_handle, status, cx)
                });
            }));
        }
        let title = if existing { t!("tunnel_dialog.profile_edit_title") } else { t!("tunnel_dialog.profile_new_title") };
        let title = title.into_owned();
        let secrets_stored = existing;
        window.open_dialog(cx, move |dialog, _window, _cx| {
            let (tab, name, error_now) = (tab.clone(), name.clone(), error.borrow().clone());
            let body = div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w(px(110.0))
                                .flex_shrink_0()
                                .text_size(px(13.0))
                                .text_color(theme::text())
                                .child(t!("tunnel_dialog.profile_name")),
                        )
                        .child(
                            div()
                                .debug_selector(|| "ssh-profile-name".into())
                                .flex_1()
                                .child(Input::new(&name).appearance(true)),
                        ),
                )
                .child(
                    div()
                        .id("ssh-profile-editor-body")
                        .max_h(px(520.0))
                        .overflow_y_scroll()
                        .child(tab.render(secrets_stored)),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme::text_muted())
                        .child(t!("tunnel_dialog.profile_test_note")),
                )
                .when_some(error_now, |body, message| {
                    body.child(
                        div()
                            .debug_selector(|| "ssh-profile-error".into())
                            .text_size(px(12.0))
                            .text_color(theme::danger())
                            .child(message),
                    )
                });
            let save = {
                let (tab, name, error, root, on_saved, profile) =
                    (tab.clone(), name.clone(), error.clone(), root.clone(), on_saved.clone(), profile.clone());
                move |window: &mut Window, cx: &mut gpui::App| -> bool {
                    let text = name.read(cx).value().trim().to_owned();
                    if text.is_empty() {
                        *error.borrow_mut() = Some(t!("tunnel_dialog.profile_name_required").into_owned());
                        window.refresh();
                        return false;
                    }
                    let route = tab.read(cx);
                    if let Err(problem) = route.validate() {
                        *error.borrow_mut() = Some(problem.to_string());
                        window.refresh();
                        return false;
                    }
                    let typed = tab.read_secrets(cx);
                    let saved = root
                        .update(cx, |this, cx| this.save_ssh_profile(&profile, existing, &text, route, &typed, cx))
                        .unwrap_or_else(|_| Err("the app is closing".into()));
                    match saved {
                        Ok(saved) => {
                            tab.clear_secrets(window, cx);
                            if let Some(on_saved) = &on_saved {
                                on_saved(&saved, window, cx);
                            }
                            true
                        }
                        Err(message) => {
                            *error.borrow_mut() = Some(message);
                            window.refresh();
                            false
                        }
                    }
                }
            };
            let footer = DialogFooter::new()
                .child(
                    Button::new("ssh-profile-cancel")
                        .debug_selector(|| "ssh-profile-cancel".into())
                        .label(t!("ssh_profiles.cancel"))
                        .on_click({
                            let tab = tab.clone();
                            move |_, window, cx| {
                                tab.clear_secrets(window, cx);
                                window.close_dialog(cx);
                            }
                        }),
                )
                .child(
                    Button::new("ssh-profile-save")
                        .debug_selector(|| "ssh-profile-save".into())
                        .label(t!("tunnel_dialog.profile_save"))
                        .primary()
                        .on_click({
                            let save = save.clone();
                            move |_, window, cx| {
                                if save(window, cx) {
                                    window.close_dialog(cx);
                                }
                            }
                        }),
                );
            dialog
                .w(px(700.0))
                .title(title.clone())
                .overlay_closable(false)
                // Enter in a field is not a decision: Save is the button.
                .on_ok(|_, _, _| false)
                .on_cancel({
                    let tab = tab.clone();
                    move |_, window, cx| {
                        tab.clear_secrets(window, cx);
                        true
                    }
                })
                .child(body)
                .footer(footer)
        });
        cx.notify();
    }

    /// Writes the profile (and, in the same transaction, the snapshot in every connection that uses
    /// it), then its secrets. A route that moved to another server starts without the old secrets.
    fn save_ssh_profile(
        &mut self,
        base: &SshProfile,
        existing: bool,
        name: &str,
        route: SshSettings,
        typed: &SshSecretInput,
        cx: &mut Context<Self>,
    ) -> Result<SshProfile, String> {
        let db = db_path();
        // The select and an import find a profile by its name.
        if profile::list(&db)?.iter().any(|other| other.id != base.id && other.name.trim().eq_ignore_ascii_case(name.trim())) {
            return Err(t!("tunnel_dialog.profile_name_taken").into_owned());
        }
        let mut saved = SshProfile::new(base.id.clone(), name.trim().to_owned(), &route, base.created_at);
        saved.updated_at = current_time();
        let old = if existing { profile::get(&db, &base.id)?.map(|old| old.settings) } else { None };
        let refreshed = profile::save(&db, &saved)?;
        let store = Arc::clone(&self.connection_ui.credentials);
        let account = saved.account();
        let secrets = if engine_connect::key_home::passwords_saved() {
            ssh_tunnel::persist_secrets(&store, &account, old.as_ref(), &saved.settings, typed)
        } else if let Some(old) = &old {
            ssh_tunnel::clear_moved_secrets(&store, &account, old, &saved.settings)
        } else {
            Ok(())
        };
        secrets.map_err(|error| format!("Could not save SSH secrets: {error}"))?;
        // What was typed stays in memory for this run, whether or not it is saved.
        let typed = typed.secrets(&saved.settings);
        if !typed.is_empty() {
            self.tunnel_ui.profile_secrets.insert(saved.id.clone(), typed);
        }
        self.reload_ssh_profiles();
        self.profile_changed(&refreshed, cx);
        cx.notify();
        Ok(saved)
    }

    /// Connections whose route a profile edit changed: the open ones keep their tunnel, and a toast
    /// offers to reconnect them.
    fn profile_changed(&mut self, refreshed: &[String], cx: &mut Context<Self>) {
        let open: Vec<String> = refreshed
            .iter()
            .filter_map(|id| {
                self.tunnel_ui.live.keys().find(|live| live.eq_ignore_ascii_case(id)).cloned()
            })
            .collect();
        if open.is_empty() {
            return;
        }
        let count = open.len();
        let message = SharedString::from(t!("ssh_profiles.reconnect_message").into_owned());
        let label = if count == 1 {
            t!("ssh_profiles.reconnect_one").into_owned()
        } else {
            t!("ssh_profiles.reconnect_other", count = count).into_owned()
        };
        #[cfg(test)]
        self.settings_ui.ssh_profiles.toasts.push(label.clone());
        let root = cx.entity().downgrade();
        self.with_ui_window(cx, move |window, cx| {
            let notice = Notification::new()
                .id::<ReconnectNotice>()
                .with_type(NotificationType::Info)
                .title(t!("ssh_profiles.reconnect_title").into_owned())
                .autohide(false)
                .content(move |_, _, cx| {
                    let (root, open, label) = (root.clone(), open.clone(), label.clone());
                    gpui_component::v_flex()
                        .child(div().text_sm().text_color(cx.theme().muted_foreground).child(message.clone()))
                        .child(
                            gpui_component::h_flex().gap_2().mt_2().child(
                                Button::new("ssh-profile-reconnect")
                                    .debug_selector(|| "ssh-profile-reconnect".into())
                                    .label(label)
                                    .small()
                                    .on_click(move |_, window, cx| {
                                        window.remove_notification::<ReconnectNotice>(cx);
                                        let _ = root.update(cx, |this, cx| {
                                            for connection in &open {
                                                this.reconnect_connection(connection, cx);
                                            }
                                        });
                                    }),
                            ),
                        )
                        .into_any_element()
                });
            window.push_notification(notice, cx);
        });
    }

    // --- delete --------------------------------------------------------------------------------

    pub(super) fn delete_ssh_profile(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let db = db_path();
        let Some(found) = row_of(&db, id) else {
            return;
        };
        let linked = profile::linked_to(&db, id).unwrap_or_default();
        let text = if linked.is_empty() {
            t!("ssh_profiles.delete_unused", name = found.name.clone()).into_owned()
        } else {
            let names = linked.iter().map(|connection| connection.name.clone()).collect::<Vec<_>>().join(", ");
            t!("ssh_profiles.delete_used", name = found.name.clone(), names = names).into_owned()
        };
        let root = cx.entity().downgrade();
        let id = id.to_owned();
        open_decision(
            window,
            cx,
            Decision {
                title: t!("ssh_profiles.delete_title").into_owned(),
                width: 520.0,
                body: Rc::new(move || {
                    div()
                        .debug_selector(|| "ssh-profile-delete-text".into())
                        .text_size(px(13.0))
                        .text_color(theme::text())
                        .child(text.clone())
                        .into_any_element()
                }),
                ok: Some((
                    if linked.is_empty() {
                        tstatic!("ssh_profiles.delete_confirm")
                    } else {
                        tstatic!("ssh_profiles.detach_and_delete")
                    },
                    "ssh-profile-delete-confirm",
                )),
                cancel: (tstatic!("ssh_profiles.cancel"), "ssh-profile-delete-cancel"),
                on_ok: Rc::new(move |_, cx| {
                    let _ = root.update(cx, |this, cx| this.perform_delete_ssh_profile(&id, cx));
                }),
                on_cancel: Rc::new(|_, _| {}),
                enter_accepts: false,
                on_done: Rc::new(|_, _| {}),
                focus: None,
            },
        );
    }

    /// Copies the route (and its saved secrets) into each connection that uses the profile, then
    /// deletes the profile and its secrets.
    fn perform_delete_ssh_profile(&mut self, id: &str, cx: &mut Context<Self>) {
        let db = db_path();
        let Some(found) = row_of(&db, id) else {
            return;
        };
        let store = Arc::clone(&self.connection_ui.credentials);
        let account = profile_account(id);
        let linked = profile::linked_to(&db, id).unwrap_or_default();
        if engine_connect::key_home::passwords_saved() {
            // The secrets go to the connections before the profile's are wiped: a copy that fails (a locked vault, a
            // denied keychain) stops the delete, or the connections would lose them without a word.
            for connection in &linked {
                if let Err(error) = profile::copy_secrets(store.as_ref(), &found.settings, &account, &connection.id) {
                    self.settings_ui.ssh_profiles.error = Some(
                        t!("ssh_profiles.delete_secrets_failed", name = found.name.clone(), connection = connection.name.clone(), error = error.to_string()).into_owned(),
                    );
                    return cx.notify();
                }
            }
        }
        match profile::delete(&db, id) {
            Ok(_) => {
                let _ = store.delete_all(&account);
                self.tunnel_ui.profile_secrets.remove(id);
                self.settings_ui.ssh_profiles.tests.remove(id);
                self.refresh_saved_connections(cx);
            }
            Err(error) => self.settings_ui.ssh_profiles.error = Some(error),
        }
        self.reload_ssh_profiles();
        cx.notify();
    }

    // --- test ---------------------------------------------------------------------------------

    fn test_saved_ssh_profile(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(Some(found)) = profile::get(&db_path(), id) else {
            return;
        };
        let status = Rc::clone(self.settings_ui.ssh_profiles.tests.entry(id.to_owned()).or_default());
        let secrets = self.tunnel_ui.profile_secrets.get(id).cloned().unwrap_or_default();
        self.start_profile_test(found.settings, secrets, profile_account(id), window.window_handle(), status, cx);
    }

    /// Opens the route of a profile and asks its last SSH server to reach itself: a profile has no
    /// database to probe. Runs off the UI thread; an unknown host key asks, then tests again.
    #[allow(clippy::result_large_err)] // the closure's `Err` is engine-connect's `ConnectFailure`; boxing its variants touches every consumer
    pub(super) fn start_profile_test(
        &mut self,
        settings: SshSettings,
        secrets: SshSecrets,
        account: String,
        window: gpui::AnyWindowHandle,
        status: Rc<RefCell<TestStatus>>,
        cx: &mut Context<Self>,
    ) {
        let refresh = move |cx: &mut gpui::App| {
            let _ = window.update(cx, |_, window, _| window.refresh());
        };
        if *status.borrow() == TestStatus::Running {
            return;
        }
        if let Err(problem) = settings.validate() {
            *status.borrow_mut() = TestStatus::Failure(problem.to_string());
            refresh(cx);
            cx.notify();
            return;
        }
        *status.borrow_mut() = TestStatus::Running;
        refresh(cx);
        cx.notify();
        let started = std::time::Instant::now();
        let port = settings.port_number().unwrap_or(22);
        let uri = RuntimeUri::new(format!("postgresql://127.0.0.1:{port}/postgres"));
        let (connector, prompts) = (self.connector(), self.tunnel_prompts());
        let (run_settings, run_secrets, accounts) = (settings.clone(), secrets.clone(), vec![account.clone()]);
        let task = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                connector.test_tunnel(
                    engine_connect::records::ConnectionKind::Postgres,
                    &uri,
                    run_settings,
                    run_secrets,
                    accounts,
                    &prompts,
                )
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(_) => {
                        *status.borrow_mut() =
                            TestStatus::Success { millis: started.elapsed().as_millis() as u64 };
                    }
                    Err(ConnectFailure::HostKeyUnknown(request)) => {
                        let again: RootCallback = {
                            let (settings, secrets, account, status) =
                                (settings.clone(), secrets.clone(), account.clone(), status.clone());
                            Rc::new(move |this, cx| {
                                this.start_profile_test(
                                    settings.clone(),
                                    secrets.clone(),
                                    account.clone(),
                                    window,
                                    status.clone(),
                                    cx,
                                )
                            })
                        };
                        this.ask_to_trust_for_test(request, window, status.clone(), again, cx);
                    }
                    Err(failure) => {
                        *status.borrow_mut() =
                            TestStatus::Failure(crate::sessions::redact_secrets(&failure.message()));
                        this.log_tunnel_test_failure(&failure);
                    }
                }
                cx.notify();
            });
            cx.update(|cx| refresh(cx));
        })
        .detach();
    }

    // --- from a connection's own tunnel ----------------------------------------------------------

    /// "Save as profile…": asks for a name, makes a profile of the route typed in the tab (with the
    /// secrets typed or saved for the connection), and links the tab to it. The connection itself
    /// only changes when the dialog is saved.
    pub(super) fn open_save_as_profile(
        &mut self,
        tab: SshTabInputs,
        connection: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let route = tab.read(cx);
        let default_name = user_at_host(&route);
        let name = cx.new(|cx| InputState::new(window, cx).default_value(default_name.clone()));
        let root = cx.entity().downgrade();
        let (body_name, input) = (name.clone(), name.clone());
        open_decision(
            window,
            cx,
            Decision {
                title: t!("tunnel_dialog.profile_save_as_title").into_owned(),
                width: 460.0,
                body: Rc::new(move || {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme::text_muted())
                                .child(t!("tunnel_dialog.profile_save_as_hint")),
                        )
                        .child(div().debug_selector(|| "ssh-profile-save-as-name".into()).child(Input::new(&body_name)))
                        .into_any_element()
                }),
                ok: Some((tstatic!("tunnel_dialog.profile_save"), "ssh-profile-save-as-ok")),
                cancel: (tstatic!("tunnel_dialog.profile_cancel"), "ssh-profile-save-as-cancel"),
                on_ok: Rc::new(move |window, cx| {
                    let typed_name = input.read(cx).value().trim().to_owned();
                    let name = if typed_name.is_empty() { default_name.clone() } else { typed_name };
                    let (route, typed) = (tab.read(cx), tab.read_secrets(cx));
                    let made = root
                        .update(cx, |this, cx| this.create_ssh_profile_from(&name, route, &typed, connection.as_deref(), cx))
                        .unwrap_or_else(|_| Err("the app is closing".into()));
                    match made {
                        Ok(made) => {
                            tab.reload_profiles(window, cx);
                            tab.link_profile(&made, window, cx);
                            tab.clear_secrets(window, cx);
                        }
                        Err(message) => {
                            window.push_notification(t!("tunnel_dialog.profile_save_failed", error = message).into_owned(), cx)
                        }
                    }
                }),
                on_cancel: Rc::new(|_, _| {}),
                enter_accepts: true,
                on_done: Rc::new(|_, _| {}),
                focus: Some(name),
            },
        );
    }

    fn create_ssh_profile_from(
        &mut self,
        name: &str,
        route: SshSettings,
        typed: &SshSecretInput,
        connection: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<SshProfile, String> {
        let made = new_profile(name.trim(), &route);
        if profile::list(&db_path())?.iter().any(|other| other.name.trim().eq_ignore_ascii_case(&made.name)) {
            return Err(t!("tunnel_dialog.profile_name_taken").into_owned());
        }
        profile::save(&db_path(), &made)?;
        if engine_connect::key_home::passwords_saved() {
            let store = Arc::clone(&self.connection_ui.credentials);
            let account = made.account();
            ssh_tunnel::persist_secrets(&store, &account, None, &made.settings, typed)
                .map_err(|error| format!("Could not save SSH secrets: {error}"))?;
            // What the connection had saved for this route moves along (the connection keeps it too).
            if let Some(connection) = connection {
                profile::copy_secrets(store.as_ref(), &made.settings, connection, &account)
                    .map_err(|error| format!("Could not copy SSH secrets: {error}"))?;
            }
        }
        let typed = typed.secrets(&made.settings);
        if !typed.is_empty() {
            self.tunnel_ui.profile_secrets.insert(made.id.clone(), typed);
        }
        self.reload_ssh_profiles();
        cx.notify();
        Ok(made)
    }
}
