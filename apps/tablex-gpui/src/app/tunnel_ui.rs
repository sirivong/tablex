//! SSH tunnels in the app: the state of the live ones, the dialogs ("Trust this host?", the
//! changed-key error, the password and one-time-code prompts), the dialog's "Test tunnel"
//! button and the "tunnel is down" detection that feeds the existing reconnect banner.
//!
//! One tunnel per database session: the main session's lives in [`TunnelUi::live`] and is dropped
//! (after the driver session is disconnected) with it; the diagram's apply session opens and
//! drops its own. Credentials of an unsaved password or passphrase stay in [`TunnelUi::secrets`]
//! until the connection is disconnected, so the extra sessions and reconnects do not ask again.
//! Nothing here polls: a dead tunnel is noticed when a request on its connection fails.

use super::connection_ui::runtime_uri_for_form;
use super::*;
use crate::connection_form::NatsAuth;
use crate::connection_dialog::TestStatus;
use crate::error_log::{Report, Severity};
use crate::ssh_tunnel::{
    self, ChannelPrompts, ConnectFailure, HostKeyProblem, HostKeyRequest, KiPrompt, SecretHop,
    SecretNeed, SecretRequest, SshSecrets, SshSettings, TunnelAccess, TunnelOpener,
};
use engine_connect::connect::{accounts_of, Connector, HostKeyAnswer, OpenRequest, TunnelPrompts};
use engine_connect::credentials::CredentialStore;
use engine_connect::records::RuntimeUri;
use engine_connect::session_passwords::SessionPasswords;
use engine_net::{KeyboardInteractiveRequest, Secret};
use gpui::{Entity, SharedString};
use gpui_component::dialog::DialogFooter;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

/// The tunnel of a connection's main session and what opened it (what the connection's other
/// sessions, the diagram's apply session, open their own with).
pub(super) use engine_connect::connect::LiveTunnel;

/// A callback run with the window it was triggered in.
type WindowCallback = Rc<dyn Fn(&mut Window, &mut gpui::App)>;
/// A step run on the app root (starts a connection test again once a question is answered).
pub(super) type RootCallback = Rc<dyn Fn(&mut AppRoot, &mut Context<AppRoot>)>;

/// The app's answers to a connect's questions. The app asks with dialogs and parks the attempt,
/// so it answers "not now" to a host key and to a missing secret (the connect then fails with the
/// typed [`ConnectFailure`] the dialogs act on); only the bastion's keyboard-interactive questions
/// are asked while the connect waits, through the dialog channel.
pub(super) struct AppPrompts {
    sender: smol::channel::Sender<KiPrompt>,
}

impl TunnelPrompts for AppPrompts {
    fn trust_host(&self, _request: &HostKeyRequest) -> HostKeyAnswer {
        HostKeyAnswer::Refuse
    }

    fn secret(&self, _request: &SecretRequest) -> Option<Secret> {
        None
    }

    fn keyboard_interactive(
        &self,
        user: &str,
        request: &KeyboardInteractiveRequest,
    ) -> Option<Vec<Secret>> {
        use engine_net::Prompts as _;
        ChannelPrompts::new(self.sender.clone(), user.to_owned()).keyboard_interactive(request)
    }
}

pub(super) struct TunnelUi {
    pub(super) opener: Arc<dyn TunnelOpener>,
    /// `None` when the app data directory is unknown: tunnels then fail with a typed error.
    pub(super) known_hosts: Option<PathBuf>,
    prompts: smol::channel::Sender<KiPrompt>,
    /// Settings that win over the stored record (UI scenarios and unit tests have no storage).
    pub(super) settings_override: HashMap<String, SshSettings>,
    /// Secrets of the connections that are open, memory only.
    pub(super) secrets: HashMap<String, SshSecrets>,
    /// Secrets typed or asked for, by SSH profile (memory only): one prompt serves every connection
    /// that uses the profile.
    pub(super) profile_secrets: HashMap<String, SshSecrets>,
    pub(super) live: HashMap<String, LiveTunnel>,
    /// The agent's view of the saved connections (its own driver sessions and tunnels). No agent
    /// session exists in the app yet; the connection save / delete paths already revoke through it.
    pub(super) agent: Option<Arc<engine_connect::connect::AgentConnections>>,
    /// Drops every tunnel (and wipes the secrets) when the app quits.
    pub(super) _quit: Option<gpui::Subscription>,
    /// Which dialogs were opened, oldest first (tests).
    #[cfg(test)]
    pub(super) opened_dialogs: Vec<&'static str>,
}

impl TunnelUi {
    pub(super) fn new(scenario: bool) -> (Self, smol::channel::Receiver<KiPrompt>) {
        let (prompts, receiver) = smol::channel::unbounded();
        let opener: Arc<dyn TunnelOpener> = if scenario || cfg!(test) {
            #[cfg(any(test, feature = "ui-scenarios"))]
            {
                ssh_tunnel::fake::scenario(
                    std::env::var("TABLEX_SEED_TUNNEL")
                        .unwrap_or_default()
                        .as_str(),
                )
            }
            #[cfg(not(any(test, feature = "ui-scenarios")))]
            {
                Arc::new(ssh_tunnel::EngineOpener)
            }
        } else {
            Arc::new(ssh_tunnel::EngineOpener)
        };
        let known_hosts = if scenario || cfg!(test) {
            // Never the user's own app data.
            Some(std::env::temp_dir().join(format!("tablex-known_hosts-{}", uuid::Uuid::new_v4())))
        } else {
            crate::platform::ssh_known_hosts_path()
        };
        (
            Self {
                opener,
                known_hosts,
                prompts,
                settings_override: HashMap::new(),
                secrets: HashMap::new(),
                profile_secrets: HashMap::new(),
                live: HashMap::new(),
                agent: None,
                _quit: None,
                #[cfg(test)]
                opened_dialogs: Vec::new(),
            },
            receiver,
        )
    }

    /// Builds the agent's connections over the app's driver store, tunnel opener and prompts.
    pub(super) fn attach_agent(
        &mut self,
        store: Arc<engine_driver_host::InstalledDriverStore>,
        credentials: Arc<dyn CredentialStore + Send + Sync>,
        passwords: SessionPasswords,
    ) {
        let connector = Connector::new(store)
            .with_credentials(credentials)
            .with_session_passwords(passwords)
            .with_tunnels(Arc::clone(&self.opener), self.known_hosts.clone());
        let prompts = Arc::new(AppPrompts {
            sender: self.prompts.clone(),
        });
        self.agent = Some(Arc::new(engine_connect::connect::AgentConnections::new(
            connector, prompts,
        )));
    }

    /// Forgets a connection's tunnel and secrets. The tunnel is returned: drop it after the
    /// driver session is closed.
    pub(super) fn release(&mut self, connection: &str, keep_secrets: bool) -> Option<LiveTunnel> {
        if !keep_secrets {
            self.secrets.remove(connection);
        }
        self.live.remove(connection)
    }
}

/// Capture seed (`TABLEX_SEED_TUNNEL=…,connected`): every fixture connection behind a bastion.
#[cfg(feature = "ui-scenarios")]
impl AppRoot {
    pub(super) fn seed_connected_tunnels(&mut self) {
        let wants = std::env::var("TABLEX_SEED_TUNNEL")
            .is_ok_and(|seed| seed.split(',').any(|token| token == "connected"));
        if !wants {
            return;
        }
        let mut settings = SshSettings {
            enabled: true,
            host: "bastion.example.com".into(),
            user: "deploy".into(),
            ..SshSettings::default()
        };
        if std::env::var("TABLEX_SEED_TUNNEL").is_ok_and(|seed| seed.split(',').any(|token| token == "chain")) {
            use crate::ssh_tunnel::{JumpSettings, ProxySettings};
            settings.jumps = vec![
                JumpSettings { host: "gateway.example.com".into(), user: "ops".into(), ..JumpSettings::default() },
                JumpSettings { host: "jump.internal.example.com".into(), user: "hop".into(), ..JumpSettings::default() },
            ];
            settings.proxy = ProxySettings {
                enabled: true,
                host: "proxy.corp.example.com".into(),
                ..ProxySettings::default()
            };
        }
        // A file has no network layer: SQLite is never behind a bastion.
        let ids: Vec<String> = self
            .saved_connections
            .iter()
            .filter(|saved| !saved.kind.is_file_database())
            .map(|saved| saved.id.to_string())
            .collect();
        for id in ids {
            self.seed_tunnel(id, &settings);
        }
    }

}

/// Scenarios and tests: a connection behind a fake bastion.
#[cfg(any(test, feature = "ui-scenarios"))]
impl AppRoot {
    /// `connection` behind the fake bastion `settings` names.
    pub(super) fn seed_tunnel(&mut self, connection: String, settings: &SshSettings) {
        use crate::ssh_tunnel::SessionTunnel;
        let handle: Arc<dyn ssh_tunnel::TunnelHandle> = Arc::new(ssh_tunnel::fake::FakeTunnel {
            via: "deploy@bastion.example.com:22".into(),
            addrs: Vec::new(),
            alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            probe_error: None,
            drops: None,
            drop_delay_ms: None,
        });
        let tunnel = SessionTunnel {
            handle,
            targets: Vec::new(),
            interactive: false,
        };
        let access = self.connector().tunnel_access(
            settings.clone(),
            SshSecrets::default(),
            &self.tunnel_prompts(),
        );
        self.tunnel_ui
            .live
            .insert(connection, LiveTunnel { tunnel, access });
    }
}

/// Listens for the bastion's questions for the lifetime of the app, and closes every tunnel
/// when the app quits (their SSH connections end with them, not with the process table).
pub(super) fn listen_for_prompts(
    receiver: smol::channel::Receiver<KiPrompt>,
    cx: &mut Context<AppRoot>,
) -> gpui::Subscription {
    let quit = cx.on_app_quit(|this, _| {
        // Closing a tunnel can wait on the network: never on the UI thread.
        let live = std::mem::take(&mut this.tunnel_ui.live);
        this.tunnel_ui.secrets.clear();
        this.tunnel_ui.profile_secrets.clear();
        async move {
            // One worker closes every tunnel so the SSH goodbye usually goes out, and the quit
            // waits for it at most this long in total, however many tunnels there are.
            let (done, finished) = smol::channel::bounded::<()>(1);
            std::thread::spawn(move || {
                drop(live);
                let _ = done.send_blocking(());
            });
            smol::future::or(
                async {
                    let _ = finished.recv().await;
                },
                async {
                    smol::Timer::after(Duration::from_millis(500)).await;
                },
            )
            .await;
        }
    });
    cx.spawn(async move |this, cx| {
        while let Ok(prompt) = receiver.recv().await {
            if this
                .update(cx, |this, cx| this.show_keyboard_interactive(prompt, cx))
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
    quit
}

/// A modal with a decision: the primary button, an optional other one, and Escape = cancel.
pub(super) struct Decision {
    pub(super) title: String,
    pub(super) width: f32,
    pub(super) body: Rc<dyn Fn() -> AnyElement>,
    /// `(label, selector)`; `None` for an error that can only be closed.
    pub(super) ok: Option<(&'static str, &'static str)>,
    pub(super) cancel: (&'static str, &'static str),
    pub(super) on_ok: WindowCallback,
    pub(super) on_cancel: WindowCallback,
    /// What Enter does: submit like the primary button, or (for the trust question) decline.
    /// Escape always cancels.
    pub(super) enter_accepts: bool,
    /// Runs once the decision is made, whichever it was (empties the dialog's inputs).
    pub(super) on_done: WindowCallback,
    /// The input that has the focus when the dialog opens (the dialog shell, when `None`).
    pub(super) focus: Option<Entity<InputState>>,
}

pub(super) fn open_decision(window: &mut Window, cx: &mut gpui::App, decision: Decision) {
    let decided = Rc::new(Cell::new(false));
    let decision = Rc::new(decision);
    // `open_dialog` focuses the dialog shell: the input takes the focus on the first build only.
    let focus_pending = Cell::new(decision.focus.is_some());
    window.open_dialog(cx, move |dialog, window, cx| {
        if let Some(input) = decision.focus.as_ref().filter(|_| focus_pending.replace(false)) {
            input.focus_handle(cx).focus(window, cx);
        }
        let finish = {
            let (decided, decision) = (decided.clone(), decision.clone());
            Rc::new(
                move |accept: bool, window: &mut Window, cx: &mut gpui::App| {
                    if decided.replace(true) {
                        return;
                    }
                    if accept {
                        (decision.on_ok)(window, cx);
                    } else {
                        (decision.on_cancel)(window, cx);
                    }
                    (decision.on_done)(window, cx);
                },
            )
        };
        let mut footer = DialogFooter::new();
        let (cancel_label, cancel_selector) = decision.cancel;
        footer = footer.child({
            let finish = finish.clone();
            Button::new(cancel_selector)
                .debug_selector(move || cancel_selector.into())
                .label(cancel_label)
                .on_click(move |_, window, cx| {
                    finish(false, window, cx);
                    window.close_dialog(cx);
                })
        });
        if let Some((label, selector)) = decision.ok {
            footer = footer.child({
                let finish = finish.clone();
                Button::new(selector)
                    .debug_selector(move || selector.into())
                    .label(label)
                    .primary()
                    .on_click(move |_, window, cx| {
                        finish(true, window, cx);
                        window.close_dialog(cx);
                    })
            });
        }
        dialog
            .w(px(decision.width))
            .title(decision.title.clone())
            .overlay_closable(false)
            // Enter is gpui's default confirm, which would only close the dialog and strand the
            // parked attempt: it decides like one of the buttons instead.
            .on_ok({
                let finish = finish.clone();
                let accepts = decision.enter_accepts;
                move |_, window, cx| {
                    finish(accepts, window, cx);
                    true
                }
            })
            .on_cancel({
                let finish = finish.clone();
                move |_, window, cx| {
                    finish(false, window, cx);
                    true
                }
            })
            .child((decision.body)())
            .footer(footer)
    });
}

fn fact_row(label: std::borrow::Cow<'static, str>, value: String, selector: &'static str) -> AnyElement {
    // Key types and recorded locations come from the server and from files: shown as plain text.
    let value = ssh_tunnel::plain_text(&value, 160);
    div()
        .flex()
        .gap(px(10.0))
        .child(
            div()
                .w(px(96.0))
                .flex_shrink_0()
                .text_size(px(12.0))
                .text_color(theme::text_muted())
                .child(label),
        )
        .child(
            div()
                .debug_selector(move || selector.into())
                .flex_1()
                .min_w(px(0.0))
                .text_size(px(12.0))
                .text_color(theme::text())
                .font_family("Menlo")
                .child(value),
        )
        .into_any_element()
}

fn paragraph(text: impl Into<SharedString>) -> AnyElement {
    div()
        .text_size(px(12.0))
        .text_color(theme::text_muted())
        .child(text.into())
        .into_any_element()
}

fn clear_input(input: &Entity<InputState>, window: &mut Window, cx: &mut gpui::App) {
    input.update(cx, |state, cx| state.set_value("", window, cx));
}

/// Server-supplied text in a bordered box, so it reads as quoted.
fn quoted_box(text: String, selector: String) -> AnyElement {
    div()
        .debug_selector(move || selector.clone())
        .px(px(8.0))
        .py(px(5.0))
        .rounded(px(4.0))
        .border_1()
        .border_color(theme::border())
        .bg(theme::surface())
        .text_size(px(12.0))
        .text_color(theme::text_muted())
        .child(text)
        .into_any_element()
}

/// What the "Trust this host?" dialog says: for the SSH server (the bastion or a jump host) at
/// exactly the `host:port` of the key it was shown.
pub(super) struct TrustTexts {
    pub(super) intro: String,
    /// `(label, value, selector)`.
    pub(super) rows: Vec<(&'static str, String, &'static str)>,
    pub(super) outro: String,
}

pub(super) fn trust_texts(request: &HostKeyRequest, known_hosts: &str) -> TrustTexts {
    TrustTexts {
        intro: t!("app_dialogs.tablex_has_not_connected_to_this_ssh", p1 = host_port_always(&request.host, request.port)).into_owned(),
        rows: vec![
            (tstatic!("app_dialogs.host"), request.host.clone(), "ssh-trust-host"),
            (tstatic!("app_dialogs.port"), request.port.to_string(), "ssh-trust-port"),
            (tstatic!("app_dialogs.login"), request.user.clone(), "ssh-trust-user"),
            (tstatic!("app_dialogs.key_type"), request.algorithm.clone(), "ssh-trust-algorithm"),
            ("SHA-256", request.fingerprint.clone(), "ssh-trust-fingerprint"),
        ],
        outro: t!("app_dialogs.compare_the_fingerprint_with_the_one", known_hosts = known_hosts).into_owned(),
    }
}

/// The title is fixed app text and the first line always names the server and login; the
/// server's name, instructions and questions are quoted below it (capped, control characters
/// stripped, newlines collapsed).
pub(super) const KI_TITLE: &str = "SSH server asks";
const SERVER_TEXT_CAP: usize = 200;

pub(super) struct KiTexts {
    pub(super) title: &'static str,
    pub(super) host_line: String,
    /// The quoted name and instructions, when the server sent any.
    pub(super) server_text: Vec<String>,
    /// One quoted question per input.
    pub(super) prompts: Vec<String>,
}

pub(super) fn ki_texts(prompt: &KiPrompt) -> KiTexts {
    let quote = |text: &str| {
        format!(
            "\u{201c}{}\u{201d}",
            ssh_tunnel::plain_text(text, SERVER_TEXT_CAP)
        )
    };
    KiTexts {
        title: KI_TITLE,
        host_line: t!("app_dialogs.asks", p1 = ssh_tunnel::plain_text(&prompt.user, 64), p2 = host_port_always(&ssh_tunnel::plain_text(&prompt.host, 255), prompt.port)).into_owned(),
        server_text: [&prompt.name, &prompt.instructions]
            .into_iter()
            .filter(|text| !text.trim().is_empty())
            .map(|text| quote(text))
            .collect(),
        prompts: prompt
            .prompts
            .iter()
            .map(|item| quote(&item.text))
            .collect(),
    }
}

fn host_port_always(host: &str, port: u16) -> String {
    format!("{host}:{port}")
}

fn column(children: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .children(children)
        .into_any_element()
}

fn host_port(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    }
}

/// The status text of a route (see [`AppRoot::via_ssh`]). `via` is the tunnel's own name for itself
/// (`user@bastion:port` for SSH).
pub(super) fn route_label(
    settings: &SshSettings,
    via: &str,
    target: Option<&engine_net::Target>,
    shared: bool,
) -> String {
    if !settings.enabled {
        return t!("tunnel_route.via", route = settings.proxy.describe()).into_owned();
    }
    let mut label = t!("tunnel_route.via_ssh", host = ssh_label(via)).into_owned();
    match settings.jumps.len() {
        0 => {}
        1 => label.push_str(&format!(" {}", t!("tunnel_route.jump_one"))),
        count => label.push_str(&format!(" {}", t!("tunnel_route.jump_other", count = count))),
    }
    if settings.proxy.enabled {
        label.push_str(&format!(" {}", t!("tunnel_route.through", proxy = settings.proxy.describe())));
    }
    // The bastion reaches the database under another name or port than the URI says.
    if !settings.remote_host.is_empty() || !settings.remote_port.is_empty() {
        if let Some(target) = target {
            label.push_str(&format!(
                " {}",
                t!("tunnel_route.forwards", target = format!("{}:{}", target.host, target.port))
            ));
        }
    }
    if shared {
        label.push_str(&format!(" {}", t!("tunnel_route.shared")));
    }
    label
}

/// `user@host:22` -> `user@host`.
pub(super) fn ssh_label(via: &str) -> String {
    via.strip_suffix(":22").unwrap_or(via).to_owned()
}

/// The secret of a NATS connection that signs in with no user name: a token or an NKey seed. It is the connection's password, and the
/// prompt names it for what it is.
fn nats_secret(saved: &SavedConnection) -> Option<NatsAuth> {
    (saved.kind == ConnectionKind::Nats)
        .then(|| ConnectionFormState::from_saved(saved).nats_auth)
        .filter(|auth| matches!(auth, NatsAuth::Token | NatsAuth::NKey))
}

/// Whether `saved` signs in with DynamoDB temporary keys: a secret access key and a session token that expire together.
fn has_temporary_keys(saved: &SavedConnection) -> bool {
    saved.kind == ConnectionKind::Dynamodb && crate::connections::uri_has_session_token(&saved.uri)
}

/// What a prompt before a connect asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TypedSecret {
    /// The connection's password (a NATS token or seed, a DynamoDB secret access key).
    Password,
    /// The password of an Oracle connection's wallet.
    Wallet,
    /// The session token of DynamoDB temporary keys.
    SessionToken,
}

/// Whether the password has to be typed: [`SavedConnection::expects_password`], and a NATS token or seed that is not saved (there
/// is no user name in its URI to say there is one).
fn asks_for_password(saved: &SavedConnection) -> bool {
    saved.expects_password() || (!saved.save_password && nats_secret(saved).is_some())
}

impl AppRoot {
    /// Runs `f` with the window hosting this root (dialogs from a background completion).
    pub(super) fn with_ui_window(
        &self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Window, &mut gpui::App) + 'static,
    ) -> bool {
        let Some(window) = self.driver_runtime.window else {
            return false;
        };
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| f(window, cx));
        });
        true
    }

    // --- opening ------------------------------------------------------------------------------

    /// The connector of this app: the driver store, tunnel opener and `known_hosts` it started with.
    pub(super) fn connector(&self) -> Connector {
        Connector::new(Arc::clone(&self.driver_ui.store))
            .with_credentials(Arc::clone(&self.connection_ui.credentials))
            .with_session_passwords(self.connection_ui.session_passwords.clone())
            .with_tunnels(
                Arc::clone(&self.tunnel_ui.opener),
                self.tunnel_ui.known_hosts.clone(),
            )
    }

    /// A connection was edited or deleted (or its agent access may have changed): whatever an agent
    /// (the assistant) has open on it ends. The tool layer disconnects the session and cancels a
    /// statement that runs, then the agent connections drop the tunnel; both run off the UI thread
    /// (a cancel is a network round trip). The layer also notices an edit or a lowered level on
    /// its next call, through the connection's revision and effective access.
    pub(super) fn revoke_agent_access(&self, connection: &str) {
        self.assistant.revoke(connection);
    }

    /// The answers the app gives while a connect runs (see [`AppPrompts`]).
    pub(super) fn tunnel_prompts(&self) -> Arc<dyn TunnelPrompts> {
        Arc::new(AppPrompts {
            sender: self.tunnel_ui.prompts.clone(),
        })
    }

    /// The connect of `saved`: its record decides whether a tunnel is required (never an id lookup
    /// in the app's own list); typed secrets and the settings override of tests / scenarios ride
    /// along. The tunnel itself is resolved off the UI thread, inside the connector.
    pub(super) fn connect_request(
        &self,
        saved: SavedConnection,
        uri_override: Option<RuntimeUri>,
        connect_timeout_secs: u32,
    ) -> OpenRequest {
        let key = saved.id.to_string();
        let secrets = self.typed_secrets(&key);
        // A project's connection has its route in its file, not in the connection database.
        let stored = self.tunnel_ui.settings_override.get(&key).cloned().or_else(|| self.project_stored_ssh(&key));
        let zone = self.connection_policy.profile(&key).and_then(|profile| profile.overrides.session_time_zone());
        OpenRequest::saved(saved, uri_override, connect_timeout_secs, secrets)
            .with_stored_ssh(stored)
            .with_session_time_zone(zone)
    }

    /// The secrets kept in memory for connection `key`: what was typed or asked for it, and what was
    /// asked for the SSH profile it uses.
    pub(super) fn typed_secrets(&self, key: &str) -> SshSecrets {
        let own = self.tunnel_ui.secrets.get(key).cloned().unwrap_or_default();
        match self.linked_profile_of(key) {
            Some(profile) => own.or(self.tunnel_ui.profile_secrets.get(&profile).cloned().unwrap_or_default()),
            None => own,
        }
    }

    /// The SSH profile the saved connection `key` links to, if any (one row of the connection store).
    pub(super) fn linked_profile_of(&self, key: &str) -> Option<String> {
        if let Some(settings) = self.tunnel_ui.settings_override.get(key) {
            return settings.profile_id.clone();
        }
        accounts_of(key)
            .iter()
            .find_map(|id| engine_storage::connection::get_connection(id).ok().flatten())
            .and_then(|record| engine_storage::ssh_profiles::profile_id_of(&record.network_settings_json))
    }

    /// The tunnel tab of the dialog's form: what is typed wins over what is saved. `None`: the tab
    /// is off.
    pub(super) fn form_tunnel(
        &self,
        form: &ConnectionFormState,
        original: Option<&engine_storage::connection::SavedConnectionRecord>,
    ) -> Option<(SshSettings, SshSecrets, Vec<String>)> {
        let settings = form.ssh.clone().filter(SshSettings::routed)?;
        let connection = original
            .map(|record| record.id.clone())
            .or_else(|| form.id.map(|id| id.to_string()))
            .unwrap_or_default();
        // A secret saved for an old hop is not offered to a new one: when any hop of the route
        // moved, none of the saved secrets are used for this test.
        // Settings that cannot be read say nothing about whom a saved secret was entered for.
        let moved = original.is_some_and(|record| {
            SshSettings::parse(&record.network_settings_json)
                .map_or(true, |old| SshSettings::route_changed(&old, &settings))
        });
        let accounts = if connection.is_empty() || moved {
            Vec::new()
        } else {
            accounts_of(&connection)
        };
        let mut secrets = form.ssh_secrets.secrets(&settings);
        // A route from an SSH profile: what was asked for the profile this run counts too.
        if let Some(profile) = settings.profile_id.as_ref() {
            secrets = secrets.or(self.tunnel_ui.profile_secrets.get(profile).cloned().unwrap_or_default());
        }
        Some((settings, secrets, accounts))
    }

    /// The dialog's Test for `form`, with the URI it was typed or resolved to.
    pub(super) fn form_request(
        &self,
        form: &ConnectionFormState,
        original: Option<&engine_storage::connection::SavedConnectionRecord>,
        uri: RuntimeUri,
    ) -> OpenRequest {
        let (ssh, secrets, accounts) = match self.form_tunnel(form, original) {
            Some((settings, secrets, accounts)) => (Some(settings), secrets, accounts),
            None => (None, SshSecrets::default(), Vec::new()),
        };
        let zone = form.profile.as_ref().and_then(|profile| profile.overrides.session_time_zone());
        OpenRequest::form(form.kind, uri, ssh, secrets, accounts).with_session_time_zone(zone)
    }

    /// The access the connection's other sessions open their own tunnel with. A bastion that
    /// asked questions shares the main session's tunnel instead.
    pub(super) fn secondary_tunnel_access(&self, connection: &str) -> Option<TunnelAccess> {
        let live = self.tunnel_ui.live.get(connection)?;
        // The secrets this tunnel was opened with, for the settings it was opened with. Never the
        // ones in `TunnelUi::secrets`: after a Save on a connected connection those belong to the
        // new route (and are keyed by hop position), while this access still has the old one.
        let mut access = live.access.clone();
        access.shared = live.tunnel.interactive.then(|| live.tunnel.clone());
        Some(access)
    }

    // --- status -------------------------------------------------------------------------------

    /// What the connection goes through, for the status bar, tabs and tooltips:
    /// `via SSH user@bastion (2 jumps) through SOCKS5 proxy host:port`, `via SOCKS5 proxy host:port`.
    pub(super) fn via_ssh(&self, connection: &str) -> Option<String> {
        let live = self.tunnel_ui.live.get(connection)?;
        Some(route_label(
            &live.access.settings,
            &live.tunnel.via(),
            live.tunnel.targets.first(),
            live.tunnel.interactive,
        ))
    }

    /// The sidebar badge: `SSH` when an SSH tunnel is involved, else `Proxy`.
    pub(super) fn route_badge(&self, connection: &str) -> &'static str {
        match self.tunnel_ui.live.get(connection) {
            Some(live) if !live.access.settings.enabled => tstatic!("app_dialogs.proxy"),
            _ => "SSH",
        }
    }

    // --- a dead tunnel ------------------------------------------------------------------------

    /// The tunnel of `connection` ended: its stable code and the text.
    pub(super) fn tunnel_failure(&self, connection: &str) -> Option<(&'static str, String)> {
        self.tunnel_ui.live.get(connection)?.tunnel.failure()
    }

    /// Flips the connection to the reconnect state. A dead SSH tunnel names itself in the banner
    /// and in the Error Log (with its `tunnel.*` code); the reconnect opens a fresh tunnel, never
    /// reusing a local port of the dead one.
    pub(super) fn mark_connection_lost(&mut self, connection: &str) -> bool {
        let tunnel = self.tunnel_failure(connection);
        let reason = match &tunnel {
            Some((code, message)) => t!("app_dialogs.the_ssh_tunnel_is_down", p1 = crate::sessions::CONNECTION_LOST_REASON, message = message, code = code).into_owned(),
            None => crate::sessions::CONNECTION_LOST_REASON.to_string(),
        };
        if !self.sessions.mark_lost_because(connection, reason.clone()) {
            return false;
        }
        if let Some((code, _)) = tunnel {
            let mut report = Report::new(Severity::Error, Area::Connect, reason);
            report.code = Some(code.to_string());
            report.retryable = true;
            self.report_event(Some(connection), report);
        }
        true
    }

    // --- connect: dialogs ---------------------------------------------------------------------

    fn known_hosts_label(&self) -> String {
        self.tunnel_ui.known_hosts.as_ref().map_or_else(
            || t!("app_dialogs.no_app_data_directory").into_owned(),
            |path| path.display().to_string(),
        )
    }

    pub(super) fn attempt_is_current(&self, connection: &str, attempt: u64) -> bool {
        self.sessions.generation(connection) == Some(attempt)
            && self.sessions.status(connection) == ConnectionStatus::Connecting
    }

    /// A connect attempt ended in `failure`. Questions the user can answer park the attempt
    /// (the connection stays `Connecting`); everything else fails it.
    pub(super) fn handle_connect_failure(
        &mut self,
        saved: SavedConnection,
        uri_override: Option<RuntimeUri>,
        attempt: u64,
        failure: ConnectFailure,
        cx: &mut Context<Self>,
    ) {
        let key = saved.id.to_string();
        if !self.attempt_is_current(&key, attempt) {
            self.fail_driver_connect(&key, attempt, failure, cx);
            return;
        }
        match failure {
            ConnectFailure::HostKeyUnknown(request) => {
                let root = cx.entity().downgrade();
                let (trusted_saved, trusted_uri) = (saved.clone(), uri_override.clone());
                let (declined_key, declined_request) = (key.clone(), request.clone());
                let parked = self.ask_to_trust(
                    request.clone(),
                    {
                        let root = root.clone();
                        move |_, cx| {
                            let (saved, uri, request) =
                                (trusted_saved.clone(), trusted_uri.clone(), request.clone());
                            let _ = root.update(cx, |this, cx| {
                                this.trust_then_connect(saved, uri, attempt, request, cx)
                            });
                        }
                    },
                    move |_, cx| {
                        let key = declined_key.clone();
                        let message = t!("app_dialogs.the_ssh_host_key_of_was_not_trusted", p1 = host_port(&declined_request.host, declined_request.port)).into_owned();
                        let _ = root.update(cx, |this, cx| {
                            this.fail_driver_connect(
                                &key,
                                attempt,
                                ConnectFailure::Message(message),
                                cx,
                            )
                        });
                    },
                    cx,
                );
                if !parked {
                    self.fail_driver_connect(
                        &key,
                        attempt,
                        ConnectFailure::Message(
                            t!("app_dialogs.the_ssh_host_key_is_not_trusted_yet")
                                .into(),
                        ),
                        cx,
                    );
                }
            }
            ConnectFailure::SecretNeeded(request) => {
                let parked = self.ask_for_secret(saved.clone(), uri_override, attempt, request, cx);
                if !parked {
                    self.fail_driver_connect(
                        &key,
                        attempt,
                        ConnectFailure::Message(
                            t!("app_dialogs.an_ssh_secret_is_needed_and_there_is").into(),
                        ),
                        cx,
                    );
                }
            }
            other => {
                if !self.ask_for_wallet_password(&saved, &uri_override, attempt, &other, cx) {
                    self.fail_driver_connect(&key, attempt, other, cx);
                }
            }
        }
    }

    #[allow(clippy::result_large_err)] // the closure's `Err` is engine-connect's `ConnectFailure`; boxing its variants touches every consumer
    /// Records the key (app known_hosts only, off the UI thread), then connects again.
    fn trust_then_connect(
        &mut self,
        saved: SavedConnection,
        uri_override: Option<RuntimeUri>,
        attempt: u64,
        request: HostKeyRequest,
        cx: &mut Context<Self>,
    ) {
        let key = saved.id.to_string();
        let opener = Arc::clone(&self.tunnel_ui.opener);
        let known_hosts = match ssh_tunnel::no_known_hosts(self.tunnel_ui.known_hosts.as_deref()) {
            Ok(path) => path.to_path_buf(),
            Err(failure) => {
                self.fail_driver_connect(&key, attempt, failure, cx);
                return;
            }
        };
        let spec = ssh_tunnel::trust_spec(&request, &known_hosts);
        let task = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                opener.trust_host_key(&spec, &request.host, request.port, &request.public_key)
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) if this.attempt_is_current(&key, attempt) => {
                    this.run_driver_connect(saved, uri_override, attempt, cx)
                }
                Ok(()) => {}
                Err(error) => {
                    let failure = ssh_tunnel::classify(error, &SshSettings::default());
                    this.fail_driver_connect(&key, attempt, failure, cx)
                }
            });
        })
        .detach();
    }

    /// The "Trust this host?" dialog. `false` when there is no window to show it in.
    pub(super) fn ask_to_trust(
        &mut self,
        request: HostKeyRequest,
        on_trust: impl Fn(&mut Window, &mut gpui::App) + 'static,
        on_cancel: impl Fn(&mut Window, &mut gpui::App) + 'static,
        cx: &mut Context<Self>,
    ) -> bool {
        #[cfg(test)]
        self.tunnel_ui.opened_dialogs.push("trust-host");
        let known_hosts = self.known_hosts_label();
        self.with_ui_window(cx, move |window, cx| {
            let body_request = request.clone();
            open_decision(
                window,
                cx,
                Decision {
                    title: t!("app_dialogs.trust_this_host").into(),
                    width: 540.0,
                    body: Rc::new(move || {
                        let texts = trust_texts(&body_request, &known_hosts);
                        let mut children = vec![paragraph(texts.intro)];
                        for (label, value, selector) in texts.rows {
                            children.push(fact_row(label.into(), value, selector));
                        }
                        children.push(paragraph(texts.outro));
                        column(children)
                    }),
                    ok: Some((tstatic!("app_dialogs.trust_and_continue"), "ssh-trust-accept")),
                    cancel: (tstatic!("app_dialogs.cancel"), "ssh-trust-cancel"),
                    on_ok: Rc::new(on_trust),
                    on_cancel: Rc::new(on_cancel),
                    // Trusting a key takes a deliberate click: Enter declines, like Escape.
                    enter_accepts: false,
                    on_done: Rc::new(|_, _| {}),
                    focus: None,
                },
            );
        })
    }

    /// The error for a recorded key that does not match: no accept button, ever.
    pub(super) fn show_host_key_problem(
        &mut self,
        problem: HostKeyProblem,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        self.tunnel_ui.opened_dialogs.push("host-key-problem");
        let known_hosts = self.known_hosts_label();
        self.with_ui_window(cx, move |window, cx| {
            let (title, host, rows, explanation): (&str, String, Vec<(&'static str, String, &'static str)>, &str) =
                match problem {
                    HostKeyProblem::Changed { host, port, algorithm, fingerprint, recorded_at } => (
                        tstatic!("app_dialogs.ssh_host_key_changed"),
                        host_port(&host, port),
                        vec![
                            (tstatic!("app_dialogs.key_type"), algorithm, "ssh-problem-algorithm"),
                            ("SHA-256", fingerprint, "ssh-problem-fingerprint"),
                            (tstatic!("app_dialogs.recorded_at"), recorded_at, "ssh-problem-recorded"),
                        ],
                        tstatic!("app_dialogs.the_server_presented_a_different_key"),
                    ),
                    HostKeyProblem::TypeChanged { host, port, presented, fingerprint, recorded, location } => (
                        tstatic!("app_dialogs.ssh_host_key_type_changed"),
                        host_port(&host, port),
                        vec![
                            (tstatic!("app_dialogs.presented"), format!("{presented} {fingerprint}"), "ssh-problem-fingerprint"),
                            (tstatic!("app_dialogs.recorded"), recorded.join(", "), "ssh-problem-algorithm"),
                            (tstatic!("app_dialogs.recorded_at"), location, "ssh-problem-recorded"),
                        ],
                        tstatic!("app_dialogs.this_server_is_recorded_with_keys_of"),
                    ),
                    HostKeyProblem::Revoked { host, port, algorithm, fingerprint } => (
                        tstatic!("app_dialogs.ssh_host_key_revoked"),
                        host_port(&host, port),
                        vec![
                            (tstatic!("app_dialogs.key_type"), algorithm, "ssh-problem-algorithm"),
                            ("SHA-256", fingerprint, "ssh-problem-fingerprint"),
                        ],
                        tstatic!("app_dialogs.this_key_is_marked_revoked_in_a_known"),
                    ),
                };
            open_decision(
                window,
                cx,
                Decision {
                    title: title.into(),
                    width: 560.0,
                    body: Rc::new(move || {
                        let mut children = vec![paragraph(t!("app_dialogs.the_connection_to_was_stopped", host = host, explanation = explanation).into_owned())];
                        children.extend(
                            rows.iter()
                                .map(|(label, value, selector)| fact_row((*label).into(), value.clone(), selector)),
                        );
                        children.push(paragraph(
                            t!("app_dialogs.this_could_be_a_man_in_the_middle"),
                        ));
                        children.push(paragraph(t!("app_dialogs.if_the_change_is_expected_ask_the", known_hosts = known_hosts).into_owned()));
                        column(children)
                    }),
                    ok: None,
                    cancel: (tstatic!("app_dialogs.close"), "ssh-hostkey-close"),
                    on_ok: Rc::new(|_, _| {}),
                    on_cancel: Rc::new(|_, _| {}),
                    enter_accepts: false,
                    on_done: Rc::new(|_, _| {}),
                    focus: None,
                },
            );
        });
    }

    /// The password / passphrase prompt of an unsaved secret. `false` when there is no window.
    fn ask_for_secret(
        &mut self,
        saved: SavedConnection,
        uri_override: Option<RuntimeUri>,
        attempt: u64,
        request: SecretRequest,
        cx: &mut Context<Self>,
    ) -> bool {
        #[cfg(test)]
        self.tunnel_ui.opened_dialogs.push("ssh-secret");
        let root = cx.entity().downgrade();
        let key = saved.id.to_string();
        self.with_ui_window(cx, move |window, cx| {
            let input = cx.new(|cx| InputState::new(window, cx).masked(true));
            // The hop is named in the text (`jump 1 of 2 user@host:port`, `proxy host:port`), so the
            // user knows which server the secret goes to.
            let (title, label) = match (request.hop, request.need) {
                (SecretHop::Proxy, _) => (
                    t!("app_dialogs.proxy_password").into_owned(),
                    t!("app_dialogs.password_for", p1 = request.who).into_owned(),
                ),
                (_, SecretNeed::Password) => (
                    t!("app_dialogs.ssh_password").into_owned(),
                    t!("app_dialogs.password_for", p1 = request.who).into_owned(),
                ),
                (_, SecretNeed::Passphrase) => (
                    t!("app_dialogs.ssh_key_passphrase").into_owned(),
                    t!("app_dialogs.for_the_key", p1 = if request.retry {
                            t!("app_dialogs.wrong_passphrase_try_again")
                        } else {
                            t!("app_dialogs.passphrase")
                        }, p2 = request.key_path, p3 = request.who).into_owned(),
                ),
            };
            let body_input = input.clone();
            let (need, hop) = (request.need, request.hop);
            let ok_root = root.clone();
            let submit = {
                let input = input.clone();
                move |_: &mut Window, cx: &mut gpui::App| {
                    let text = Secret::new(input.read(cx).value().to_string());
                    let (saved, uri) = (saved.clone(), uri_override.clone());
                    let root = ok_root.clone();
                    let _ = root.update(cx, |this, cx| {
                        this.provide_ssh_secret(saved, uri, attempt, hop, need, text, cx)
                    });
                }
            };
            open_decision(
                window,
                cx,
                Decision {
                    title,
                    width: 460.0,
                    body: Rc::new(move || {
                        column(vec![
                            paragraph(label.clone()),
                            div()
                                .debug_selector(|| "ssh-secret-input".into())
                                .child(Input::new(&body_input).mask_toggle())
                                .into_any_element(),
                            paragraph(t!("app_dialogs.it_is_kept_in_memory_only_while_this")),
                        ])
                    }),
                    ok: Some((tstatic!("app_dialogs.connect"), "ssh-secret-ok")),
                    cancel: (tstatic!("app_dialogs.cancel"), "ssh-secret-cancel"),
                    enter_accepts: true,
                    on_done: {
                        let input = input.clone();
                        Rc::new(move |window, cx| clear_input(&input, window, cx))
                    },
                    focus: None,
                    on_ok: Rc::new(submit),
                    on_cancel: Rc::new(move |_, cx| {
                        let key = key.clone();
                        let _ = root.update(cx, |this, cx| {
                            this.fail_driver_connect(
                                &key,
                                attempt,
                                ConnectFailure::Message(
                                    t!("app_dialogs.connection_cancelled_no_ssh_secret").into(),
                                ),
                                cx,
                            )
                        });
                    }),
                },
            );
        })
    }

    /// The password prompt of a connection that does not save its password: its name, the masked
    /// input with the focus, "Save password", Connect (Enter) and Cancel (Escape). `on_connect` runs
    /// once the password is kept for this run (and saved, when asked); `on_cancel` when the user
    /// backs out. `false` when there is no window to ask in.
    pub(super) fn ask_for_password(
        &mut self,
        saved: &SavedConnection,
        on_connect: RootCallback,
        on_cancel: RootCallback,
        cx: &mut Context<Self>,
    ) -> bool {
        self.ask_for_typed_password(saved, TypedSecret::Password, on_connect, on_cancel, cx)
    }

    /// [`Self::ask_for_password`] for another typed secret (`what`): the same prompt with its own words, kept for this run
    /// under its own name (an Oracle wallet's password also saved, when asked).
    pub(super) fn ask_for_typed_password(
        &mut self,
        saved: &SavedConnection,
        what: TypedSecret,
        on_connect: RootCallback,
        on_cancel: RootCallback,
        cx: &mut Context<Self>,
    ) -> bool {
        #[cfg(test)]
        self.tunnel_ui.opened_dialogs.push(match what {
            TypedSecret::Password => "db-password",
            TypedSecret::Wallet => "wallet-password",
            TypedSecret::SessionToken => "session-token",
        });
        let root = cx.entity().downgrade();
        let saved = saved.clone();
        self.with_ui_window(cx, move |window, cx| {
            let input = cx.new(|cx| InputState::new(window, cx).masked(true));
            let keep = Rc::new(Cell::new(false));
            let secret = nats_secret(&saved).filter(|_| what == TypedSecret::Password);
            // Temporary keys expire in hours: what is typed for them is kept for this run only, so that no half of them is saved.
            let temporary = has_temporary_keys(&saved);
            let offers_save = !temporary && engine_connect::key_home::passwords_saved();
            let (title, label) = match secret {
                _ if what == TypedSecret::Wallet => (t!("app_dialogs.wallet_password_required"), t!("app_dialogs.wallet_password_for", p1 = saved.name)),
                _ if what == TypedSecret::SessionToken => (t!("app_dialogs.session_token_required"), t!("app_dialogs.session_token_for", p1 = saved.name)),
                _ if temporary => (t!("app_dialogs.secret_key_required"), t!("app_dialogs.secret_key_for", p1 = saved.name)),
                Some(NatsAuth::Token) => (t!("app_dialogs.token_required"), t!("app_dialogs.token_for", p1 = saved.name)),
                Some(_) => (t!("app_dialogs.seed_required"), t!("app_dialogs.seed_for", p1 = saved.name)),
                None => (t!("app_dialogs.password_required"), t!("app_dialogs.password_for", p1 = saved.name)),
            };
            let (title, label) = (title.into_owned(), label.into_owned());
            let (body_input, body_keep) = (input.clone(), keep.clone());
            let (ok_root, cancel_root) = (root.clone(), root);
            let (ok_input, ok_keep) = (input.clone(), keep.clone());
            open_decision(
                window,
                cx,
                Decision {
                    title,
                    width: 460.0,
                    body: Rc::new(move || {
                        let keep = body_keep.clone();
                        column(vec![
                            paragraph(label.clone()),
                            div()
                                .debug_selector(|| "password-prompt-input".into())
                                .child(Input::new(&body_input).mask_toggle())
                                .into_any_element(),
                            // "Don't save passwords" was chosen: nothing to offer.
                            div()
                                .debug_selector(|| "password-prompt-save".into())
                                .when(offers_save, |this| {
                                    this.child(
                                        Checkbox::new("password-prompt-save-box")
                                            .label(ts!("connection_dialog.save_password"))
                                            .checked(keep.get())
                                            .on_click(move |checked, _, cx| {
                                                keep.set(*checked);
                                                cx.refresh_windows();
                                            }),
                                    )
                                })
                                .into_any_element(),
                        ])
                    }),
                    ok: Some((tstatic!("app_dialogs.connect"), "password-prompt-ok")),
                    cancel: (tstatic!("app_dialogs.cancel"), "password-prompt-cancel"),
                    enter_accepts: true,
                    on_done: {
                        let input = input.clone();
                        Rc::new(move |window, cx| clear_input(&input, window, cx))
                    },
                    focus: Some(input),
                    on_ok: Rc::new(move |_, cx| {
                        let password = Secret::new(ok_input.read(cx).value().to_string());
                        let (saved, keep, on_connect) =
                            (saved.clone(), ok_keep.get(), on_connect.clone());
                        let _ = ok_root.update(cx, |this, cx| {
                            match what {
                                TypedSecret::Password => this.keep_typed_password(&saved, password.expose(), keep, cx),
                                TypedSecret::Wallet => this.keep_typed_wallet_password(&saved, password.expose(), keep),
                                TypedSecret::SessionToken => this.connection_ui.session_passwords.set(&engine_connect::session_passwords::token_key(&saved.id.to_string()), password.expose()),
                            }
                            on_connect(this, cx);
                        });
                    }),
                    on_cancel: Rc::new(move |_, cx| {
                        let on_cancel = on_cancel.clone();
                        let _ = cancel_root.update(cx, |this, cx| on_cancel(this, cx));
                    }),
                },
            );
        })
    }

    /// The password typed in the prompt: kept in memory for this run; with "Save password" also in
    /// the credential store, and the record says it is saved (as the connection dialog does).
    pub(super) fn keep_typed_password(
        &mut self,
        saved: &SavedConnection,
        password: &str,
        save: bool,
        cx: &mut Context<Self>,
    ) {
        let key = saved.id.to_string();
        self.connection_ui.session_passwords.set(&key, password);
        if !save || password.is_empty() {
            return;
        }
        // A project's connection: the password goes to the credential store and "keep it" to the user's local file.
        if let Some((root, slug)) = self.project_slot_of(&key) {
            let record = self.project_record(&key);
            let saved_password = record.ok_or_else(|| "the connection is gone".to_owned()).and_then(|record| {
                self.connection_ui
                    .credentials
                    .save(crate::credentials::SecretKind::Database, &record.id, password)
                    .map_err(|error| t!("app_dialogs.could_not_save_connection_password", error = error).into_owned())
                    .and_then(|()| engine_connect::project::set_save_password(&root, &slug, true).map_err(|error| error.to_string()))
            });
            if let Err(message) = saved_password {
                self.report_warning(Area::Connect, Some(&key), message);
            }
            self.reload_project_now(&root, cx);
            return;
        }
        let storage_id = crate::connections::storage_connection_id(&key);
        let record = match engine_storage::connection::get_connection(&storage_id) {
            Ok(Some(mut record)) => {
                record.save_password = true;
                record.updated_at = super::connection_ui::current_time();
                record
            }
            // A connection without a record (a fixture) has nothing to save to.
            Ok(None) => return,
            Err(error) => {
                self.report_warning(Area::Connect, Some(&key), format!("Could not save connection: {error}"));
                return;
            }
        };
        let saved_password = engine_storage::connection::upsert_connection(&record)
            .map_err(|error| t!("app_dialogs.could_not_save_connection", error = error).into_owned())
            .and_then(|()| {
                self.connection_ui
                    .credentials
                    .save(crate::credentials::SecretKind::Database, &record.id, password)
                    .map_err(|error| t!("app_dialogs.could_not_save_connection_password", error = error).into_owned())
            });
        if let Err(message) = saved_password {
            self.report_warning(Area::Connect, Some(&key), message);
        }
        self.refresh_saved_connections(cx);
    }

    /// The wallet password typed in the prompt: kept in memory for this run; with "Save password" also in
    /// the credential store (under the wallet's own name, the connection's record is not touched).
    pub(super) fn keep_typed_wallet_password(&mut self, saved: &SavedConnection, password: &str, save: bool) {
        let key = saved.id.to_string();
        self.connection_ui
            .session_passwords
            .set(&engine_connect::session_passwords::wallet_key(&key), password);
        if !save || password.is_empty() {
            return;
        }
        let account = crate::connections::storage_connection_id(&key);
        if let Err(error) = self.connection_ui.credentials.save(crate::credentials::SecretKind::WalletPassword, &account, password) {
            let message = t!("app_dialogs.could_not_save_connection_password", error = error).into_owned();
            self.report_warning(Area::Connect, Some(&key), message);
        }
    }

    /// The connect failed because the wallet's key needs a password nobody gave (or the wrong one): asks for it
    /// once (the attempt stays `Connecting` until the answer) and connects again. `false` when this is not that
    /// failure, the connection connects with an address given by the caller, the password was typed for this
    /// run already (it is wrong: the failure stands), or there is no window to ask in.
    fn ask_for_wallet_password(
        &mut self,
        saved: &SavedConnection,
        uri_override: &Option<RuntimeUri>,
        attempt: u64,
        failure: &ConnectFailure,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = saved.id.to_string();
        let wallet_key = engine_connect::session_passwords::wallet_key(&key);
        let ConnectFailure::Message(message) = failure else { return false };
        if uri_override.is_some()
            || saved.kind != ConnectionKind::Oracle
            || !crate::connections::uri_has_wallet(&saved.uri)
            || !message.to_ascii_lowercase().contains("password for wallet file")
            || self.connection_ui.session_passwords.contains(&wallet_key)
            || self.connection_ui.background_connect
        {
            return false;
        }
        let (connect_key, cancel_key) = (key.clone(), key);
        let retry_saved = saved.clone();
        self.ask_for_typed_password(
            saved,
            TypedSecret::Wallet,
            Rc::new(move |this, cx| {
                if !this.attempt_is_current(&connect_key, attempt) {
                    return;
                }
                let latest = this
                    .saved_connections
                    .iter()
                    .find(|candidate| candidate.matches_id(&connect_key))
                    .cloned()
                    .unwrap_or_else(|| retry_saved.clone());
                this.continue_connect(latest, None, attempt, cx);
            }),
            Rc::new(move |this, cx| this.cancel_password_attempt(&cancel_key, attempt, cx)),
            cx,
        )
    }

    /// The user declined the password prompt of the parked connect `attempt`: the connection stays
    /// disconnected, what waited for it (queued runs, tree loads) is dropped, and nothing is reported
    /// as an error.
    pub(super) fn cancel_password_attempt(&mut self, key: &str, attempt: u64, cx: &mut Context<Self>) {
        if !self.attempt_is_current(key, attempt) {
            return;
        }
        self.sessions.disconnect(key);
        self.discard_pending_runs(key, attempt, tstatic!("app_dialogs.connection_cancelled_no_password"), cx);
        self.navigator_ui.pending_loads.remove(key);
        self.navigator_ui.create_database_after_connect.remove(key);
        self.navigator.reset_node(&NavigatorNodeId::Connection { connection: key.to_owned() });
        self.navigator_ui.generation = self.navigator.generation();
        self.assistant_mention_loaded(false, cx);
        self.sync_sidebar_connections(cx);
        cx.notify();
    }

    /// A connect attempt that needs a password nobody typed yet: asks (the attempt stays
    /// `Connecting` until the answer), or, for a connect nobody asked for (a recovery), fails it with
    /// the "Password required" state. Returns `false` when the attempt needs no password.
    pub(super) fn ask_password_for_attempt(
        &mut self,
        saved: &SavedConnection,
        uri_override: &Option<RuntimeUri>,
        attempt: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = saved.id.to_string();
        let temporary = has_temporary_keys(saved);
        let refused = temporary && self.connection_ui.refused_keys.contains(&key);
        let password = (asks_for_password(saved) || refused) && !self.connection_ui.session_passwords.contains(&key);
        // DynamoDB temporary keys need their session token typed too, after the secret key, when none is saved (or the saved one
        // was refused).
        let session_token = temporary
            && !self.connection_ui.session_passwords.contains(&engine_connect::session_passwords::token_key(&key))
            && (refused || !saved.save_password || !self.session_token_stored(saved));
        if uri_override.is_some() || !(password || session_token) {
            return false;
        }
        let what = if password { TypedSecret::Password } else { TypedSecret::SessionToken };
        let asked = !self.connection_ui.background_connect && {
            let (connect_key, cancel_key) = (key.clone(), key.clone());
            let (retry_saved, retry_uri) = (saved.clone(), uri_override.clone());
            self.ask_for_typed_password(
                saved,
                what,
                Rc::new(move |this, cx| {
                    if !this.attempt_is_current(&connect_key, attempt) {
                        return;
                    }
                    // The record may say "saved" now: connect with the app's latest.
                    let latest = this
                        .saved_connections
                        .iter()
                        .find(|candidate| candidate.matches_id(&connect_key))
                        .cloned()
                        .unwrap_or_else(|| retry_saved.clone());
                    this.continue_connect(latest, retry_uri.clone(), attempt, cx);
                }),
                Rc::new(move |this, cx| this.cancel_password_attempt(&cancel_key, attempt, cx)),
                cx,
            )
        };
        if !asked {
            self.fail_driver_connect(
                &key,
                attempt,
                ConnectFailure::Message(crate::connections::missing_password_error()),
                cx,
            );
        }
        true
    }

    /// Forgets the secret key and the session token typed for `connection` in this run.
    fn forget_temporary_keys(&mut self, connection: &str) {
        self.connection_ui.session_passwords.clear(connection);
        self.connection_ui.session_passwords.clear(&engine_connect::session_passwords::token_key(connection));
    }

    /// Whether the credential store has a session token for `saved` (a store that cannot say counts as one: the connect
    /// reports why).
    fn session_token_stored(&self, saved: &SavedConnection) -> bool {
        let account = saved.id.to_string();
        [account.to_uppercase(), account]
            .iter()
            .any(|account| self.connection_ui.credentials.contains(crate::credentials::SecretKind::SessionToken, account).unwrap_or(true))
    }

    /// "Enter Password" on a connection that does not save one: the prompt, then a connect.
    pub(super) fn enter_password(&mut self, connection: &str, cx: &mut Context<Self>) {
        let Some(saved) = self
            .saved_connections
            .iter()
            .find(|saved| saved.matches_id(connection))
            .cloned()
        else {
            return;
        };
        let key = saved.id.to_string();
        // Temporary keys are asked for together: what this run holds of them is forgotten first.
        if has_temporary_keys(&saved) {
            self.forget_temporary_keys(&key);
        }
        self.ask_for_password(
            &saved,
            Rc::new(move |this, cx| this.ensure_connected(key.clone(), None, cx)),
            Rc::new(|_, _| {}),
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)] // each parameter is one input of the operation; a parameter struct would only rename the list
    /// The user typed the secret: keep it for this connection's lifetime and connect again.
    fn provide_ssh_secret(
        &mut self,
        saved: SavedConnection,
        uri_override: Option<RuntimeUri>,
        attempt: u64,
        hop: SecretHop,
        need: SecretNeed,
        secret: Secret,
        cx: &mut Context<Self>,
    ) {
        let key = saved.id.to_string();
        if !self.attempt_is_current(&key, attempt) {
            return;
        }
        // Only the hop that asked gets the answer.
        let typed = SshSecrets::only(hop, need, secret);
        let entry = self.tunnel_ui.secrets.remove(&key).unwrap_or_default();
        // A route from an SSH profile: the answer serves every connection that uses the profile.
        if let Some(profile) = self.linked_profile_of(&key) {
            let known = self.tunnel_ui.profile_secrets.remove(&profile).unwrap_or_default();
            self.tunnel_ui.profile_secrets.insert(profile, typed.clone().or(known));
        }
        self.tunnel_ui.secrets.insert(key, typed.or(entry));
        self.run_driver_connect(saved, uri_override, attempt, cx);
    }

    /// The bastion's keyboard-interactive questions as a dialog (echo respected). Everything the
    /// server wrote is shown as quoted plain text under a fixed line that names the server: it
    /// cannot retitle the dialog or pass for tablex.
    pub(super) fn show_keyboard_interactive(&mut self, prompt: KiPrompt, cx: &mut Context<Self>) {
        if prompt.cancel.is_cancelled() {
            let _ = prompt.reply.send(None);
            return;
        }
        #[cfg(test)]
        self.tunnel_ui.opened_dialogs.push("keyboard-interactive");
        let reply = prompt.reply.clone();
        let opened = self.with_ui_window(cx, move |window, cx| {
            let inputs: Vec<Entity<InputState>> = prompt
                .prompts
                .iter()
                .map(|item| {
                    let masked = !item.echo;
                    cx.new(|cx| InputState::new(window, cx).masked(masked))
                })
                .collect();
            let texts = ki_texts(&prompt);
            let (answer_inputs, ok_reply) = (inputs.clone(), prompt.reply.clone());
            let cancel_reply = prompt.reply.clone();
            let cleared = inputs.clone();
            open_decision(
                window,
                cx,
                Decision {
                    title: texts.title.to_string(),
                    width: 480.0,
                    body: Rc::new(move || {
                        let mut children = vec![div()
                            .debug_selector(|| "ssh-ki-host-line".into())
                            .text_size(px(13.0))
                            .text_color(theme::text())
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(texts.host_line.clone())
                            .into_any_element()];
                        if !texts.server_text.is_empty() {
                            children.push(paragraph(
                                t!("app_dialogs.what_follows_is_text_the_server_sent"),
                            ));
                            for (index, quoted) in texts.server_text.iter().enumerate() {
                                children.push(quoted_box(
                                    quoted.clone(),
                                    format!("ssh-ki-quoted-{index}"),
                                ));
                            }
                        }
                        for (index, (question, input)) in
                            texts.prompts.iter().zip(&inputs).enumerate()
                        {
                            let selector: SharedString = format!("ssh-ki-input-{index}").into();
                            children.push(quoted_box(
                                question.clone(),
                                format!("ssh-ki-prompt-{index}"),
                            ));
                            children.push(
                                div()
                                    .debug_selector(move || selector.to_string())
                                    .child(Input::new(input))
                                    .into_any_element(),
                            );
                        }
                        column(children)
                    }),
                    ok: Some((tstatic!("app_dialogs.continue"), "ssh-ki-ok")),
                    cancel: (tstatic!("app_dialogs.cancel"), "ssh-ki-cancel"),
                    enter_accepts: true,
                    on_done: Rc::new(move |window, cx| {
                        for input in &cleared {
                            clear_input(input, window, cx);
                        }
                    }),
                    focus: None,
                    on_ok: Rc::new(move |_, cx| {
                        let answers = answer_inputs
                            .iter()
                            .map(|input| Secret::new(input.read(cx).value().to_string()))
                            .collect();
                        let _ = ok_reply.send(Some(answers));
                    }),
                    on_cancel: Rc::new(move |_, _| {
                        let _ = cancel_reply.send(None);
                    }),
                },
            );
        });
        if !opened {
            let _ = reply.send(None);
        }
    }

    // --- failed connects ----------------------------------------------------------------------

    /// The connect attempt failed for good: status, Error Log (with the tunnel's code), queued
    /// runs and navigator loads. A changed host key also gets its blocking dialog.
    pub(super) fn fail_driver_connect(
        &mut self,
        connection_key: &str,
        attempt: u64,
        failure: ConnectFailure,
        cx: &mut Context<Self>,
    ) {
        let message = failure.message();
        // The server refused the password typed for this run: it is asked for again next time.
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection_key));
        let kind = saved.map(|saved| saved.kind);
        let temporary = saved.is_some_and(has_temporary_keys);
        let refused = matches!(&failure, ConnectFailure::Message(text) if kind.map_or_else(|| crate::connections::is_auth_failure(text), |kind| crate::connections::is_auth_failure_of(kind, text)));
        if refused {
            self.connection_ui.session_passwords.clear(connection_key);
            // Temporary keys expire together: both are asked for again, saved ones included.
            if temporary {
                self.forget_temporary_keys(connection_key);
                self.connection_ui.refused_keys.insert(connection_key.to_owned());
            }
        }
        if !self
            .sessions
            .finish_connect(connection_key, attempt, Err(message.clone()))
        {
            self.discard_pending_runs(
                connection_key,
                attempt,
                tstatic!("app_dialogs.connection_changed_while_connecting"),
                cx,
            );
            cx.notify();
            return;
        }
        self.data_files_connect_failed(connection_key, &message, cx);
        self.reconnect_all_progress(connection_key, Some(&message), cx);
        self.sync_sidebar_connections(cx);
        match failure.code() {
            Some(code) => {
                let mut report = Report::new(
                    Severity::Error,
                    Area::Connect,
                    crate::sessions::redact_secrets(&message),
                );
                report.code = Some(code.to_string());
                report.severity = Severity::Error;
                self.report_event(Some(connection_key), report);
            }
            None => self.report_connection_failure(connection_key, &message),
        }
        if let ConnectFailure::HostKeyRejected(problem, _) = failure {
            self.show_host_key_problem(problem, cx);
        }
        self.discard_pending_runs(connection_key, attempt, &message, cx);
        self.navigator_ui.create_database_after_connect.remove(connection_key);
        if let Some(requests) = self.navigator_ui.pending_loads.remove(connection_key) {
            for (request, generation) in requests {
                self.navigator
                    .apply_load(&request, generation, Err(message.clone()));
            }
        }
        self.navigator_ui.generation = self.navigator.generation();
        self.assistant_mention_loaded(false, cx);
        cx.notify();
    }

    // --- "Test tunnel" ------------------------------------------------------------------------

    #[allow(clippy::result_large_err)] // the closure's `Err` is engine-connect's `ConnectFailure`; boxing its variants touches every consumer
    /// The dialog's "Test tunnel": open the tunnel the form describes, probe the database
    /// endpoint through it, drop it. Inline result, no connection is made.
    pub(super) fn start_tunnel_test(
        &mut self,
        form: ConnectionFormState,
        original: Option<engine_storage::connection::SavedConnectionRecord>,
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
        let Some((ssh, secrets, accounts)) = self.form_tunnel(&form, original.as_ref()) else {
            *status.borrow_mut() = TestStatus::Failure(t!("app_dialogs.turn_the_ssh_tunnel_or_the_proxy_on").into());
            refresh(cx);
            return;
        };
        let uri = match runtime_uri_for_form(&form, original.as_ref(), &self.connection_ui.session_passwords) {
            Ok(uri) => uri,
            Err(error) => {
                *status.borrow_mut() = TestStatus::Failure(error);
                refresh(cx);
                return;
            }
        };
        *status.borrow_mut() = TestStatus::Running;
        refresh(cx);
        let kind = form.kind;
        let started = Instant::now();
        let (connector, prompts) = (self.connector(), self.tunnel_prompts());
        let task = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                connector.test_tunnel(kind, &uri, ssh, secrets, accounts, &prompts)
            })
            .await
        });
        let (retry_form, retry_original, retry_status) =
            (form.clone(), original.clone(), status.clone());
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(_) => {
                        *status.borrow_mut() = TestStatus::Success {
                            millis: started.elapsed().as_millis() as u64,
                        };
                    }
                    Err(ConnectFailure::HostKeyUnknown(request)) => {
                        // Ask, then test again with the key trusted.
                        let again: RootCallback = {
                            let (form, original, status) = (
                                retry_form.clone(),
                                retry_original.clone(),
                                retry_status.clone(),
                            );
                            Rc::new(move |this, cx| {
                                this.start_tunnel_test(
                                    form.clone(),
                                    original.clone(),
                                    window,
                                    status.clone(),
                                    cx,
                                )
                            })
                        };
                        this.ask_to_trust_for_test(request, window, status.clone(), again, cx);
                    }
                    Err(failure) => {
                        *status.borrow_mut() = TestStatus::Failure(
                            crate::sessions::redact_secrets(&failure.message()),
                        );
                        this.log_tunnel_test_failure(&failure);
                        if let ConnectFailure::HostKeyRejected(problem, _) = failure {
                            this.show_host_key_problem(problem, cx);
                        }
                    }
                }
                cx.notify();
            });
            cx.update(|cx| refresh(cx));
        })
        .detach();
    }

    /// The "Trust this host?" dialog of a dialog-side test (connection or tunnel): the result
    /// line says the key is not trusted yet; trusting runs `again`.
    pub(super) fn ask_to_trust_for_test(
        &mut self,
        request: HostKeyRequest,
        window: gpui::AnyWindowHandle,
        status: Rc<RefCell<TestStatus>>,
        again: RootCallback,
        cx: &mut Context<Self>,
    ) {
        *status.borrow_mut() = TestStatus::Failure(t!("app_dialogs.the_ssh_host_key_of_is_not_trusted", p1 = host_port(&request.host, request.port)).into_owned());
        let root = cx.entity().downgrade();
        let on_trust = {
            let (root, request, status) = (root.clone(), request.clone(), status.clone());
            move |_: &mut Window, cx: &mut gpui::App| {
                let (request, status, again) = (request.clone(), status.clone(), again.clone());
                let _ = root.update(cx, |this, cx| {
                    this.trust_then(request, window, status, again, cx)
                });
            }
        };
        self.ask_to_trust(request, on_trust, |_, _| {}, cx);
    }

    #[allow(clippy::result_large_err)] // the closure's `Err` is engine-connect's `ConnectFailure`; boxing its variants touches every consumer
    /// Records the key, then runs `again`; a failure to record it is the result line.
    fn trust_then(
        &mut self,
        request: HostKeyRequest,
        window: gpui::AnyWindowHandle,
        status: Rc<RefCell<TestStatus>>,
        again: RootCallback,
        cx: &mut Context<Self>,
    ) {
        let opener = Arc::clone(&self.tunnel_ui.opener);
        let known_hosts = match ssh_tunnel::no_known_hosts(self.tunnel_ui.known_hosts.as_deref()) {
            Ok(path) => path.to_path_buf(),
            Err(failure) => {
                *status.borrow_mut() = TestStatus::Failure(failure.message());
                cx.notify();
                return;
            }
        };
        let spec = ssh_tunnel::trust_spec(&request, &known_hosts);
        let task = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                opener.trust_host_key(&spec, &request.host, request.port, &request.public_key)
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => again(this, cx),
                Err(error) => {
                    *status.borrow_mut() = TestStatus::Failure(error.to_string());
                    cx.notify();
                }
            });
            cx.update(|cx| {
                let _ = window.update(cx, |_, window, _| window.refresh());
            });
        })
        .detach();
    }

    /// A failed test goes to the Error Log with the tunnel's code, like a failed connect.
    pub(super) fn log_tunnel_test_failure(&mut self, failure: &ConnectFailure) {
        let message = crate::sessions::redact_secrets(&failure.message());
        let mut report = Report::new(
            Severity::Warning,
            Area::Connect,
            t!("app_dialogs.tunnel_test_failed", message = message).into_owned(),
        );
        report.code = failure.code().map(str::to_string);
        self.report_event(None, report);
    }
}
