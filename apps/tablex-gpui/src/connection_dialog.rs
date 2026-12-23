use crate::connection_form::{CassandraConsistency, CassandraVerify, ConnectionFormState, FirebirdWireCrypt, KafkaSasl, NatsAuth, RedisMode};
use crate::connection_tls::{TlsFamily, TlsMode, TlsSettings};
use crate::connections::ConnectionKind;
use crate::agent_access::{agent_select, AgentChoice};
use crate::settings::connection::{
    supports_database_scope, AgentLevel, AgentResolution, ConnectionProfile, ConnectionType, OverrideValue,
    OverrideValueExt as _, Overrides, AGENT_ACCESS, AGENT_CHANGES, AGENT_PRODUCTION_DATABASES,
    ONLY_CONNECTION_DATABASE, SESSION_TIME_ZONE,
};
use crate::settings::registry::{self, Kind, SettingDescriptor, Value};
use crate::settings::Settings;
use crate::theme;
#[path = "connection_picker_catalog.rs"]
mod connection_picker_catalog;
pub(crate) use connection_picker_catalog::DriverAvailability;
#[path = "connection_dialog_ssh.rs"]
mod ssh_tab;
#[cfg(test)]
pub use ssh_tab::ConfigNote;
pub use ssh_tab::{ProfileHandlers, SshTabInputs};

/// The Tunnel tab as the SSH profile editor of Settings shows it: the route of one profile, with the
/// tunnel switch and the remote host left out.
pub fn profile_editor_tab(window: &mut Window, cx: &mut App, settings: &crate::ssh_tunnel::SshSettings) -> SshTabInputs {
    let tab = SshTabInputs::new(window, cx, settings);
    tab.set_mode(ssh_tab::TabMode::Profile);
    #[cfg(not(test))]
    tab.load_config(window, cx, ssh_tab::read_default_ssh_config);
    tab
}
#[path = "connection_dialog_tls.rs"]
mod tls_tab;
pub use tls_tab::TlsInputs;
use connection_picker_catalog::{PickerCategory, PickerEntry};
use engine_connect::preset::{self, Preset};
use gpui::prelude::FluentBuilder;
use gpui::{
    div, px, AnyElement, App, AppContext, Entity, Focusable as _, InteractiveElement, IntoElement,
    ParentElement, Pixels, StatefulInteractiveElement, Styled, Window,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, NumberInput};
use gpui_component::popover::Popover;
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_component::switch::Switch;
use gpui_component::tab::{Tab, TabBar};
use gpui_component::scroll::ScrollableElement;
use gpui_component::{Disableable, Icon, IconName, Selectable, Sizable as _, StyledExt};
#[cfg(test)]
use gpui_component::WindowExt;
use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
#[cfg(feature = "ui-scenarios")]
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConnectionDialogStep {
    Picker,
    Config,
}

/// Tabs of the connection form (Connection | TLS/SSL | Tunnel / Proxy | Advanced).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigTab {
    Connection,
    Tls,
    Tunnel,
    Advanced,
    /// Per-connection values of the overridable settings.
    Overrides,
}

impl ConfigTab {
    fn label(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Connection => t!("connection_dialog.tab_connection"),
            Self::Tls => t!("connection_dialog.tab_tls"),
            Self::Tunnel => t!("connection_dialog.tab_tunnel"),
            Self::Advanced => t!("connection_dialog.tab_advanced"),
            Self::Overrides => t!("connection_dialog.tab_overrides"),
        }
    }

    fn selector(self) -> &'static str {
        match self {
            Self::Connection => "connection-config-tab-connection",
            Self::Tls => "connection-config-tab-tls",
            Self::Tunnel => "connection-config-tab-tunnel",
            Self::Advanced => "connection-config-tab-advanced",
            Self::Overrides => "connection-config-tab-overrides",
        }
    }

    /// Tabs shown for `kind`; file databases have no network layers.
    pub fn for_kind(kind: ConnectionKind) -> Vec<Self> {
        // DynamoDB is HTTPS unless its endpoint says `http://`, and a signed request goes through no tunnel.
        if kind.is_file_database() || kind == ConnectionKind::Dynamodb {
            vec![Self::Connection, Self::Advanced, Self::Overrides]
        } else if matches!(kind, ConnectionKind::Clickhouse | ConnectionKind::Redis | ConnectionKind::Trino | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats) {
            // TLS lives on the Connection tab (Secure toggle, ClickHouse and Trino: + CA certificate): none of
            // these drivers reads a mode or a client certificate.
            vec![Self::Connection, Self::Tunnel, Self::Advanced, Self::Overrides]
        } else {
            vec![Self::Connection, Self::Tls, Self::Tunnel, Self::Advanced, Self::Overrides]
        }
    }
}

/// Inline result of the footer "Test" button.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TestStatus {
    #[default]
    Idle,
    Running,
    Success { millis: u64 },
    Failure(String),
}

/// Color swatches: (value, key of the name); `""` is the "none" swatch.
const COLOR_SWATCHES: [(&str, &str); 7] = [
    ("", "connection_dialog.color_none"),
    ("#22c55e", "connection_dialog.color_green"),
    ("#eab308", "connection_dialog.color_yellow"),
    ("#f97316", "connection_dialog.color_orange"),
    ("#ef4444", "connection_dialog.color_red"),
    ("#3b82f6", "connection_dialog.color_blue"),
    ("#a855f7", "connection_dialog.color_purple"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerView {
    Grid,
    List,
}

#[cfg(feature = "ui-scenarios")]
static NEXT_SCENARIO_DIALOG_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct ConnectionDialogInputs {
    pub name: Entity<InputState>,
    pub uri: Entity<InputState>,
    pub password: Entity<InputState>,
    pub host: Entity<InputState>,
    pub port: Entity<InputState>,
    pub username: Entity<InputState>,
    pub database: Entity<InputState>,
    pub auth_database: Entity<InputState>,
    pub uri_options: Entity<InputState>,
    pub file_path: Entity<InputState>,
    pub connect_timeout: Entity<InputState>,
    /// The Advanced tab's session time zone (stored with the overrides, see
    /// `engine_connect::profile::SESSION_TIME_ZONE`); empty = the server's own.
    session_zone: Entity<InputState>,
    /// Picks a zone name into [`Self::session_zone`].
    session_zone_pick: Entity<SelectState<SearchableVec<gpui::SharedString>>>,
    /// ClickHouse CA certificate file (`ca_cert=`).
    pub ca_cert: Entity<InputState>,
    /// ClickHouse HTTPS toggle (`secure=true`).
    pub secure: Rc<Cell<bool>>,
    /// Redis: how the connection reaches its servers, the `Select` that picks it, and what Sentinels and a cluster
    /// need besides the host (the other nodes, the master's name, the Sentinels' own login).
    pub redis_mode: Rc<Cell<RedisMode>>,
    redis_mode_select: Entity<SelectState<Vec<gpui::SharedString>>>,
    redis_master: Entity<InputState>,
    redis_nodes: Entity<InputState>,
    redis_sentinel_user: Entity<InputState>,
    redis_sentinel_password: Entity<InputState>,
    /// The mode the port was last set for (see `redis_mode_changed`).
    redis_mode_applied: Rc<Cell<RedisMode>>,
    /// Whether the installed Redis driver reaches Sentinels and clusters (`None`: not known).
    redis_topology_support: Rc<Cell<Option<bool>>>,
    /// Firebird: the wire encryption (and the `Select` that picks it), the character set and the SQL role.
    pub firebird_wire_crypt: Rc<Cell<FirebirdWireCrypt>>,
    firebird_wire_crypt_select: Entity<SelectState<Vec<gpui::SharedString>>>,
    firebird_charset: Entity<InputState>,
    firebird_role: Entity<InputState>,
    /// Cassandra and ScyllaDB: the local datacenter and the request timeout, the consistency level and how far a TLS certificate is
    /// checked (each with its `Select`). TLS itself is `secure`, and the CA file `ca_cert`.
    cassandra_datacenter: Entity<InputState>,
    cassandra_request_timeout: Entity<InputState>,
    pub cassandra_consistency: Rc<Cell<CassandraConsistency>>,
    cassandra_consistency_select: Entity<SelectState<Vec<gpui::SharedString>>>,
    pub cassandra_verify: Rc<Cell<CassandraVerify>>,
    cassandra_verify_select: Entity<SelectState<Vec<gpui::SharedString>>>,
    /// Elasticsearch and OpenSearch: the secret is an API key, the certificate is not checked, the system indices are listed. TLS is
    /// `secure`, the CA file `ca_cert`, the path prefix `database`.
    pub search_api_key: Rc<Cell<bool>>,
    pub search_skip_verify: Rc<Cell<bool>>,
    pub search_system_indices: Rc<Cell<bool>>,
    /// Kafka: the SASL mechanism (and its `Select`), the files of a client certificate and whether the internal topics are listed.
    /// TLS is `secure`, how far it is checked `cassandra_verify`, the CA file `ca_cert`, the request timeout `cassandra_request_timeout`.
    pub kafka_sasl: Rc<Cell<KafkaSasl>>,
    kafka_sasl_select: Entity<SelectState<Vec<gpui::SharedString>>>,
    kafka_client_cert: Entity<InputState>,
    kafka_client_key: Entity<InputState>,
    pub kafka_show_internal: Rc<Cell<bool>>,
    /// NATS: how the connection logs in (and the `Select` that picks it), the credentials file, the other servers of the cluster, whether the
    /// certificate is not checked, and the client certificate and key. TLS is `secure`, the CA file `ca_cert`.
    pub nats_auth: Rc<Cell<NatsAuth>>,
    nats_auth_select: Entity<SelectState<Vec<gpui::SharedString>>>,
    nats_creds: Entity<InputState>,
    nats_servers: Entity<InputState>,
    nats_client_cert: Entity<InputState>,
    nats_client_key: Entity<InputState>,
    pub nats_skip_verify: Rc<Cell<bool>>,
    /// DynamoDB: the profile, the endpoint and, for temporary keys, the session token. The region is the host field, the access key
    /// id the user field, the secret access key the password field.
    aws_profile: Entity<InputState>,
    aws_endpoint: Entity<InputState>,
    aws_session_token: Entity<InputState>,
    pub aws_temporary: Rc<Cell<bool>>,
    /// DuckDB: open the file read-only (`?mode=ro`).
    pub read_only: Rc<Cell<bool>>,
    /// The TLS/SSL tab (PostgreSQL, MySQL / MariaDB, MongoDB).
    pub tls: TlsInputs,
    /// The Tunnel / Proxy tab.
    pub ssh: SshTabInputs,
    custom_color: Entity<InputState>,
    /// `None` = untouched (keep the stored / default color).
    pub color: Rc<RefCell<Option<String>>>,
    pub tab: Rc<Cell<ConfigTab>>,
    /// Where the body of the open tab is scrolled to.
    body_scroll: gpui::ScrollHandle,
    pub test_status: Rc<RefCell<TestStatus>>,
    /// Inline message under the URL row when applying it fails.
    pub url_error: Rc<RefCell<Option<String>>>,
    pub save_password: Rc<Cell<bool>>,
    pub is_pinned: Rc<Cell<bool>>,
    pub kind: Rc<Cell<ConnectionKind>>,
    /// The database chosen on top of `kind` (TiDB on MySQL, ...), see [`engine_connect::preset`].
    pub preset: Rc<Cell<Option<&'static Preset>>>,
    pub use_uri: Rc<Cell<bool>>,
    /// The connection exists in storage (enables "Select Visible Databases").
    pub saved: Rc<Cell<bool>>,
    /// Id of the chosen connection type; empty = none (global settings).
    pub type_id: Rc<RefCell<String>>,
    type_select: Entity<SelectState<Vec<gpui::SharedString>>>,
    /// The types as the select lists them (names, presets) for the summary line.
    types: Rc<Vec<ConnectionType>>,
    /// The Overrides tab: one row per overridable setting.
    override_rows: Rc<Vec<OverrideRow>>,
    /// The Overrides tab's "Agent access" row: the connection has its own level (else the type's
    /// default applies), which level, and the `Select` that picks it.
    agent_custom: Rc<Cell<bool>>,
    agent_level: Rc<Cell<AgentLevel>>,
    agent_select: Entity<SelectState<Vec<AgentChoice>>>,
    _agent_subscription: Rc<gpui::Subscription>,
    /// The Overrides tab's "Ask before agent changes" row: the stored level id (`None`: Default),
    /// its `Select`, whether the type is a production one (`Never` is disabled then), and the
    /// "Production databases" input.
    changes_value: Rc<RefCell<Option<String>>>,
    changes_select: Entity<SelectState<Vec<crate::agent_changes::ChangesChoice>>>,
    /// Shared with the select's rows; read by the captures to switch the type.
    #[cfg_attr(not(all(test, feature = "bench")), allow(dead_code))]
    changes_production: Rc<Cell<bool>>,
    production_databases: Entity<InputState>,
    _changes_subscription: Rc<gpui::Subscription>,
    /// Overrides the record had; ones this tab cannot show are kept on save.
    initial_overrides: Rc<Overrides>,
    /// "Show only the connection's database" (stored with the overrides, see
    /// `ONLY_CONNECTION_DATABASE`), and whether the user has set it themselves: until then a
    /// new connection follows its Database field (named = only that one).
    only_database: Rc<Cell<bool>>,
    only_database_touched: Rc<Cell<bool>>,
    _database_subscription: Rc<gpui::Subscription>,
    global: Arc<Settings>,
    _type_subscription: Rc<gpui::Subscription>,
    pub step: Rc<Cell<ConnectionDialogStep>>,
    pub picker_search: Entity<InputState>,
    picker_category: Rc<Cell<PickerCategory>>,
    picker_view: Rc<Cell<PickerView>>,
    picker_filter: Rc<RefCell<String>>,
    /// Which drivers exist (set by the app when it opens the dialog).
    drivers: Rc<RefCell<DriverAvailability>>,
    _picker_subscription: Rc<gpui::Subscription>,
    _color_subscription: Rc<gpui::Subscription>,
    /// The URL box shows the real password (the eye toggle), not [`URL_PASSWORD_MASK`].
    url_revealed: Rc<Cell<bool>>,
    /// The URL box, as it was last read or written, has a password in it (the mask or the text).
    /// Taking it out of the URL then clears the Password field; a URL that never had one does not.
    url_has_secret: Rc<Cell<bool>>,
    /// The connection being edited has a saved password (read into the Password field by
    /// `finish_saved_password_load`). `None` for a new connection, one without a saved password,
    /// and a file database.
    saved_password: Option<Rc<SavedPassword>>,
    /// URL edits fill the fields, field edits rewrite the URL (see `sync_url_from_fields`).
    _sync_subscriptions: Rc<Vec<gpui::Subscription>>,
    /// What those handlers run on: a copy of the dialog that owns no handlers (they hold it only
    /// weakly, so no handler is the last owner of anything that unsubscribes when it drops).
    _sync_handler: Option<Rc<ConnectionDialogInputs>>,
    /// A new connection: TLS left on "Default" is `require` for a remote host (see
    /// `ConnectionFormState::tls_secure_default`), and the URL box shows what a save writes.
    tls_secure_default: bool,
    /// The URL box says `sslmode=require` / `secure=true` only as that default (see
    /// `ConnectionFormState::tls_default_applied`): editing the URL does not make it a choice.
    url_default_tls: Rc<Cell<bool>>,
    #[cfg(feature = "ui-scenarios")]
    scenario_id: u64,
    #[cfg(feature = "ui-scenarios")]
    scenario_enabled: Rc<Cell<bool>>,
}

impl ConnectionDialogInputs {
    pub fn new(
        window: &mut Window,
        cx: &mut App,
        form: &ConnectionFormState,
        settings: &Arc<Settings>,
    ) -> Self {
        let profile = form.profile.clone().unwrap_or_default();
        let types = Rc::new(settings.connection_types.clone());
        let type_ids: Rc<Vec<String>> = Rc::new(types.iter().map(|ty| ty.id.clone()).collect());
        let type_labels: Vec<gpui::SharedString> = std::iter::once(t!("connection_dialog.no_type").into_owned().into())
            .chain(types.iter().map(|ty| ty.name.clone().into()))
            .collect();
        let selected_type = type_ids
            .iter()
            .position(|id| *id == profile.type_id)
            .map_or(0, |position| position + 1);
        let type_select = cx.new(|cx| {
            SelectState::new(
                type_labels,
                Some(gpui_component::IndexPath::default().row(selected_type)),
                window,
                cx,
            )
        });
        let type_id = Rc::new(RefCell::new(profile.type_id.clone()));
        let is_production_type = {
            let types = types.clone();
            move |id: &str| ConnectionType::agent_info_in(&types, id, AgentLevel::Off).production
        };
        // `Never` of "Ask before agent changes" is not for a production type: the select disables it.
        let changes_production = Rc::new(Cell::new(is_production_type(&profile.type_id)));
        let type_subscription = {
            let type_id = type_id.clone();
            let type_ids = type_ids.clone();
            let changes_production = changes_production.clone();
            cx.subscribe(
                &type_select,
                move |select, event: &SelectEvent<Vec<gpui::SharedString>>, cx| {
                    if !matches!(event, SelectEvent::Confirm(Some(_))) {
                        return;
                    }
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    *type_id.borrow_mut() = row
                        .checked_sub(1)
                        .and_then(|position| type_ids.get(position).cloned())
                        .unwrap_or_default();
                    changes_production.set(is_production_type(&type_id.borrow()));
                    cx.refresh_windows();
                },
            )
        };
        // The connection's own "Ask before agent changes" level, as the record stores it (an id this
        // build does not know is kept until the user picks one), and its production databases.
        let changes_value = Rc::new(RefCell::new(match profile.overrides.get(AGENT_CHANGES) {
            Some(OverrideValue::Text(id)) => Some(id.clone()),
            Some(_) => Some(String::new()),
            None => None,
        }));
        let changes_select = crate::agent_changes::changes_select(
            crate::agent_changes::level_of(changes_value.borrow().as_deref()),
            crate::agent_changes::Scope::Connection,
            changes_production.clone(),
            window,
            cx,
        );
        let changes_subscription = {
            let changes_value = changes_value.clone();
            cx.subscribe(
                &changes_select,
                move |_, event: &SelectEvent<Vec<crate::agent_changes::ChangesChoice>>, cx| {
                    if let SelectEvent::Confirm(Some(level)) = event {
                        *changes_value.borrow_mut() = level.map(|level| level.id().to_owned());
                        cx.refresh_windows();
                    }
                },
            )
        };
        let production_names = match profile.overrides.get(AGENT_PRODUCTION_DATABASES) {
            Some(OverrideValue::Text(names)) => names.clone(),
            Some(_) => "*".to_owned(),
            None => String::new(),
        };
        let production_databases = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("agent_changes.production_databases_placeholder"))
                .default_value(production_names)
        });
        let session_zone = input(
            window,
            cx,
            match profile.overrides.get(SESSION_TIME_ZONE) {
                Some(OverrideValue::Text(zone)) => zone,
                _ => "",
            },
            false,
        );
        let session_zone_pick = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(
                    crate::time_zone::zone_names().iter().map(|name| gpui::SharedString::from(name.clone())).collect::<Vec<_>>(),
                ),
                None,
                window,
                cx,
            )
            .searchable(true)
        });
        {
            // A picked zone is written into the text box (after the event: the box needs the window).
            let (handle, input) = (window.window_handle(), session_zone.clone());
            cx.subscribe(&session_zone_pick, move |_, event: &SelectEvent<SearchableVec<gpui::SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(zone)) = event {
                    let (zone, input) = (zone.to_string(), input.clone());
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| input.update(cx, |state, cx| state.set_value(zone, window, cx)));
                    });
                }
            })
            .detach();
        }
        let override_rows = Rc::new(
            registry::registry()
                .iter()
                .filter(|descriptor| descriptor.overridable && descriptor.is_visible())
                .map(|descriptor| {
                    let own = profile
                        .overrides
                        .get(descriptor.id)
                        .and_then(|value| value.to_value(descriptor));
                    let shown = own.clone().unwrap_or_else(|| descriptor.get(settings));
                    let zone = match (&descriptor.kind, &shown) {
                        (Kind::Zone, Value::Text(text)) => {
                            Some(zone_pick(crate::time_zone::Zone::from(text.clone()), window, cx))
                        }
                        _ => None,
                    };
                    OverrideRow {
                        descriptor,
                        custom: Rc::new(Cell::new(own.is_some())),
                        toggle: Rc::new(Cell::new(matches!(shown, Value::Bool(true)))),
                        input: match shown {
                            Value::Number(number) => {
                                Some(input(window, cx, &format_number(number), false))
                            }
                            _ => None,
                        },
                        zone,
                    }
                })
                .collect::<Vec<_>>(),
        );
        let agent_own = profile.agent_level();
        let agent_level = Rc::new(Cell::new(agent_own.unwrap_or_default()));
        let agent_select = agent_select(&AgentLevel::ALL, Some(agent_level.get()), window, cx);
        let agent_subscription = {
            let level = agent_level.clone();
            cx.subscribe(
                &agent_select,
                move |_, event: &SelectEvent<Vec<AgentChoice>>, cx| {
                    if let SelectEvent::Confirm(Some(chosen)) = event {
                        level.set(*chosen);
                        cx.refresh_windows();
                    }
                },
            )
        };
        let picker_search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("menu.search_databases")));
        let picker_filter = Rc::new(RefCell::new(String::new()));
        let picker_filter_for_events = picker_filter.clone();
        // The handler gets the input it listens to; a clone captured in it would be a reference cycle.
        let picker_subscription = cx.subscribe(&picker_search, move |picker_search, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                *picker_filter_for_events.borrow_mut() =
                    picker_search.read(cx).value().to_string();
                cx.refresh_windows();
            }
        });
        let custom_color = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("#rrggbb")
                .default_value(match &form.color_hex {
                    Some(color) if !color.is_empty() && !is_preset_color(color) => color.clone(),
                    _ => String::new(),
                })
        });
        // A new connection starts with the "none" swatch.
        let color: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(
            form.color_hex
                .clone()
                .or_else(|| form.id.is_none().then(String::new)),
        ));
        let color_for_events = color.clone();
        let color_subscription = cx.subscribe(&custom_color, move |custom_color, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let text = custom_color.read(cx).value().trim().to_string();
                let text = if text.starts_with('#') { text } else { format!("#{text}") };
                if is_hex_color(&text) {
                    *color_for_events.borrow_mut() = Some(text.to_ascii_lowercase());
                    cx.refresh_windows();
                }
            }
        });
        let kind = Rc::new(Cell::new(form.kind));
        let new_connection = form.id.is_none();
        let only_database = Rc::new(Cell::new(
            profile.overrides.only_connection_database()
                || (new_connection && !form.database.trim().is_empty()),
        ));
        let only_database_touched = Rc::new(Cell::new(false));
        let database = input(window, cx, &form.database, false);
        // The - / + buttons step by 1 within the valid ports (a blank port steps from 0, so to 1).
        let port = cx.new(|cx| {
            InputState::new(window, cx).default_value(form.port.clone()).min(1.0).max(65535.0)
        });
        let database_subscription = {
            let (only, touched) = (only_database.clone(), only_database_touched.clone());
            cx.subscribe(&database, move |database, event: &InputEvent, cx| {
                if new_connection && !touched.get() && matches!(event, InputEvent::Change) {
                    only.set(!database.read(cx).value().trim().is_empty());
                    cx.refresh_windows();
                }
            })
        };
        let saved_password = (form.id.is_some() && form.save_password && !form.kind.is_file_database())
            .then(|| Rc::new(SavedPassword::new(form.kind, &form.uri)));
        // What the box shows of a password: the mask, for one the saved URL still carries (an old save).
        let url_text = match password_range(&form.uri) {
            Some(range) if !form.password.is_empty() && !range.is_empty() => {
                format!("{}{URL_PASSWORD_MASK}{}", &form.uri[..range.start], &form.uri[range.end..])
            }
            _ => form.uri.clone(),
        };
        let redis_mode_select = cx.new(|cx| {
            SelectState::new(
                RedisMode::ALL.iter().map(|mode| gpui::SharedString::from(mode.label())).collect::<Vec<_>>(),
                Some(gpui_component::IndexPath::default().row(RedisMode::ALL.iter().position(|mode| *mode == form.redis_mode).unwrap_or(0))),
                window,
                cx,
            )
        });
        let redis_input = |window: &mut Window, cx: &mut App, value: &str, placeholder: String, masked: bool| {
            let value = value.to_owned();
            cx.new(move |cx| InputState::new(window, cx).placeholder(placeholder).default_value(value).masked(masked))
        };
        let redis_master = redis_input(window, cx, &form.redis_master, t!("connection_dialog.redis_master_placeholder").into_owned(), false);
        let redis_nodes = redis_input(window, cx, &form.redis_nodes, t!("connection_dialog.redis_nodes_placeholder").into_owned(), false);
        let redis_sentinel_user = redis_input(window, cx, &form.redis_sentinel_user, t!("connection_dialog.redis_sentinel_user_placeholder").into_owned(), false);
        let redis_sentinel_password = redis_input(window, cx, &form.redis_sentinel_password, t!("connection_dialog.redis_sentinel_password_placeholder").into_owned(), true);
        let firebird_wire_crypt_select = cx.new(|cx| {
            SelectState::new(
                FirebirdWireCrypt::ALL.iter().map(|mode| gpui::SharedString::from(mode.label())).collect::<Vec<_>>(),
                Some(gpui_component::IndexPath::default().row(FirebirdWireCrypt::ALL.iter().position(|mode| *mode == form.firebird_wire_crypt).unwrap_or(0))),
                window,
                cx,
            )
        });
        let firebird_charset = redis_input(window, cx, &form.firebird_charset, t!("connection_dialog.firebird_charset_placeholder").into_owned(), false);
        let firebird_role = redis_input(window, cx, &form.firebird_role, t!("connection_dialog.firebird_role_placeholder").into_owned(), false);
        let cassandra_consistency_select = cx.new(|cx| {
            SelectState::new(
                CassandraConsistency::ALL.iter().map(|level| gpui::SharedString::from(level.label())).collect::<Vec<_>>(),
                Some(gpui_component::IndexPath::default().row(CassandraConsistency::ALL.iter().position(|level| *level == form.cassandra_consistency).unwrap_or(0))),
                window,
                cx,
            )
        });
        let cassandra_verify_select = cx.new(|cx| {
            SelectState::new(
                CassandraVerify::ALL.iter().map(|mode| gpui::SharedString::from(mode.label())).collect::<Vec<_>>(),
                Some(gpui_component::IndexPath::default().row(CassandraVerify::ALL.iter().position(|mode| *mode == form.cassandra_verify).unwrap_or(0))),
                window,
                cx,
            )
        });
        let kafka_sasl_select = cx.new(|cx| {
            SelectState::new(
                KafkaSasl::ALL.iter().map(|mode| gpui::SharedString::from(mode.label())).collect::<Vec<_>>(),
                Some(gpui_component::IndexPath::default().row(KafkaSasl::ALL.iter().position(|mode| *mode == form.kafka_sasl).unwrap_or(0))),
                window,
                cx,
            )
        });
        let kafka_client_cert = redis_input(window, cx, &form.kafka_client_cert, t!("connection_dialog.optional_pem_file").into_owned(), false);
        let kafka_client_key = redis_input(window, cx, &form.kafka_client_key, t!("connection_dialog.optional_pem_file").into_owned(), false);
        let cassandra_datacenter = redis_input(window, cx, &form.cassandra_datacenter, t!("connection_dialog.cassandra_datacenter_placeholder").into_owned(), false);
        let cassandra_request_timeout = redis_input(window, cx, &form.cassandra_request_timeout, t!("connection_dialog.cassandra_request_timeout_placeholder").into_owned(), false);
        let nats_auth_select = cx.new(|cx| {
            SelectState::new(
                NatsAuth::ALL.iter().map(|mode| gpui::SharedString::from(mode.label())).collect::<Vec<_>>(),
                Some(gpui_component::IndexPath::default().row(NatsAuth::ALL.iter().position(|mode| *mode == form.nats_auth).unwrap_or(0))),
                window,
                cx,
            )
        });
        let nats_creds = redis_input(window, cx, &form.nats_creds, t!("connection_dialog.nats_creds_placeholder").into_owned(), false);
        let nats_servers = redis_input(window, cx, &form.nats_servers, t!("connection_dialog.nats_servers_placeholder").into_owned(), false);
        let nats_client_cert = redis_input(window, cx, &form.nats_client_cert, t!("connection_dialog.optional_pem_file").into_owned(), false);
        let nats_client_key = redis_input(window, cx, &form.nats_client_key, t!("connection_dialog.optional_pem_file").into_owned(), false);
        let aws_profile = redis_input(window, cx, &form.aws_profile, t!("connection_dialog.dynamodb_profile_placeholder").into_owned(), false);
        let aws_endpoint = redis_input(window, cx, &form.aws_endpoint, t!("connection_dialog.dynamodb_endpoint_placeholder").into_owned(), false);
        let aws_session_token = redis_input(window, cx, &form.aws_session_token, String::new(), true);
        let mut this = Self {
            nats_auth: Rc::new(Cell::new(form.nats_auth)),
            nats_auth_select,
            nats_creds,
            nats_servers,
            nats_client_cert,
            nats_client_key,
            nats_skip_verify: Rc::new(Cell::new(form.nats_skip_verify)),
            aws_profile,
            aws_endpoint,
            aws_session_token,
            aws_temporary: Rc::new(Cell::new(form.aws_temporary)),
            cassandra_datacenter,
            cassandra_request_timeout,
            cassandra_consistency: Rc::new(Cell::new(form.cassandra_consistency)),
            cassandra_consistency_select,
            cassandra_verify: Rc::new(Cell::new(form.cassandra_verify)),
            cassandra_verify_select,
            search_api_key: Rc::new(Cell::new(form.search_api_key)),
            search_skip_verify: Rc::new(Cell::new(form.search_skip_verify)),
            search_system_indices: Rc::new(Cell::new(form.search_system_indices)),
            kafka_sasl: Rc::new(Cell::new(form.kafka_sasl)),
            kafka_sasl_select,
            kafka_client_cert,
            kafka_client_key,
            kafka_show_internal: Rc::new(Cell::new(form.kafka_show_internal)),
            firebird_wire_crypt: Rc::new(Cell::new(form.firebird_wire_crypt)),
            firebird_wire_crypt_select,
            firebird_charset,
            firebird_role,
            redis_mode: Rc::new(Cell::new(form.redis_mode)),
            redis_mode_select,
            redis_master,
            redis_nodes,
            redis_sentinel_user,
            redis_sentinel_password,
            redis_mode_applied: Rc::new(Cell::new(form.redis_mode)),
            redis_topology_support: Rc::new(Cell::new(None)),
            url_revealed: Rc::new(Cell::new(false)),
            url_has_secret: Rc::new(Cell::new(password_range(&url_text).is_some_and(|range| !range.is_empty()))),
            saved_password,
            _sync_subscriptions: Rc::new(Vec::new()),
            _sync_handler: None,
            tls_secure_default: form.tls_secure_default,
            url_default_tls: Rc::new(Cell::new(false)),
            connect_timeout: input(window, cx, &form.connect_timeout, false),
            session_zone,
            session_zone_pick,
            ca_cert: input(window, cx, &form.ca_cert, false),
            secure: Rc::new(Cell::new(form.secure)),
            read_only: Rc::new(Cell::new(form.read_only)),
            tls: TlsInputs::new(window, cx, kind.clone(), &form.tls),
            ssh: SshTabInputs::new(window, cx, &form.ssh.clone().unwrap_or_default()),
            custom_color,
            color,
            tab: Rc::new(Cell::new(ConfigTab::Connection)),
            body_scroll: gpui::ScrollHandle::new(),
            test_status: Rc::new(RefCell::new(TestStatus::Idle)),
            url_error: Rc::new(RefCell::new(None)),
            saved: Rc::new(Cell::new(form.id.is_some())),
            type_id,
            type_select,
            types,
            override_rows,
            agent_custom: Rc::new(Cell::new(agent_own.is_some())),
            agent_level,
            agent_select,
            _agent_subscription: Rc::new(agent_subscription),
            changes_value,
            changes_select,
            changes_production,
            production_databases,
            _changes_subscription: Rc::new(changes_subscription),
            initial_overrides: Rc::new(profile.overrides),
            only_database,
            only_database_touched,
            _database_subscription: Rc::new(database_subscription),
            global: settings.clone(),
            _type_subscription: Rc::new(type_subscription),
            _color_subscription: Rc::new(color_subscription),
            name: cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(form.name.clone())
                    .placeholder(t!("connection_dialog.name_placeholder"))
            }),
            uri: input(window, cx, &url_text, false),
            password: input(window, cx, &form.password, true),
            host: input(window, cx, &form.host, false),
            port,
            username: input(window, cx, &form.username, false),
            database,
            auth_database: input(window, cx, &form.auth_database, false),
            uri_options: input(window, cx, &form.uri_options, false),
            file_path: input(window, cx, &form.file_path, false),
            save_password: Rc::new(Cell::new(form.save_password)),
            is_pinned: Rc::new(Cell::new(form.is_pinned)),
            kind,
            preset: Rc::new(Cell::new(form.preset)),
            use_uri: Rc::new(Cell::new(form.use_uri)),
            step: Rc::new(Cell::new(if form.id.is_some() {
                ConnectionDialogStep::Config
            } else {
                ConnectionDialogStep::Picker
            })),
            picker_search,
            picker_category: Rc::new(Cell::new(category_for_kind(form.kind))),
            picker_view: Rc::new(Cell::new(PickerView::Grid)),
            picker_filter,
            drivers: Default::default(),
            _picker_subscription: Rc::new(picker_subscription),
            #[cfg(feature = "ui-scenarios")]
            scenario_id: NEXT_SCENARIO_DIALOG_ID.fetch_add(1, Ordering::Relaxed),
            #[cfg(feature = "ui-scenarios")]
            scenario_enabled: Rc::new(Cell::new(false)),
        };
        this.apply_kind_placeholders(form.kind, window, cx);
        this.sync_session_token_placeholder(window, cx);
        let (subscriptions, handler) = this.subscribe_sync(window, cx);
        this._sync_subscriptions = Rc::new(subscriptions);
        this._sync_handler = Some(handler);
        // The SSH profiles the Tunnel tab offers (a small table of the app database).
        let profiles =
            engine_connect::tunnel::profile::list(&engine_storage::app_db::default_path()).unwrap_or_default();
        this.ssh.set_profiles(profiles, window, cx);
        // `~/.ssh/config` is read off the UI thread; the picker fills when it is ready.
        // (Unit tests are single-threaded and deterministic: they feed the picker themselves.)
        #[cfg(not(test))]
        this.ssh.load_config(window, cx, ssh_tab::read_default_ssh_config);
        this
    }

    /// Capture seed (`TABLEX_SEED_TUNNEL`): the Tunnel tab filled in for a connection behind a
    /// bastion, optionally running "Test tunnel".
    #[cfg(feature = "ui-scenarios")]
    pub fn seed_tunnel_capture(&self, run_test: bool, chain: bool, window: &mut Window, cx: &mut App) {
        use crate::ssh_tunnel::{
            JumpSettings, ProxySettings, ProxyType, SshAuthMethod, SshSecretInput, SshSettings,
        };
        for (input, value) in [
            (&self.name, "Orders (via bastion)"),
            (&self.host, "db.internal.example.com"),
            (&self.port, "5432"),
            (&self.username, "app"),
            (&self.database, "orders"),
        ] {
            replace_input(input, value, window, cx);
        }
        self.set_step(ConnectionDialogStep::Config, window, cx);
        self.tab.set(ConfigTab::Tunnel);
        let mut settings = SshSettings {
            enabled: true,
            host: "bastion.example.com".into(),
            user: "deploy".into(),
            auth: SshAuthMethod::KeyFile,
            key_path: "~/.ssh/id_ed25519".into(),
            ..SshSettings::default()
        };
        let mut secrets = SshSecretInput::new(engine_net::Secret::default(), engine_net::Secret::new("passphrase"));
        if chain {
            // Two jump hosts in front of the bastion, and a SOCKS5 proxy in front of the first.
            settings.jumps = vec![
                JumpSettings {
                    host: "gateway.example.com".into(),
                    user: "ops".into(),
                    auth: SshAuthMethod::Agent,
                    ..JumpSettings::default()
                },
                JumpSettings {
                    host: "jump.internal.example.com".into(),
                    port: "2222".into(),
                    user: "hop".into(),
                    auth: SshAuthMethod::Password,
                    ..JumpSettings::default()
                },
            ];
            settings.proxy = ProxySettings {
                enabled: true,
                kind: ProxyType::Socks5,
                host: "proxy.corp.example.com".into(),
                user: "svc".into(),
                ..ProxySettings::default()
            };
            secrets = secrets
                .with_jumps(vec![engine_net::Secret::default(), engine_net::Secret::new("jump-password")])
                .with_proxy(engine_net::Secret::new("proxy-password"));
        }
        self.ssh.fill(&settings, &secrets, window, cx);
        if run_test {
            let ssh = self.ssh.clone();
            let scroll = self.body_scroll.clone();
            window.defer(cx, move |window, cx| {
                ssh.trigger_test(window, cx);
                // The row is under the hops: show it once the result is in.
                ssh.reveal_test_result(scroll, window);
            });
        }
    }

    /// Capture seed (`TABLEX_SEED_TLS=postgres|mysql|mongodb|postgres-error`): the TLS tab of a new
    /// connection with the settings a verified connection would have (`-error`: verify-ca without
    /// its CA file, to show the inline error).
    #[cfg(feature = "ui-scenarios")]
    pub fn seed_tls_capture(&self, seed: &str, window: &mut Window, cx: &mut App) {
        use crate::connection_tls::{TlsMode, TlsSettings};
        let (kind, port, user, tls) = match seed {
            "mysql" => (
                ConnectionKind::Mysql,
                "3306",
                "app",
                TlsSettings {
                    mode: TlsMode::VerifyFull,
                    ca_file: "/etc/ssl/tablex/ca.pem".into(),
                    client_cert: "/etc/ssl/tablex/client-cert.pem".into(),
                    client_key: "/etc/ssl/tablex/client-key.pem".into(),
                    server_name: "db.example.com".into(),
                },
            ),
            "mongodb" => (
                ConnectionKind::Mongodb,
                "27017",
                "app",
                TlsSettings {
                    mode: TlsMode::VerifyFull,
                    ca_file: "/etc/ssl/tablex/ca.pem".into(),
                    client_cert: "/etc/ssl/tablex/client.pem".into(),
                    ..TlsSettings::default()
                },
            ),
            error => (
                ConnectionKind::Postgres,
                "5432",
                "app",
                if error == "postgres-error" {
                    TlsSettings { mode: TlsMode::VerifyCa, ..TlsSettings::default() }
                } else {
                    TlsSettings {
                        mode: TlsMode::VerifyFull,
                        ca_file: "/etc/ssl/tablex/ca.pem".into(),
                        client_cert: "/etc/ssl/tablex/client-cert.pem".into(),
                        client_key: "/etc/ssl/tablex/client-key.pem".into(),
                        ..TlsSettings::default()
                    }
                },
            ),
        };
        self.kind.set(kind);
        self.apply_kind_placeholders(kind, window, cx);
        for (input, value) in [
            (&self.name, "Orders (TLS)"),
            (&self.host, "db.example.com"),
            (&self.port, port),
            (&self.username, user),
            (&self.database, "orders"),
        ] {
            replace_input(input, value, window, cx);
        }
        self.use_uri.set(false);
        self.tls.fill(&tls, window, cx);
        self.set_step(ConnectionDialogStep::Config, window, cx);
        self.tab.set(ConfigTab::Tls);
    }

    pub fn is_picker(&self) -> bool {
        self.step.get() == ConnectionDialogStep::Picker
    }

    #[cfg(feature = "ui-scenarios")]
    pub fn scenario_id(&self) -> u64 {
        self.scenario_id
    }

    #[cfg(feature = "ui-scenarios")]
    pub fn set_scenario_enabled(&self, enabled: bool) {
        self.scenario_enabled.set(enabled);
    }

    #[cfg(feature = "ui-scenarios")]
    pub fn scenario_state(&self, cx: &App) -> serde_json::Value {
        serde_json::json!({
            "step": if self.is_picker() { "picker" } else { "config" },
            "category": self.picker_category.get().label(),
            "view": format!("{:?}", self.picker_view.get()),
            "kind": kind_label(self.kind.get()),
            "search_length": self.picker_search.read(cx).value().chars().count(),
            "next_enabled": self.picker_selection_is_visible(),
            "use_uri": self.use_uri.get(),
        })
    }

    /// Tells the picker which drivers exist (installed / downloadable).
    pub fn set_driver_availability(&self, drivers: DriverAvailability) {
        *self.drivers.borrow_mut() = drivers;
    }

    /// Tells the Redis form whether the installed driver reaches Sentinels and clusters.
    pub fn set_redis_topology_support(&self, support: Option<bool>) {
        self.redis_topology_support.set(support);
    }

    /// The kind the picker (or the form) has chosen.
    pub fn selected_kind(&self) -> ConnectionKind {
        self.kind.get()
    }

    /// The label of the preset chosen over the kind (Neon over PostgreSQL), if one is.
    pub fn preset_label(&self) -> Option<&'static str> {
        self.preset.get()?;
        connection_picker_catalog::entry_for_choice(self.kind.get(), self.preset.get()).map(|entry| entry.label)
    }

    pub fn picker_selection_is_visible(&self) -> bool {
        let query = self.picker_filter.borrow().trim().to_ascii_lowercase();
        let kind = self.kind.get();
        connection_picker_catalog::entry_for_choice(kind, self.preset.get()).is_some_and(|entry| {
            entry.is_available(&self.drivers.borrow())
                && connection_picker_catalog::matches_query(entry, &query)
                && (!query.is_empty() || entry.category == self.picker_category.get())
        })
    }

    /// The Next button that led here is gone with the picker, and the focus it held with it: the Name field takes
    /// it, so Escape still reaches the dialog.
    pub fn set_step(&self, step: ConnectionDialogStep, window: &mut Window, cx: &mut App) {
        self.step.set(step);
        if step == ConnectionDialogStep::Config {
            self.name.update(cx, |state, cx| state.focus(window, cx));
        }
        cx.refresh_windows();
    }

    pub fn read_form(&self, cx: &App, form: ConnectionFormState) -> ConnectionFormState {
        self.read_form_with(cx, form, false)
    }

    /// [`Self::read_form`] for a save that needs a password in the form (the recovery card's
    /// "Save & Connect"): the saved password in the field counts as the one typed.
    pub fn read_form_keeping_password(&self, cx: &App, form: ConnectionFormState) -> ConnectionFormState {
        self.read_form_with(cx, form, true)
    }

    fn read_form_with(&self, cx: &App, mut form: ConnectionFormState, keep_password: bool) -> ConnectionFormState {
        form.name = self.name.read(cx).value().to_string();
        form.uri = self.unmasked_uri(cx);
        form.password = self.password.read(cx).value().to_string();
        // The saved password still in the field, for the server it was saved for: nothing was
        // typed, so a save leaves the secret alone (the form keeps it, see `to_record_saving`).
        if let Some(saved) = self.saved_password.as_ref().filter(|_| !keep_password) {
            if saved.loaded.borrow().as_deref() == Some(form.password.as_str()) && self.same_server(saved, cx) {
                form.password.clear();
            }
        }
        form.host = self.host.read(cx).value().to_string();
        form.port = self.port.read(cx).value().to_string();
        form.username = self.username.read(cx).value().to_string();
        form.database = self.database.read(cx).value().to_string();
        form.auth_database = self.auth_database.read(cx).value().to_string();
        form.uri_options = self.uri_options.read(cx).value().to_string();
        form.file_path = self.file_path.read(cx).value().to_string();
        form.connect_timeout = self.connect_timeout.read(cx).value().trim().to_string();
        form.ca_cert = self.ca_cert.read(cx).value().to_string();
        form.secure = self.secure.get();
        form.redis_mode = self.redis_mode.get();
        form.redis_master = self.redis_master.read(cx).value().to_string();
        form.redis_nodes = self.redis_nodes.read(cx).value().to_string();
        form.redis_sentinel_user = self.redis_sentinel_user.read(cx).value().to_string();
        form.redis_sentinel_password = self.redis_sentinel_password.read(cx).value().to_string();
        form.firebird_wire_crypt = self.firebird_wire_crypt.get();
        form.firebird_charset = self.firebird_charset.read(cx).value().trim().to_string();
        form.firebird_role = self.firebird_role.read(cx).value().trim().to_string();
        form.cassandra_datacenter = self.cassandra_datacenter.read(cx).value().trim().to_string();
        form.cassandra_request_timeout = self.cassandra_request_timeout.read(cx).value().trim().to_string();
        form.cassandra_consistency = self.cassandra_consistency.get();
        form.cassandra_verify = self.cassandra_verify.get();
        form.search_api_key = self.search_api_key.get();
        form.search_skip_verify = self.search_skip_verify.get();
        form.search_system_indices = self.search_system_indices.get();
        form.kafka_sasl = self.kafka_sasl.get();
        form.kafka_client_cert = self.kafka_client_cert.read(cx).value().trim().to_string();
        form.kafka_client_key = self.kafka_client_key.read(cx).value().trim().to_string();
        form.kafka_show_internal = self.kafka_show_internal.get();
        form.nats_auth = self.nats_auth.get();
        form.nats_creds = self.nats_creds.read(cx).value().trim().to_string();
        form.nats_servers = self.nats_servers.read(cx).value().trim().to_string();
        form.nats_client_cert = self.nats_client_cert.read(cx).value().trim().to_string();
        form.nats_client_key = self.nats_client_key.read(cx).value().trim().to_string();
        form.nats_skip_verify = self.nats_skip_verify.get();
        form.aws_profile = self.aws_profile.read(cx).value().trim().to_string();
        form.aws_endpoint = self.aws_endpoint.read(cx).value().trim().to_string();
        form.aws_session_token = self.aws_session_token.read(cx).value().trim().to_string();
        form.aws_temporary = self.aws_temporary.get();
        form.read_only = self.read_only.get();
        form.tls = self.tls.read(cx);
        form.color_hex = self.color.borrow().clone();
        form.save_password = self.save_password.get();
        form.is_pinned = self.is_pinned.get();
        form.kind = self.kind.get();
        form.preset = self.preset.get();
        form.use_uri = self.use_uri.get();
        form.profile = Some(self.read_profile(cx));
        let mut ssh = self.ssh.read(cx);
        // Files have no network layer; a stale switch must not survive a change of kind.
        let networked = !form.kind.is_file_database();
        // A DynamoDB request is signed for the service's own host name: it goes through no tunnel and no proxy.
        let networked = networked && form.kind != ConnectionKind::Dynamodb;
        ssh.enabled &= networked;
        ssh.proxy.enabled &= networked;
        form.ssh = Some(ssh);
        form.ssh_secrets = self.ssh.read_secrets(cx);
        form
    }

    /// The type and overrides as the dialog shows them. A custom number that
    /// is not a number is kept as NaN, which `ConnectionFormState::validate`
    /// reports.
    pub fn read_profile(&self, cx: &App) -> ConnectionProfile {
        let mut overrides = (*self.initial_overrides).clone();
        for row in self.override_rows.iter() {
            let id = row.descriptor.id;
            overrides.clear(id);
            if !row.custom.get() {
                continue;
            }
            let value = match (&row.descriptor.kind, &row.input) {
                (Kind::Toggle, _) => OverrideValue::Bool(row.toggle.get()),
                (Kind::Number { .. }, Some(input)) => OverrideValue::Number(
                    input.read(cx).value().trim().parse::<f64>().unwrap_or(f64::NAN),
                ),
                (Kind::Zone, _) => match &row.zone {
                    Some(pick) => OverrideValue::Text(pick.zone.borrow().text().into_owned()),
                    None => continue,
                },
                _ => continue,
            };
            overrides.set(id, value);
        }
        overrides.clear(AGENT_ACCESS);
        if self.agent_custom.get() {
            overrides.set(AGENT_ACCESS, OverrideValue::Text(self.agent_level.get().id().to_owned()));
        }
        overrides.clear(AGENT_CHANGES);
        if let Some(id) = self.changes_value.borrow().clone() {
            overrides.set(AGENT_CHANGES, OverrideValue::Text(id));
        }
        overrides.clear(AGENT_PRODUCTION_DATABASES);
        let production = self.production_databases.read(cx).value().trim().to_owned();
        if !production.is_empty() {
            overrides.set(AGENT_PRODUCTION_DATABASES, OverrideValue::Text(production));
        }
        overrides.clear(SESSION_TIME_ZONE);
        let zone = self.session_zone.read(cx).value().trim().to_owned();
        if !zone.is_empty() && engine_connect::records::supports_session_time_zone(self.kind.get()) {
            overrides.set(SESSION_TIME_ZONE, OverrideValue::Text(zone));
        }
        overrides.clear(ONLY_CONNECTION_DATABASE);
        if self.only_database.get() && supports_database_scope(self.kind.get()) {
            overrides.set(ONLY_CONNECTION_DATABASE, OverrideValue::Bool(true));
        }
        ConnectionProfile {
            type_id: self.type_id.borrow().clone(),
            overrides,
        }
    }

    #[cfg(test)]
    pub fn render(&self) -> AnyElement {
        self.render_with_height(px(600.0))
    }

    pub fn render_with_height(&self, height: Pixels) -> AnyElement {
        if self.is_picker() {
            return database_picker(
                Chosen { kind: self.kind.clone(), preset: self.preset.clone() },
                self.picker_search.clone(),
                self.picker_filter.clone(),
                (self.picker_category.clone(), self.picker_view.clone()),
                self.step.clone(),
                self.kind_selected_callback(),
                self.drivers.borrow().clone(),
                height,
            )
            .into_any_element();
        }
        self.render_config(height)
    }

    /// Callback for the picker: refreshes the per-kind placeholders of the
    /// config fields ("Optional, defaults to postgres", URL example, ...).
    fn kind_selected_callback(&self) -> OnKindSelected {
        let inputs = self.clone();
        Rc::new(move |kind, preset, window, cx| inputs.apply_preset(kind, preset, window, cx))
    }

    /// A picker tile is chosen: the placeholders of its kind, and the port, user and database a
    /// new connection to that database starts with. A field the user typed in is kept; one that
    /// still holds another preset's suggestion (or the one of the plain kind) is replaced.
    pub fn apply_preset(&self, kind: ConnectionKind, chosen: Option<&'static Preset>, window: &mut Window, cx: &mut App) {
        self.apply_kind_placeholders(kind, window, cx);
        let suggested = |value: &str, pick: Suggestion| {
            value.is_empty() || preset::PRESETS.iter().any(|preset| pick(preset) == value)
        };
        type Suggestion = fn(&Preset) -> String;
        let fields: [(&Entity<InputState>, Suggestion); 3] = [
            (&self.port, |preset| preset.port.to_string()),
            (&self.username, |preset| preset.user.to_owned()),
            (&self.database, |preset| preset.database.to_owned()),
        ];
        for (input, pick) in fields {
            if suggested(input.read(cx).value().as_ref(), pick) {
                replace_input(input, &chosen.map(pick).unwrap_or_default(), window, cx);
            }
        }
        // A Redis service that takes only TLS (ElastiCache, MemoryDB) starts with Secure on; the other kinds default their own TLS.
        if kind == ConnectionKind::Redis {
            self.secure.set(chosen.is_some_and(|preset| preset.tls));
        }
        // Elasticsearch 8 and OpenSearch answer over HTTPS and ask for a login out of the box: a new connection starts with Secure on.
        if kind == ConnectionKind::Elasticsearch {
            self.secure.set(chosen.is_none_or(|preset| preset.tls));
        }
    }

    /// Capture: chooses the tile `id` the way a click on it does.
    #[cfg(all(test, feature = "bench"))]
    pub fn pick_tile(&self, id: &str, window: &mut Window, cx: &mut App) {
        let entry = connection_picker_catalog::all_entries().iter().find(|entry| entry.id == id).copied().expect("a catalogued tile");
        let kind = entry.kind.expect("a tile of a supported kind");
        self.kind.set(kind);
        self.preset.set(entry.preset());
        self.picker_category.set(entry.category);
        self.apply_preset(kind, entry.preset(), window, cx);
    }

    pub fn apply_kind_placeholders(&self, kind: ConnectionKind, window: &mut Window, cx: &mut App) {
        let (uri, database, port, host) = match kind {
            ConnectionKind::Postgres => (
                "postgresql://user:password@host:port/database",
                t!("connection_dialog.optional_defaults_to_postgres"),
                "5432",
                "localhost",
            ),
            ConnectionKind::Mongodb => (
                "mongodb://user:password@host:port/database",
                t!("connection_dialog.optional"),
                "27017",
                "localhost",
            ),
            ConnectionKind::Clickhouse => (
                "clickhouse://user:password@host:8123/database",
                t!("connection_dialog.optional_defaults_to_default"),
                "8123",
                "localhost",
            ),
            ConnectionKind::Mssql => (
                "sqlserver://user:password@host:1433/database",
                t!("connection_dialog.optional"),
                "1433",
                "localhost",
            ),
            ConnectionKind::Oracle => (
                "oracle://user:password@host:1521/service",
                t!("connection_dialog.optional"),
                "1521",
                "localhost",
            ),
            ConnectionKind::Db2 => (
                "db2://user:password@host:50000/database",
                t!("connection_dialog.optional"),
                "50000",
                "localhost",
            ),
            ConnectionKind::Firebird => (
                "firebird://SYSDBA:password@host:3050/employee",
                t!("connection_dialog.firebird_database_placeholder"),
                "3050",
                "localhost",
            ),
            ConnectionKind::Trino => (
                "trino://user:password@host:8080/catalog/schema",
                t!("connection_dialog.trino_database_placeholder"),
                "8080",
                "localhost",
            ),
            ConnectionKind::Cassandra => (
                "cassandra://user:password@host1:9042,host2:9042/keyspace",
                t!("connection_dialog.cassandra_keyspace_placeholder"),
                "9042",
                "host1, host2",
            ),
            ConnectionKind::Kafka => (
                "kafka://user:password@broker1:9092,broker2:9092/?sasl=scram-sha-256&tls=true",
                t!("connection_dialog.optional"),
                "9092",
                "broker1, broker2",
            ),
            ConnectionKind::Elasticsearch => (
                "elasticsearch://user:password@host:9200/prefix?secure=true",
                t!("connection_dialog.search_prefix_placeholder"),
                "9200",
                "localhost",
            ),
            ConnectionKind::Nats => (
                "nats://user:password@host:4222?servers=host2:4222",
                t!("connection_dialog.nats_database_placeholder"),
                "4222",
                "localhost",
            ),
            ConnectionKind::Dynamodb => (
                "dynamodb://access_key_id:secret_access_key@us-east-1",
                t!("connection_dialog.optional"),
                "",
                "us-east-1",
            ),
            ConnectionKind::Redis => (
                "redis://user:password@host:6379/0",
                t!("connection_dialog.database_index_defaults_to_0"),
                "6379",
                "localhost",
            ),
            _ => ("", t!("connection_dialog.optional"), "", "localhost"),
        };
        let set = |input: &Entity<InputState>, text: gpui::SharedString, window: &mut Window, cx: &mut App| {
            input.update(cx, |state, cx| state.set_placeholder(text, window, cx));
        };
        set(&self.uri, uri.into(), window, cx);
        set(&self.database, database.into(), window, cx);
        set(&self.port, port.into(), window, cx);
        set(&self.host, host.into(), window, cx);
        set(&self.auth_database, t!("connection_dialog.optional_often_admin").into(), window, cx);
        set(&self.username, if kind == ConnectionKind::Firebird { t!("connection_dialog.firebird_user_placeholder").into() } else { "".into() }, window, cx);
        set(
            &self.uri_options,
            match kind {
                ConnectionKind::Postgres => "application_name=tablex",
                ConnectionKind::Clickhouse => "max_execution_time=30&async_insert=1",
                ConnectionKind::Trino => "query_max_run_time=5m",
                ConnectionKind::Cassandra => "page_size=500",
                ConnectionKind::Kafka => "client_id=tablex",
                ConnectionKind::Elasticsearch => "system_indices=true",
                _ => "",
            }
            .into(),
            window,
            cx,
        );
        set(&self.ca_cert, t!("connection_dialog.optional_pem_file").into(), window, cx);
        self.tls.sync_kind(window, cx);
        cx.refresh_windows();
    }

    /// The footer of the picker: the chosen database while its tile is on screen (or matches the
    /// search), else a hint to choose one, so "Selected" never names a kind the user cannot see
    /// (Next is disabled then, see `picker_selection_is_visible`).
    pub fn picker_footer(&self) -> AnyElement {
        let footer = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .min_w(px(0.0))
            .text_size(px(13.0))
            .text_color(theme::text_muted());
        if !self.picker_selection_is_visible() {
            return footer
                .debug_selector(|| "connection-picker-hint".into())
                .child(div().truncate().child(t!("connection_dialog.choose_a_database").into_owned()))
                .into_any_element();
        }
        let kind = self.kind.get();
        let status = (!kind.is_supported()).then_some(" · Not supported");
        footer
            .debug_selector(|| "connection-picker-selected".into())
            .child(chosen_logo(kind, self.preset.get(), 18.0))
            .child(div().truncate().child(
                t!(
                    "connection_dialog.selected",
                    kind = self.preset.get().map_or_else(|| kind_label(kind), |preset| preset.label),
                    status = status.unwrap_or_default()
                )
                .into_owned(),
            ))
            .into_any_element()
    }

    fn render_config(&self, height: Pixels) -> AnyElement {
        let kind = self.kind.get();
        let tabs = ConfigTab::for_kind(kind);
        let active = if tabs.contains(&self.tab.get()) {
            self.tab.get()
        } else {
            ConfigTab::Connection
        };
        let tab_bar = TabBar::new("connection-config-tabs")
            .segmented()
            .selected_index(tabs.iter().position(|tab| *tab == active).unwrap_or(0))
            .on_click({
                let tab = self.tab.clone();
                let tabs = tabs.clone();
                let scroll = self.body_scroll.clone();
                move |index, _, cx| {
                    if let Some(next) = tabs.get(*index) {
                        tab.set(*next);
                        scroll.set_offset(gpui::point(px(0.0), px(0.0)));
                        cx.refresh_windows();
                    }
                }
            })
            .children(tabs.iter().map(|tab| {
                let selector = tab.selector();
                Tab::new()
                    .label(tab.label())
                    .debug_selector(move || selector.into())
            }));
        let content = match active {
            ConfigTab::Connection => self.connection_tab(kind),
            ConfigTab::Tls => self.tls.render(self.use_uri.get()),
            ConfigTab::Tunnel => self.tunnel_tab(),
            ConfigTab::Advanced => self.advanced_tab(kind),
            ConfigTab::Overrides => self.overrides_tab(),
        };
        let body = crate::ui::scroll_area(
            "connection-config-scroll",
            &self.body_scroll,
            div()
                .debug_selector(|| "connection-config-content".into())
                .flex()
                .flex_col()
                .gap(px(14.0))
                .pt(px(14.0))
                .pb(px(12.0))
                .pr(crate::ui::SCROLLBAR_GUTTER)
                .when_some(self.not_installed_note(kind), |this, note| this.child(note))
                .child(content),
        )
        .debug_selector(|| "connection-config-body".into());
        div()
            .debug_selector(|| "connection-config".into())
            .h(height)
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(
                div()
                    .debug_selector(|| "connection-config-tab-bar".into())
                    .flex_shrink_0()
                    .child(tab_bar),
            )
            .child(body)
            .into_any_element()
    }

    /// A muted line at the top of the form when the kind's driver is not installed yet: it is
    /// installed when the user tests or saves.
    fn not_installed_note(&self, kind: ConnectionKind) -> Option<impl IntoElement> {
        let entry = connection_picker_catalog::entry_for_choice(kind, self.preset.get())?;
        let driver = not_installed_driver(entry, &self.drivers.borrow())?;
        Some(
            div()
                .debug_selector(|| "connection-form-driver-not-installed".into())
                .text_size(px(12.0))
                .text_color(theme::text_muted())
                .child(t!("connection_dialog.driver_not_installed_form_note", driver = driver)),
        )
    }

    fn connection_tab(&self, kind: ConnectionKind) -> AnyElement {
        let mut body = div().flex().flex_col().gap(px(14.0));
        if !kind.is_file_database() {
            // The eye is the one of the Password field; Copy / Cut never carry the mask out.
            let revealed = self.url_revealed.get();
            let inputs_for_eye = self.clone();
            let eye = Button::new("url-reveal-password")
                .debug_selector(|| "connection-config-url-reveal".into())
                .icon(if revealed { IconName::EyeOff } else { IconName::Eye })
                .xsmall()
                .text()
                .tab_stop(false)
                .tooltip(if revealed {
                    t!("connection_dialog.hide_the_password_in_the_url")
                } else {
                    t!("connection_dialog.show_the_password_in_the_url")
                })
                .on_click(move |_, window, cx| inputs_for_eye.toggle_url_reveal(window, cx));
            let (uri_for_copy, revealed_for_copy) = (self.uri.clone(), self.url_revealed.clone());
            let (uri_for_cut, revealed_for_cut) = (self.uri.clone(), self.url_revealed.clone());
            let url_control = div()
                .min_w(px(0.0))
                .capture_action(move |_: &gpui_component::input::Copy, window, cx| {
                    copy_url_selection(&uri_for_copy, &revealed_for_copy, false, window, cx)
                })
                .capture_action(move |_: &gpui_component::input::Cut, window, cx| {
                    copy_url_selection(&uri_for_cut, &revealed_for_cut, true, window, cx)
                })
                .child(Input::new(&self.uri).appearance(true).suffix(eye));
            let url_error = self.url_error.borrow().clone();
            body = body.child(config_row(
                t!("connection_dialog.url"),
                "connection-config-url",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(url_control)
                    .children(url_error.map(|error| {
                        div()
                            .debug_selector(|| "connection-config-url-error".into())
                            .text_size(px(11.0))
                            .text_color(theme::danger())
                            .child(error)
                    })),
            ));
        }
        body = body.child(config_row(
            t!("settings.types.name"),
            "connection-config-name",
            Input::new(&self.name).appearance(true),
        ));
        body = body.child(config_row(
            t!("connection_dialog.type"),
            "connection-config-type",
            config_type_selector(
                (kind, self.preset.get()),
                self.step.clone(),
                #[cfg(feature = "ui-scenarios")]
                self.scenario_id(),
                #[cfg(not(feature = "ui-scenarios"))]
                0,
                #[cfg(feature = "ui-scenarios")]
                self.scenario_enabled.get(),
                #[cfg(not(feature = "ui-scenarios"))]
                false,
            ),
        ));
        if let Some(note) = self.preset.get().and_then(preset_note) {
            body = body.child(
                div()
                    .debug_selector(|| "connection-config-preset-note".into())
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(note),
            );
        }
        body = body.child(config_row(
            t!("connection_dialog.environment"),
            "connection-config-environment",
            self.environment_control(),
        ));
        body = body.child(config_row(
            t!("settings.types.color"),
            "connection-config-color",
            self.color_swatches(),
        ));
        if kind.is_file_database() {
            body = body.child(self.sqlite_file_row());
            if kind == ConnectionKind::Duckdb {
                body = body.child(self.duckdb_file_options_row());
            }
        } else if self.use_uri.get() {
            body = body.child(
                div()
                    .debug_selector(|| "connection-config-cluster-url".into())
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(t!("connection_dialog.cluster_url_note")),
            );
            body = body.child(self.password_rows());
        } else {
            body = body.child(self.network_rows(kind));
        }
        body.into_any_element()
    }

    fn network_rows(&self, kind: ConnectionKind) -> AnyElement {
        // A region instead of a host and port, one database, and no URL params the driver would take.
        if kind == ConnectionKind::Dynamodb {
            return self.dynamodb_rows();
        }
        let mut fields = div().flex().flex_col().gap(px(14.0));
        let host_and_port = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(Input::new(&self.host).appearance(true)),
            )
            .child(
                div()
                    .debug_selector(|| "connection-config-port".into())
                    .w(px(130.0))
                    .flex_shrink_0()
                    .child(NumberInput::new(&self.port)),
            );
        if kind == ConnectionKind::Redis {
            fields = fields.child(self.redis_mode_rows());
        }
        fields = fields.child(config_row(t!("connection_dialog.host"), "connection-config-host", host_and_port));
        if kind == ConnectionKind::Redis && self.redis_mode.get() != RedisMode::Standalone {
            fields = fields.child(self.redis_node_rows());
        }
        if kind == ConnectionKind::Elasticsearch {
            fields = fields.child(self.search_rows());
        } else if kind == ConnectionKind::Nats {
            fields = fields.child(self.nats_rows());
        } else if ConnectionFormState::has_secure_switch(kind) {
            fields = fields.child(self.clickhouse_tls_rows(kind));
        }
        if kind == ConnectionKind::Cassandra {
            fields = fields.child(self.cassandra_rows());
        }
        if kind == ConnectionKind::Kafka {
            fields = fields.child(self.kafka_rows());
        }
        if kind == ConnectionKind::Redis {
            fields = fields.child(self.redis_tls_rows());
        }
        // An API key is the whole login: no user. NATS: a user only with a user name and a password.
        if !(kind == ConnectionKind::Elasticsearch && self.search_api_key.get()) && !(kind == ConnectionKind::Nats && self.nats_auth.get() != NatsAuth::Password) {
            fields = fields.child(config_row(
                t!("connection_dialog.user"),
                "connection-config-username",
                Input::new(&self.username).appearance(true),
            ));
        }
        // A NATS login with no secret (none, a credentials file) has no password row.
        if !(kind == ConnectionKind::Nats && !self.nats_auth.get().has_secret()) {
            fields = fields.child(self.password_rows());
        }
        // A Kafka cluster has no database, and a NATS server has no database or prefix: nothing to put in the last row.
        let database_row = !matches!(kind, ConnectionKind::Kafka | ConnectionKind::Nats);
        if database_row {
            fields = fields.child(config_row(
                match kind {
                    ConnectionKind::Trino => t!("connection_dialog.trino_catalog"),
                    ConnectionKind::Cassandra => t!("connection_dialog.cassandra_keyspace"),
                    ConnectionKind::Elasticsearch => t!("connection_dialog.search_prefix"),
                    _ => t!("connection_dialog.database"),
                },
                "connection-config-database",
                Input::new(&self.database).appearance(true),
            ));
        }
        if kind == ConnectionKind::Firebird {
            fields = fields.child(self.firebird_rows());
        }
        if supports_database_scope(kind) {
            fields = fields.child(self.only_database_row());
        }
        if kind == ConnectionKind::Mongodb {
            fields = fields.child(config_row(
                t!("connection_dialog.auth_db"),
                "connection-config-auth-database",
                Input::new(&self.auth_database).appearance(true),
            ));
        }
        fields = fields.child(config_row(
            match kind {
                ConnectionKind::Clickhouse => t!("connection_dialog.settings"),
                ConnectionKind::Trino => t!("connection_dialog.trino_session_properties"),
                _ => t!("connection_dialog.url_params"),
            },
            "connection-config-uri-options",
            Input::new(&self.uri_options).appearance(true),
        ));
        fields.into_any_element()
    }

    /// "Show only the connection's database": the navigator lists the database named above and
    /// no other of the server (a server's other databases may belong to other users).
    fn only_database_row(&self) -> AnyElement {
        let only_database = Checkbox::new("only-connection-database")
            .label(ts!("connection_dialog.show_only_the_connection_s_database"))
            .checked(self.only_database.get())
            .on_click({
                let (only, touched) = (self.only_database.clone(), self.only_database_touched.clone());
                move |checked, _, cx| {
                    only.set(*checked);
                    touched.set(true);
                    cx.refresh_windows();
                }
            });
        div()
            .debug_selector(|| "connection-config-only-database".into())
            .flex()
            .flex_col()
            .gap(px(4.0))
            .pl(px(LABEL_WIDTH + 12.0))
            .child(only_database)
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(t!("connection_dialog.without_a_database_named_above_every_database_is")),
            )
            .into_any_element()
    }

    /// ClickHouse and Trino: the HTTPS toggle (it moves a default port between 8123 and 8443, 8080 and
    /// 8443) and the optional CA certificate file.
    fn clickhouse_tls_rows(&self, kind: ConnectionKind) -> AnyElement {
        let secure = Checkbox::new(if kind == ConnectionKind::Trino { "trino-secure" } else { "clickhouse-secure" })
            .label(ts!("connection_dialog.use_https_tls"))
            .checked(self.secure.get())
            .on_click({
                let inputs = self.clone();
                move |checked, window, cx| {
                    inputs.secure.set(*checked);
                    let port = inputs.port.read(cx).value().to_string();
                    let next = if kind == ConnectionKind::Trino {
                        ConnectionFormState::trino_port_for_secure(&port, *checked)
                    } else {
                        ConnectionFormState::clickhouse_port_for_secure(&port, *checked)
                    };
                    if let Some(next) = next {
                        replace_input(&inputs.port, next, window, cx);
                    }
                    inputs.sync_url_from_fields(window, cx);
                    cx.refresh_windows();
                }
            });
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(config_row(t!("connection_dialog.secure"), "connection-config-secure", secure))
            .child(config_row(
                t!("connection_dialog.ca_cert"),
                "connection-config-ca-cert",
                Input::new(&self.ca_cert).appearance(true),
            ))
            .into_any_element()
    }

    /// Elasticsearch and OpenSearch: HTTPS (a switch, whether the certificate is checked, an optional CA file), how the connection logs in
    /// (a user and password, or an API key) and whether the system indices are listed.
    fn search_rows(&self) -> AnyElement {
        let toggle = |id: &'static str, label: gpui::SharedString, cell: Rc<Cell<bool>>| {
            let inputs = self.clone();
            Checkbox::new(id).label(label).checked(cell.get()).on_click(move |checked, window, cx| {
                cell.set(*checked);
                inputs.sync_url_from_fields(window, cx);
                cx.refresh_windows();
            })
        };
        let secure = toggle("search-secure", ts!("connection_dialog.search_use_https"), self.secure.clone());
        let mut rows = div().flex().flex_col().gap(px(14.0)).child(config_row(t!("connection_dialog.secure"), "connection-config-secure", secure));
        if self.secure.get() {
            let verify = Checkbox::new("search-verify")
                .label(ts!("connection_dialog.search_check_certificate"))
                .checked(!self.search_skip_verify.get())
                .on_click({
                    let inputs = self.clone();
                    move |checked, window, cx| {
                        inputs.search_skip_verify.set(!*checked);
                        inputs.sync_url_from_fields(window, cx);
                        cx.refresh_windows();
                    }
                });
            rows = rows.child(config_row(t!("connection_dialog.search_certificate"), "connection-config-search-verify", verify));
            if !self.search_skip_verify.get() {
                rows = rows.child(config_row(t!("connection_dialog.ca_cert"), "connection-config-ca-cert", Input::new(&self.ca_cert).appearance(true)));
            }
        }
        let login = Checkbox::new("search-api-key")
            .label(ts!("connection_dialog.search_use_api_key"))
            .checked(self.search_api_key.get())
            .on_click({
                let inputs = self.clone();
                move |checked, window, cx| {
                    inputs.search_api_key.set(*checked);
                    inputs.sync_url_from_fields(window, cx);
                    cx.refresh_windows();
                }
            });
        rows = rows.child(config_row(t!("connection_dialog.search_login"), "connection-config-search-api-key", login));
        rows.child(config_row(
            t!("connection_dialog.search_system_indices"),
            "connection-config-search-system-indices",
            toggle("search-system-indices", ts!("connection_dialog.search_show_system_indices"), self.search_system_indices.clone()),
        ))
        .into_any_element()
    }

    /// NATS: how the connection logs in (the user, the secret and the credentials file below depend on it), the other servers of the
    /// cluster, and TLS (a switch, whether the certificate is checked, an optional CA file and a client certificate with its key).
    fn nats_rows(&self) -> AnyElement {
        let mut rows = div().flex().flex_col().gap(px(14.0)).child(config_row(
            t!("connection_dialog.nats_login"),
            "connection-config-nats-auth",
            div().debug_selector(|| "connection-config-nats-auth-select".into()).w(px(260.0)).child(Select::new(&self.nats_auth_select)),
        ));
        if self.nats_auth.get() == NatsAuth::Credentials {
            rows = rows.child(config_row(t!("connection_dialog.nats_creds"), "connection-config-nats-creds", Input::new(&self.nats_creds).appearance(true)));
        }
        rows = rows.child(config_row(t!("connection_dialog.nats_servers"), "connection-config-nats-servers", Input::new(&self.nats_servers).appearance(true)));
        let tls = Checkbox::new("nats-secure")
            .label(ts!("connection_dialog.nats_use_tls"))
            .checked(self.secure.get())
            .on_click({
                let inputs = self.clone();
                move |checked, window, cx| {
                    inputs.secure.set(*checked);
                    inputs.sync_url_from_fields(window, cx);
                    cx.refresh_windows();
                }
            });
        rows = rows.child(config_row(t!("connection_dialog.secure"), "connection-config-secure", tls));
        if self.secure.get() {
            let verify = Checkbox::new("nats-verify")
                .label(ts!("connection_dialog.search_check_certificate"))
                .checked(!self.nats_skip_verify.get())
                .on_click({
                    let inputs = self.clone();
                    move |checked, window, cx| {
                        inputs.nats_skip_verify.set(!*checked);
                        inputs.sync_url_from_fields(window, cx);
                        cx.refresh_windows();
                    }
                });
            rows = rows.child(config_row(t!("connection_dialog.search_certificate"), "connection-config-nats-verify", verify));
            if !self.nats_skip_verify.get() {
                rows = rows.child(config_row(t!("connection_dialog.ca_cert"), "connection-config-ca-cert", Input::new(&self.ca_cert).appearance(true)));
            }
            rows = rows
                .child(config_row(t!("connection_dialog.nats_client_cert"), "connection-config-nats-client-cert", Input::new(&self.nats_client_cert).appearance(true)))
                .child(config_row(t!("connection_dialog.nats_client_key"), "connection-config-nats-client-key", Input::new(&self.nats_client_key).appearance(true)));
        }
        rows.into_any_element()
    }

    /// Cassandra and ScyllaDB: the local datacenter, the consistency level, TLS (a switch, how far the certificate is checked and an
    /// optional CA file) and the request timeout. The host above is a list of contact points.
    fn cassandra_rows(&self) -> AnyElement {
        let note = |selector: &'static str, text: String| {
            div()
                .debug_selector(move || selector.into())
                .pl(px(LABEL_WIDTH + 12.0))
                .text_size(px(11.0))
                .text_color(theme::text_muted())
                .child(text)
        };
        let tls = Checkbox::new("cassandra-tls")
            .label(ts!("connection_dialog.cassandra_use_tls"))
            .checked(self.secure.get())
            .on_click({
                let inputs = self.clone();
                move |checked, window, cx| {
                    inputs.secure.set(*checked);
                    inputs.sync_url_from_fields(window, cx);
                    cx.refresh_windows();
                }
            });
        let mut rows = div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(note("connection-config-cassandra-hosts-hint", t!("connection_dialog.cassandra_hosts_hint").into_owned()))
            .child(config_row(
                t!("connection_dialog.cassandra_datacenter"),
                "connection-config-cassandra-datacenter",
                Input::new(&self.cassandra_datacenter).appearance(true),
            ))
            .child(config_row(
                t!("connection_dialog.cassandra_consistency"),
                "connection-config-cassandra-consistency",
                div().debug_selector(|| "connection-config-cassandra-consistency-select".into()).w(px(220.0)).child(Select::new(&self.cassandra_consistency_select)),
            ))
            .child(config_row(t!("connection_dialog.secure"), "connection-config-secure", tls));
        if self.secure.get() {
            rows = rows
                .child(config_row(
                    t!("connection_dialog.cassandra_tls_check"),
                    "connection-config-cassandra-tls-verify",
                    div().debug_selector(|| "connection-config-cassandra-tls-verify-select".into()).w(px(260.0)).child(Select::new(&self.cassandra_verify_select)),
                ))
                .child(config_row(
                    t!("connection_dialog.ca_cert"),
                    "connection-config-ca-cert",
                    Input::new(&self.ca_cert).appearance(true),
                ));
        }
        rows.child(config_row(
            t!("connection_dialog.cassandra_request_timeout"),
            "connection-config-cassandra-request-timeout",
            Input::new(&self.cassandra_request_timeout).appearance(true),
        ))
        .into_any_element()
    }

    /// Kafka: how the connection signs in (the SASL mechanism: the user and password above are its credentials), TLS (a switch, how far
    /// the certificate is checked, a CA file and the files of a client certificate), whether the internal topics are listed and the
    /// request timeout. The host above is a list of bootstrap servers.
    fn kafka_rows(&self) -> AnyElement {
        let note = |selector: &'static str, text: String| {
            div()
                .debug_selector(move || selector.into())
                .pl(px(LABEL_WIDTH + 12.0))
                .text_size(px(11.0))
                .text_color(theme::text_muted())
                .child(text)
        };
        let tls = Checkbox::new("kafka-tls")
            .label(ts!("connection_dialog.cassandra_use_tls"))
            .checked(self.secure.get())
            .on_click({
                let inputs = self.clone();
                move |checked, window, cx| {
                    inputs.secure.set(*checked);
                    inputs.sync_url_from_fields(window, cx);
                    cx.refresh_windows();
                }
            });
        let internal = Checkbox::new("kafka-show-internal")
            .label(ts!("connection_dialog.kafka_show_internal_label"))
            .checked(self.kafka_show_internal.get())
            .on_click({
                let inputs = self.clone();
                move |checked, window, cx| {
                    inputs.kafka_show_internal.set(*checked);
                    inputs.sync_url_from_fields(window, cx);
                    cx.refresh_windows();
                }
            });
        let mut rows = div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(note("connection-config-kafka-hosts-hint", t!("connection_dialog.kafka_hosts_hint").into_owned()))
            .child(config_row(
                t!("connection_dialog.kafka_sasl"),
                "connection-config-kafka-sasl",
                div().debug_selector(|| "connection-config-kafka-sasl-select".into()).w(px(220.0)).child(Select::new(&self.kafka_sasl_select)),
            ))
            .child(config_row(t!("connection_dialog.secure"), "connection-config-secure", tls));
        if self.secure.get() {
            rows = rows
                .child(config_row(
                    t!("connection_dialog.cassandra_tls_check"),
                    "connection-config-kafka-tls-verify",
                    div().debug_selector(|| "connection-config-kafka-tls-verify-select".into()).w(px(260.0)).child(Select::new(&self.cassandra_verify_select)),
                ))
                .child(config_row(t!("connection_dialog.ca_cert"), "connection-config-ca-cert", Input::new(&self.ca_cert).appearance(true)))
                .child(config_row(t!("connection_dialog.kafka_client_cert"), "connection-config-kafka-client-cert", Input::new(&self.kafka_client_cert).appearance(true)))
                .child(config_row(t!("connection_dialog.kafka_client_key"), "connection-config-kafka-client-key", Input::new(&self.kafka_client_key).appearance(true)));
        }
        rows.child(config_row(t!("connection_dialog.kafka_internal_topics"), "connection-config-kafka-internal", internal))
            .child(config_row(
                t!("connection_dialog.cassandra_request_timeout"),
                "connection-config-kafka-request-timeout",
                Input::new(&self.cassandra_request_timeout).appearance(true),
            ))
            .into_any_element()
    }

    /// Firebird: what the database field takes (a path of the server or an alias), the character set, the SQL role and the wire
    /// encryption.
    fn firebird_rows(&self) -> AnyElement {
        let note = |selector: &'static str, text: String| {
            div()
                .debug_selector(move || selector.into())
                .pl(px(LABEL_WIDTH + 12.0))
                .text_size(px(11.0))
                .text_color(theme::text_muted())
                .child(text)
        };
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(note("connection-config-firebird-database-hint", t!("connection_dialog.firebird_database_hint").into_owned()))
            .child(config_row(
                t!("connection_dialog.firebird_charset"),
                "connection-config-firebird-charset",
                Input::new(&self.firebird_charset).appearance(true),
            ))
            .child(config_row(
                t!("connection_dialog.firebird_role"),
                "connection-config-firebird-role",
                Input::new(&self.firebird_role).appearance(true),
            ))
            .child(config_row(
                t!("connection_dialog.firebird_wire_crypt"),
                "connection-config-firebird-wire-crypt",
                div().debug_selector(|| "connection-config-firebird-wire-crypt-select".into()).w(px(220.0)).child(Select::new(&self.firebird_wire_crypt_select)),
            ))
            .child(note("connection-config-firebird-wire-crypt-note", t!("connection_dialog.firebird_wire_crypt_note").into_owned()))
            .into_any_element()
    }

    /// Redis: how the connection reaches its servers.
    fn redis_mode_rows(&self) -> AnyElement {
        let select = config_row(
            t!("connection_dialog.redis_mode"),
            "connection-config-redis-mode",
            div().debug_selector(|| "connection-config-redis-mode-select".into()).w(px(220.0)).child(Select::new(&self.redis_mode_select)),
        );
        // A driver from before Sentinels and clusters opens the first node as a single server: say so as soon as one is picked.
        let note = (self.redis_mode.get() != RedisMode::Standalone && self.redis_topology_support.get() == Some(false)).then(|| {
            div()
                .debug_selector(|| "connection-config-redis-driver-note".into())
                .pl(px(LABEL_WIDTH + 12.0))
                .text_size(px(12.0))
                .text_color(theme::warning())
                .child(t!("connection_dialog.redis_driver_too_old"))
        });
        div().flex().flex_col().gap(px(4.0)).child(select).children(note).into_any_element()
    }

    /// Redis Sentinels and clusters: the nodes besides the host above, the master's name and the Sentinels' own login.
    fn redis_node_rows(&self) -> AnyElement {
        let sentinel = self.redis_mode.get() == RedisMode::Sentinel;
        let mut rows = div().flex().flex_col().gap(px(8.0));
        if sentinel {
            rows = rows.child(config_row(
                t!("connection_dialog.redis_master"),
                "connection-config-redis-master",
                Input::new(&self.redis_master).appearance(true),
            ));
        }
        rows = rows.child(config_row(
            if sentinel { t!("connection_dialog.redis_other_sentinels") } else { t!("connection_dialog.redis_other_nodes") },
            "connection-config-redis-nodes",
            Input::new(&self.redis_nodes).appearance(true),
        ));
        if sentinel {
            rows = rows
                .child(config_row(
                    t!("connection_dialog.redis_sentinel_user"),
                    "connection-config-redis-sentinel-user",
                    Input::new(&self.redis_sentinel_user).appearance(true),
                ))
                .child(config_row(
                    t!("connection_dialog.redis_sentinel_password"),
                    "connection-config-redis-sentinel-password",
                    Input::new(&self.redis_sentinel_password).mask_toggle().appearance(true),
                ));
        }
        rows.into_any_element()
    }

    /// Redis: the TLS toggle (`rediss://`); a default port stays 6379.
    fn redis_tls_rows(&self) -> AnyElement {
        let secure = Checkbox::new("redis-secure")
            .label(ts!("connection_dialog.use_tls_rediss"))
            .checked(self.secure.get())
            .on_click({
                let inputs = self.clone();
                move |checked, window, cx| {
                    inputs.secure.set(*checked);
                    inputs.sync_url_from_fields(window, cx);
                    cx.refresh_windows();
                }
            });
        config_row(t!("connection_dialog.secure"), "connection-config-secure", secure)
    }

    /// Password (eye toggle inside the input) plus the Save-password checkbox
    /// with its help tooltip.
    fn password_rows(&self) -> AnyElement {
        let save_password = Checkbox::new("save-password")
            .label(ts!("connection_dialog.save_password"))
            .checked(self.save_password.get() && engine_connect::key_home::passwords_saved())
            .disabled(!engine_connect::key_home::passwords_saved())
            .on_click({
                let save_password = self.save_password.clone();
                move |checked, _, cx| {
                    save_password.set(*checked);
                    cx.refresh_windows();
                }
            });
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(config_row(
                if self.kind.get() == ConnectionKind::Elasticsearch && self.search_api_key.get() {
                    t!("connection_dialog.search_api_key")
                } else if self.kind.get() == ConnectionKind::Nats && self.nats_auth.get() == NatsAuth::Token {
                    t!("connection_dialog.nats_token")
                } else if self.kind.get() == ConnectionKind::Dynamodb {
                    t!("connection_dialog.dynamodb_secret_key")
                } else if self.kind.get() == ConnectionKind::Nats && self.nats_auth.get() == NatsAuth::NKey {
                    t!("connection_dialog.nats_seed")
                } else {
                    t!("connection_dialog.password")
                },
                "connection-config-password",
                Input::new(&self.password).mask_toggle().appearance(true),
            ))
            .child(
                div()
                    .debug_selector(|| "connection-config-save-password".into())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .pl(px(LABEL_WIDTH + 12.0))
                    .child(save_password)
                    .child(
                        div()
                            .id("connection-save-password-help")
                            .debug_selector(|| "connection-save-password-help".into())
                            .flex()
                            .items_center()
                            .child(
                                Icon::empty()
                                    .path("icons/circle-help.svg")
                                    .size(px(14.0))
                                    .text_color(theme::text_muted()),
                            )
                            .tooltip(|window, cx| {
                                gpui_component::tooltip::Tooltip::new(format!(
                                    "The password is stored in the {}, so you won't need \
                                     to enter it again.",
                                    crate::platform::CREDENTIAL_STORE_LABEL
                                ))
                                .build(window, cx)
                            }),
                    ),
            )
            .children(self.saved_password.as_ref().filter(|saved| saved.read_failed.get()).map(|_| {
                div()
                    .debug_selector(|| "connection-config-saved-password-error".into())
                    .pl(px(LABEL_WIDTH + 12.0))
                    .text_size(px(11.0))
                    .text_color(theme::danger())
                    .child(t!("connection_dialog.saved_password_unreadable"))
            }))
            .into_any_element()
    }

    /// DuckDB: open the file read-only, or work in memory (the file path `:memory:`).
    fn duckdb_file_options_row(&self) -> AnyElement {
        let read_only = Checkbox::new("duckdb-read-only")
            .label(ts!("connection_dialog.open_read_only"))
            .checked(self.read_only.get())
            .on_click({
                let inputs = self.clone();
                move |checked, _, cx| {
                    inputs.read_only.set(*checked);
                    cx.refresh_windows();
                }
            });
        let in_memory = Button::new("duckdb-in-memory")
            .debug_selector(|| "duckdb-in-memory".into())
            .label(t!("connection_dialog.in_memory"))
            .outline()
            .tooltip(t!("connection_dialog.in_memory_hint"))
            .on_click({
                let inputs = self.clone();
                move |_, window, cx| {
                    replace_input(&inputs.file_path, ":memory:", window, cx);
                    inputs.read_only.set(false);
                    cx.refresh_windows();
                }
            });
        config_row(
            t!("connection_dialog.options"),
            "connection-config-duckdb-options",
            div().flex().items_center().gap(px(12.0)).child(read_only).child(in_memory),
        )
    }

    fn sqlite_file_row(&self) -> AnyElement {
        let file = self.file_path.clone();
        let new_file = self.file_path.clone();
        let kind = self.kind.get();
        config_row(
            t!("connection_dialog.file_path"),
            "connection-config-file",
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(Input::new(&self.file_path).appearance(true)),
                )
                .child(
                    Button::new("connection-browse-file")
                        .debug_selector(|| "connection-browse-file".into())
                        .icon(Icon::empty().path("icons/folder-open.svg").size(px(14.0)))
                        .outline()
                        .w(px(32.0))
                        .h(px(32.0))
                        .tooltip(t!("connection_dialog.choose_a_database_file"))
                        .on_click(move |_, window, cx| {
                            let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
                                files: true,
                                directories: false,
                                multiple: false,
                                prompt: None,
                            });
                            let file = file.clone();
                            window
                                .spawn(cx, async move |cx| {
                                    if let Ok(Ok(Some(paths))) = picked.await {
                                        if let Some(path) = paths.first() {
                                            let text = path.display().to_string();
                                            let _ = cx.update(|window, cx| {
                                                replace_input(&file, &text, window, cx)
                                            });
                                        }
                                    }
                                })
                                .detach();
                        }),
                )
                .child(
                    // The open dialog cannot name a file that does not exist yet (Windows answers
                    // "file not found"); the drivers create the file on connect.
                    Button::new("connection-new-file")
                        .debug_selector(|| "connection-new-file".into())
                        .label(t!("connection_dialog.new_database_file"))
                        .outline()
                        .h(px(32.0))
                        .tooltip(t!("connection_dialog.create_a_new_database_file"))
                        .on_click(move |_, window, cx| {
                            let new_file = new_file.clone();
                            let picked = crate::platform::prompt_for_new_path(
                                cx,
                                &crate::platform::save_dialog_dir(),
                                new_file_name(kind),
                            );
                            window
                                .spawn(cx, async move |cx| {
                                    if let Ok(Ok(Some(path))) = picked.await {
                                        let text = path.display().to_string();
                                        let _ = cx.update(|window, cx| {
                                            replace_input(&new_file, &text, window, cx)
                                        });
                                    }
                                })
                                .detach();
                        }),
                ),
        )
    }

    fn color_swatches(&self) -> AnyElement {
        let current = self.color.borrow().clone();
        let selected_value = current.clone().unwrap_or_default();
        let custom_selected = !selected_value.is_empty() && !is_preset_color(&selected_value);
        let mut row = div().flex().items_center().gap(px(8.0)).h(px(32.0));
        for (index, (value, name)) in COLOR_SWATCHES.iter().enumerate() {
            let is_selected = selected_value == *value;
            let swatch_color = parse_swatch(value);
            let color = self.color.clone();
            let value = *value;
            row = row.child(
                div()
                    .id(("connection-color", index))
                    .debug_selector(move || format!("connection-color-{index}"))
                    .size(px(24.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .cursor_pointer()
                    .border_1()
                    .when(swatch_color.is_none(), |this| this.border_dashed())
                    .border_color(theme::border())
                    .when_some(swatch_color, |this, rgb| this.bg(rgb))
                    .when(is_selected, |this| {
                        this.border_2().border_color(theme::text())
                    })
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(gpui::SharedString::from(crate::i18n::lookup(name))).build(window, cx)
                    })
                    .on_click(move |_, _, cx| {
                        *color.borrow_mut() = Some(value.to_string());
                        cx.refresh_windows();
                    }),
            );
        }
        let custom = Popover::new("connection-custom-color")
            .trigger(
                Button::new("connection-custom-color-button")
                    .debug_selector(|| "connection-custom-color".into())
                    .icon(Icon::empty().path("icons/pipette.svg").size(px(13.0)))
                    .size(px(24.0))
                    .p(px(0.0))
                    .rounded_full()
                    .outline()
                    .when(!custom_selected, |this| this.border_dashed())
                    .when(custom_selected, |this| {
                        this.bg(parse_swatch(&selected_value).unwrap_or(gpui::rgb(0x888888)))
                    })
                    .tooltip(t!("connection_dialog.custom_color")),
            )
            .p(px(8.0))
            .child(
                div()
                    .w(px(150.0))
                    .child(Input::new(&self.custom_color).appearance(true)),
            );
        row.child(custom).into_any_element()
    }

    fn tunnel_tab(&self) -> AnyElement {
        self.ssh.render(self.saved.get())
    }

    fn advanced_tab(&self, kind: ConnectionKind) -> AnyElement {
        let timeout_supported = matches!(kind, ConnectionKind::Postgres | ConnectionKind::Mongodb);
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(config_row(
                t!("connection_dialog.timeout"),
                "connection-config-timeout",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .w(px(130.0))
                            .child(NumberInput::new(&self.connect_timeout).disabled(!timeout_supported)),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::text_muted())
                            .child(if timeout_supported {
                                t!("connection_dialog.seconds_empty_driver_default")
                            } else {
                                t!("connection_dialog.not_applicable_to_file_databases")
                            }),
                    ),
            ))
            .child(self.session_zone_row(kind))
            .child(config_row(
                t!("connection_dialog.options"),
                "connection-config-options",
                Checkbox::new("pin-connection")
                    .label(ts!("connection_dialog.pin_connection_in_sidebar"))
                    .checked(self.is_pinned.get())
                    .on_click({
                        let is_pinned = self.is_pinned.clone();
                        move |checked, _, cx| {
                            is_pinned.set(*checked);
                            cx.refresh_windows();
                        }
                    }),
            ))
            .child(notice(
                "connection-config-readonly-note",
                t!("connection_dialog.read_only_confirmations_and_the_other_safety_pre"),
            ))
            .into_any_element()
    }

    /// "Session time zone": the zone the connection's sessions run in (`SET TIME ZONE`, `SET time_zone`,
    /// ClickHouse's `session_timezone`), as text with suggestions; empty is the server's own.
    fn session_zone_row(&self, kind: ConnectionKind) -> AnyElement {
        let supported = engine_connect::records::supports_session_time_zone(kind);
        let suggestion = |id: &'static str, label: String, value: String| {
            let input = self.session_zone.clone();
            Button::new(id)
                .label(label)
                .compact()
                .ghost()
                .debug_selector(move || id.into())
                .on_click(move |_, window, cx| {
                    input.update(cx, |state, cx| state.set_value(value.clone(), window, cx));
                    cx.refresh_windows();
                })
        };
        let content: AnyElement = if supported {
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(200.0)).debug_selector(|| "connection-config-session-zone".into()).child(Input::new(&self.session_zone)))
                        .child(
                            div()
                                .w(px(220.0))
                                .debug_selector(|| "connection-config-session-zone-pick".into())
                                .child(
                                    Select::new(&self.session_zone_pick)
                                        .small()
                                        .placeholder(t!("time_zone.session_pick"))
                                        .search_placeholder(t!("time_zone.search"))
                                        .menu_max_h(px(260.0)),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(suggestion("session-zone-server", t!("time_zone.session_server_default").to_string(), String::new()))
                        .child(suggestion("session-zone-utc", "UTC".into(), "UTC".into()))
                        .when(kind != ConnectionKind::Clickhouse, |row| {
                            row.child(suggestion("session-zone-offset", "+07:00".into(), "+07:00".into()))
                        })
                        .child(suggestion(
                            "session-zone-local",
                            crate::time_zone::local_zone_name(),
                            crate::time_zone::local_zone_name(),
                        )),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::text_muted())
                        .child(match kind {
                            ConnectionKind::Mysql | ConnectionKind::Mariadb => t!("time_zone.session_help_mysql"),
                            ConnectionKind::Clickhouse => t!("time_zone.session_help_clickhouse"),
                            _ => t!("time_zone.session_help"),
                        }),
                )
                .into_any_element()
        } else {
            div()
                .text_size(px(12.0))
                .text_color(theme::text_muted())
                .child(t!("time_zone.session_not_offered"))
                .into_any_element()
        };
        config_row_top(t!("time_zone.session_title"), "connection-config-session-zone-row", content).into_any_element()
    }

    /// Puts the dialog on `tab` of a PostgreSQL connection; on the Overrides tab with the time zone
    /// row on its own value (offscreen captures).
    #[cfg(all(test, feature = "bench"))]
    pub fn show_time_zone_for_capture(&self, tab: ConfigTab, window: &mut Window, cx: &mut App) {
        self.kind.set(ConnectionKind::Postgres);
        self.apply_kind_placeholders(ConnectionKind::Postgres, window, cx);
        self.set_step(ConnectionDialogStep::Config, window, cx);
        self.tab.set(tab);
        for row in self.override_rows.iter().filter(|row| row.descriptor.id == "results.datetime_zone") {
            row.custom.set(true);
            if let Some(pick) = &row.zone {
                *pick.zone.borrow_mut() = crate::time_zone::Zone::Named("Asia/Ho_Chi_Minh".into());
                pick.select.update(cx, |state, cx| state.set_selected_value(&"Asia/Ho_Chi_Minh".into(), window, cx));
            }
        }
        if tab == ConfigTab::Advanced {
            self.session_zone.update(cx, |state, cx| state.set_value("Asia/Ho_Chi_Minh", window, cx));
        }
        cx.refresh_windows();
    }

    /// The connection-type select with a line that says what the type does.
    fn environment_control(&self) -> AnyElement {
        let chosen = self.type_id.borrow().clone();
        let summary = self
            .types
            .iter()
            .find(|ty| ty.id == chosen)
            .map_or_else(
                || t!("connection_dialog.no_type_summary").into_owned(),
                preset_summary,
            );
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .debug_selector(|| "connection-config-environment-select".into())
                    .child(Select::new(&self.type_select)),
            )
            .child(
                div()
                    .debug_selector(|| "connection-config-environment-summary".into())
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(summary),
            )
            .into_any_element()
    }

    /// Puts the dialog on the Overrides tab with the connection's own agent level, optionally with
    /// the dropdown open (offscreen captures).
    #[cfg(all(test, feature = "bench"))]
    pub fn show_agent_for_capture(
        &self,
        level: Option<AgentLevel>,
        open: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.tab.set(ConfigTab::Overrides);
        if let Some(level) = level {
            self.agent_custom.set(true);
            self.agent_level.set(level);
            self.agent_select.update(cx, |select, cx| select.set_selected_value(&level, window, cx));
        }
        if open {
            self.agent_select.update(cx, |select, cx| select.focus(window, cx));
            window.dispatch_keystroke(gpui::Keystroke::parse("down").expect("a key"), cx);
        }
        cx.refresh_windows();
    }

    /// Puts the dialog on the Overrides tab with the connection of the type Production (or none) and
    /// the "Production databases" input filled (offscreen captures).
    #[cfg(all(test, feature = "bench"))]
    pub fn show_agent_changes_for_capture(&self, production: bool, window: &mut Window, cx: &mut App) {
        self.tab.set(ConfigTab::Overrides);
        *self.type_id.borrow_mut() = if production { "production".into() } else { String::new() };
        self.changes_production.set(production);
        *self.changes_value.borrow_mut() = Some("schema_and_dangerous".into());
        self.changes_select.update(cx, |select, cx| {
            select.set_selected_value(&Some(engine_connect::profile::ApprovalLevel::SchemaAndDangerous), window, cx)
        });
        self.production_databases.update(cx, |input, cx| input.set_value("shop, billing", window, cx));
        cx.refresh_windows();
    }

    /// The Redis form of a deployment's nodes filled in and the Mode select focused (offscreen captures): a key then opens its
    /// dropdown and moves in it, as a user's does.
    #[cfg(all(test, feature = "bench"))]
    pub fn focus_redis_mode_for_capture(&self, window: &mut Window, cx: &mut App) {
        replace_input(&self.host, "sentinel-1.example.com", window, cx);
        replace_input(&self.port, "6379", window, cx);
        replace_input(&self.redis_master, "mymaster", window, cx);
        replace_input(&self.redis_nodes, "sentinel-2.example.com:26379, sentinel-3.example.com:26379", window, cx);
        replace_input(&self.redis_sentinel_user, "watch", window, cx);
        self.redis_mode_select.update(cx, |select, cx| select.focus(window, cx));
        cx.refresh_windows();
    }

    /// Scrolls the open tab to its end, where the "Ask before agent changes" row is, and opens its dropdown
    /// (offscreen captures; the layout must have run once so the end is known).
    #[cfg(all(test, feature = "bench"))]
    pub fn scroll_to_agent_changes_for_capture(&self, window: &mut Window, cx: &mut App) {
        let end = self.body_scroll.max_offset().y;
        self.body_scroll.set_offset(gpui::point(px(0.0), -end));
        self.changes_select.update(cx, |select, cx| select.focus(window, cx));
        window.dispatch_keystroke(gpui::Keystroke::parse("down").expect("a key"), cx);
        cx.refresh_windows();
    }

    /// The level the "Ask before agent changes" select shows (tests).
    #[cfg(test)]
    pub fn changes_select_value(&self, cx: &App) -> Option<crate::agent_changes::Level> {
        self.changes_select.read(cx).selected_value().copied()
    }

    /// Types `names` in the "Production databases" input (tests).
    #[cfg(test)]
    pub fn set_production_databases_for_test(&self, names: &str, visual: &mut gpui::VisualTestContext) {
        visual.update(|window, cx| self.production_databases.update(cx, |input, cx| input.set_value(names.to_owned(), window, cx)));
    }

    /// What the "Production databases" input holds (tests).
    #[cfg(test)]
    pub fn production_databases_value(&self, cx: &App) -> String {
        self.production_databases.read(cx).value().to_string()
    }

    /// The raw level the dialog would save (tests).
    #[cfg(test)]
    pub fn changes_stored(&self) -> Option<String> {
        self.changes_value.borrow().clone()
    }

    /// What the Agent access row says the connection ends up with (tests).
    #[cfg(test)]
    pub fn effective_agent_for_test(&self, visual: &mut gpui::VisualTestContext) -> engine_connect::profile::AgentAccess {
        visual.update(|_, cx| {
            let profile = self.read_profile(cx);
            self.global.for_connection(&profile).agent_access
        })
    }

    /// The "Resulting level" line of the Agent access row (tests).
    #[cfg(test)]
    pub fn agent_note_for_test(&self, visual: &mut gpui::VisualTestContext) -> String {
        visual.update(|_, cx| {
            let profile = self.read_profile(cx);
            AgentResolution::of(&self.global.connection_types, self.global.ai.agent_access, &profile).note
        })
    }

    /// The level the Agent access select shows (tests).
    #[cfg(test)]
    pub fn agent_select_value(&self, cx: &App) -> Option<AgentLevel> {
        self.agent_select.read(cx).selected_value().copied()
    }

    /// The label the Environment select shows (tests).
    #[cfg(test)]
    pub fn type_select_value(&self, cx: &App) -> Option<String> {
        self.type_select.read(cx).selected_value().map(|label| label.to_string())
    }

    /// Per-connection settings page: each overridable setting is
    /// either "Use global (value)" or has its own value.
    fn overrides_tab(&self) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(notice(
                "connection-config-overrides-notice",
                t!("connection_dialog.each_setting_follows_the_global_value_settings_u"),
            ))
            .children(
                self.override_rows
                    .iter()
                    .enumerate()
                    .map(|(index, row)| self.override_row(index, row)),
            )
            .child(self.agent_access_row())
            .child(self.agent_changes_row())
            .into_any_element()
    }

    /// "Ask before agent changes": the connection's own level (Default follows its folder, its type,
    /// then Settings → AI) and its "Production databases".
    fn agent_changes_row(&self) -> AnyElement {
        let heading = |text: std::borrow::Cow<'static, str>| {
            div().text_size(px(14.0)).font_weight(gpui::FontWeight::MEDIUM).text_color(theme::text()).child(text)
        };
        let help = |text: std::borrow::Cow<'static, str>| {
            div().text_size(px(11.0)).text_color(theme::text_muted()).child(text)
        };
        div()
            .debug_selector(|| "override-row-agent.changes".into())
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(heading(t!("agent_changes.title")))
            .child(help(t!("agent_changes.connection_help")))
            .child(
                div()
                    .debug_selector(|| "override-control-agent.changes".into())
                    .w(px(260.0))
                    .child(Select::new(&self.changes_select).menu_width(px(560.0))),
            )
            .child(div().mt(px(8.0)).child(heading(t!("agent_changes.production_databases"))))
            .child(help(t!("agent_changes.production_databases_help")))
            .child(
                div()
                    .debug_selector(|| "override-control-agent.production_databases".into())
                    .w(px(360.0))
                    .child(Input::new(&self.production_databases)),
            )
            .into_any_element()
    }

    /// "Agent access": how far an AI agent may go on this connection. Either the type's default
    /// ("Use default") or the connection's own level; below it, what the connection ends up with.
    fn agent_access_row(&self) -> AnyElement {
        let custom = self.agent_custom.get();
        let profile = self.read_profile_agent_only();
        let effective_with = |profile: &ConnectionProfile| self.global.for_connection(profile).agent_access;
        let default_level = effective_with(&ConnectionProfile { overrides: Overrides::default(), ..profile.clone() });
        let use_default = Checkbox::new("override-use-global-agent")
            .label(t!("connection_dialog.use_default", level = default_level.as_str().replace('_', " ")).into_owned())
            .checked(!custom)
            .on_click({
                let custom = self.agent_custom.clone();
                move |checked, _, cx| {
                    custom.set(!*checked);
                    cx.refresh_windows();
                }
            });
        let explanation = if custom {
            self.agent_level.get().description().to_owned()
        } else {
            t!("connection_dialog.agent_follows_default").into_owned()
        };
        let resolution = AgentResolution::of(&self.global.connection_types, self.global.ai.agent_access, &profile);
        div()
            .debug_selector(|| "override-row-agent.access".into())
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme::text())
                    .child(t!("settings.types.agent_access")),
            )
            .child(
                div().text_size(px(11.0)).text_color(theme::text_muted()).child(
                    t!("connection_dialog.agent_access_help"),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(16.0))
                    .child(
                        div()
                            .debug_selector(|| "override-global-agent.access".into())
                            .flex_shrink_0()
                            .child(use_default),
                    )
                    .when(custom, |this| {
                        this.child(
                            div()
                                .debug_selector(|| "override-control-agent.access".into())
                                .w(px(190.0))
                                .child(Select::new(&self.agent_select).menu_width(px(400.0))),
                        )
                    }),
            )
            .child(
                div()
                    .debug_selector(|| "override-agent-explanation".into())
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(explanation),
            )
            .child(
                div()
                    .debug_selector(|| "override-agent-effective".into())
                    .text_size(px(12.0))
                    .text_color(theme::text())
                    .child(t!("connection_dialog.resulting_level", level = resolution.note).into_owned()),
            )
            .into_any_element()
    }

    /// The profile as it stands for the agent row (type and the agent override only).
    fn read_profile_agent_only(&self) -> ConnectionProfile {
        let mut overrides = Overrides::default();
        if self.agent_custom.get() {
            overrides.set(AGENT_ACCESS, OverrideValue::Text(self.agent_level.get().id().to_owned()));
        }
        ConnectionProfile { type_id: self.type_id.borrow().clone(), overrides }
    }

    fn override_row(&self, index: usize, row: &OverrideRow) -> AnyElement {
        let descriptor = row.descriptor;
        let id = descriptor.id;
        let custom = row.custom.get();
        let use_global = Checkbox::new(("override-use-global", index))
            .label(t!("connection_dialog.use_global", value = global_label(descriptor, &self.global)).into_owned())
            .checked(!custom)
            .on_click({
                let custom = row.custom.clone();
                move |checked, _, cx| {
                    custom.set(!*checked);
                    cx.refresh_windows();
                }
            });
        let control = custom.then(|| match (&descriptor.kind, &row.input) {
            (Kind::Zone, _) => match &row.zone {
                Some(pick) => div()
                    .w(px(260.0))
                    .child(
                        Select::new(&pick.select)
                            .small()
                            .search_placeholder(t!("time_zone.search"))
                            .menu_max_h(px(280.0)),
                    )
                    .into_any_element(),
                None => div().into_any_element(),
            },
            (Kind::Toggle, _) => Switch::new(("override-switch", index))
                .checked(row.toggle.get())
                .on_click({
                    let toggle = row.toggle.clone();
                    move |checked, _, cx| {
                        toggle.set(*checked);
                        cx.refresh_windows();
                    }
                })
                .into_any_element(),
            (Kind::Number { .. }, Some(input)) => {
                div().w(px(130.0)).child(NumberInput::new(input)).into_any_element()
            }
            _ => div().into_any_element(),
        });
        div()
            .debug_selector(move || format!("override-row-{id}"))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme::text())
                    .child(descriptor.title_text()),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(descriptor.description_text()),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(16.0))
                    .gap_y(px(6.0))
                    .child(
                        div()
                            .debug_selector(move || format!("override-global-{id}"))
                            .flex_shrink_0()
                            .child(use_global),
                    )
                    .children(control.map(|control| {
                        div()
                            .debug_selector(move || format!("override-control-{id}"))
                            .child(control)
                    })),
            )
            .into_any_element()
    }

    /// Wires both directions of the URL box and the fields: an edit of the URL fills the fields,
    /// an edit of a field rewrites the URL. `set_value` (what fills a box) emits no event, so
    /// neither direction wakes the other. The handlers need the window, so they run right after
    /// the event, on a copy of the dialog that owns no subscriptions (the dialog drops them).
    fn subscribe_sync(&self, window: &mut Window, cx: &mut App) -> (Vec<gpui::Subscription>, Rc<Self>) {
        let handle = window.window_handle();
        let owner = Rc::new(Self { _sync_subscriptions: Rc::new(Vec::new()), _sync_handler: None, ..self.clone() });
        let handler = Rc::downgrade(&owner);
        let mut subscriptions = Vec::new();
        let url_handler = handler.clone();
        subscriptions.push(cx.subscribe(&self.uri, move |_, event: &InputEvent, cx| match event {
            InputEvent::Change => defer_sync(handle, &url_handler, cx, Self::on_url_edit),
            InputEvent::Blur => defer_sync(handle, &url_handler, cx, Self::on_url_blur),
            _ => {}
        }));
        for input in [
            &self.host,
            &self.port,
            &self.username,
            &self.password,
            &self.database,
            &self.auth_database,
            &self.uri_options,
            &self.connect_timeout,
            &self.ca_cert,
            &self.redis_master,
            &self.redis_nodes,
            &self.redis_sentinel_user,
            &self.firebird_charset,
            &self.firebird_role,
            &self.cassandra_datacenter,
            &self.cassandra_request_timeout,
            &self.kafka_client_cert,
            &self.kafka_client_key,
            &self.nats_creds,
            &self.nats_servers,
            &self.nats_client_cert,
            &self.nats_client_key,
            &self.aws_profile,
            &self.aws_endpoint,
            &self.aws_session_token,
        ] {
            let field_handler = handler.clone();
            subscriptions.push(cx.subscribe(input, move |_, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    defer_sync(handle, &field_handler, cx, Self::sync_url_from_fields);
                }
            }));
        }
        // The Redis mode: the URL box says the deployment, and the rows under the select change.
        let mode = self.redis_mode.clone();
        let mode_handler = handler.clone();
        subscriptions.push(cx.subscribe(&self.redis_mode_select, move |select, event: &SelectEvent<Vec<gpui::SharedString>>, cx| {
            if matches!(event, SelectEvent::Confirm(Some(_))) {
                let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                mode.set(RedisMode::ALL[row.min(RedisMode::ALL.len() - 1)]);
                cx.refresh_windows();
                defer_sync(handle, &mode_handler, cx, Self::redis_mode_changed);
            }
        }));
        // The Firebird wire encryption: the URL box says it.
        let crypt = self.firebird_wire_crypt.clone();
        let crypt_handler = handler.clone();
        subscriptions.push(cx.subscribe(&self.firebird_wire_crypt_select, move |select, event: &SelectEvent<Vec<gpui::SharedString>>, cx| {
            if matches!(event, SelectEvent::Confirm(Some(_))) {
                let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                crypt.set(FirebirdWireCrypt::ALL[row.min(FirebirdWireCrypt::ALL.len() - 1)]);
                cx.refresh_windows();
                defer_sync(handle, &crypt_handler, cx, Self::sync_url_from_fields);
            }
        }));
        // The Kafka SASL mechanism: the URL box says it.
        let sasl = self.kafka_sasl.clone();
        let sasl_handler = handler.clone();
        subscriptions.push(cx.subscribe(&self.kafka_sasl_select, move |select, event: &SelectEvent<Vec<gpui::SharedString>>, cx| {
            if matches!(event, SelectEvent::Confirm(Some(_))) {
                let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                sasl.set(KafkaSasl::ALL[row.min(KafkaSasl::ALL.len() - 1)]);
                cx.refresh_windows();
                defer_sync(handle, &sasl_handler, cx, Self::sync_url_from_fields);
            }
        }));
        // The NATS login: the URL box says it, and the rows under the select change.
        let auth = self.nats_auth.clone();
        let auth_handler = handler.clone();
        subscriptions.push(cx.subscribe(&self.nats_auth_select, move |select, event: &SelectEvent<Vec<gpui::SharedString>>, cx| {
            if matches!(event, SelectEvent::Confirm(Some(_))) {
                let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                auth.set(NatsAuth::ALL[row.min(NatsAuth::ALL.len() - 1)]);
                cx.refresh_windows();
                defer_sync(handle, &auth_handler, cx, Self::sync_url_from_fields);
            }
        }));
        // The Cassandra consistency level and TLS check: the URL box says them.
        let level = self.cassandra_consistency.clone();
        let level_handler = handler.clone();
        subscriptions.push(cx.subscribe(&self.cassandra_consistency_select, move |select, event: &SelectEvent<Vec<gpui::SharedString>>, cx| {
            if matches!(event, SelectEvent::Confirm(Some(_))) {
                let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                level.set(CassandraConsistency::ALL[row.min(CassandraConsistency::ALL.len() - 1)]);
                cx.refresh_windows();
                defer_sync(handle, &level_handler, cx, Self::sync_url_from_fields);
            }
        }));
        let verify = self.cassandra_verify.clone();
        let verify_handler = handler.clone();
        subscriptions.push(cx.subscribe(&self.cassandra_verify_select, move |select, event: &SelectEvent<Vec<gpui::SharedString>>, cx| {
            if matches!(event, SelectEvent::Confirm(Some(_))) {
                let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                verify.set(CassandraVerify::ALL[row.min(CassandraVerify::ALL.len() - 1)]);
                cx.refresh_windows();
                defer_sync(handle, &verify_handler, cx, Self::sync_url_from_fields);
            }
        }));
        // A TLS parameter typed into the URL params moves onto the TLS tab once the box is done
        // with (not while the caret is in it).
        let options_handler = handler.clone();
        subscriptions.push(cx.subscribe(&self.uri_options, move |_, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                defer_sync(handle, &options_handler, cx, Self::move_typed_tls_to_tab);
            }
        }));
        // The tunnel's switch decides whether a remote host gets TLS by default.
        let ssh_handler = handler.clone();
        self.ssh.set_changed_handler(move |window, cx| {
            if let Some(handler) = ssh_handler.upgrade() {
                handler.sync_url_from_fields(window, cx);
            }
        });
        let tls_handler = handler;
        subscriptions.extend(self.tls.subscribe_changes(cx, move |cx| {
            defer_sync(handle, &tls_handler, cx, Self::sync_url_from_fields)
        }));
        (subscriptions, owner)
    }

    /// The URL params box was left (or Enter pressed): the TLS parameters typed in it (`sslmode`,
    /// `tls`, ...; ClickHouse: `secure`, `ca_cert`) are the user's latest edit, so they move onto
    /// the TLS tab (the Secure switch and CA file for ClickHouse) and out of the text. The form
    /// already lets a typed parameter win, so Test and Save are right before this runs; this makes
    /// the tab show it, with no parameter in both places.
    fn move_typed_tls_to_tab(&self, window: &mut Window, cx: &mut App) {
        let kind = self.kind.get();
        if self.use_uri.get() {
            return;
        }
        let text = self.uri_options.read(cx).value().to_string();
        let options = text.trim();
        let rest = if let Some(family) = TlsFamily::of(kind) {
            let (typed, rest) = TlsSettings::extract(family, options);
            if rest.len() == options.len() {
                return;
            }
            self.tls.fill(&typed.or(self.tls.read(cx)), window, cx);
            rest
        } else {
            let (secure, ca_cert, rest) = crate::connection_form::take_clickhouse_tls(kind, options);
            if rest.len() == options.len() {
                return;
            }
            if let Some(secure) = secure {
                self.secure.set(secure);
            }
            if let Some(ca_cert) = ca_cert {
                replace_input(&self.ca_cert, &ca_cert, window, cx);
            }
            rest
        };
        replace_input(&self.uri_options, &rest, window, cx);
        self.sync_url_from_fields(window, cx);
    }

    /// The user edited the URL: a complete URL for a database type fills the fields. An unfinished
    /// one changes nothing and says nothing (the error waits for the box to lose focus).
    fn on_url_edit(&self, window: &mut Window, cx: &mut App) {
        self.url_error.borrow_mut().take();
        if !self.kind.get().is_file_database() {
            let _ = self.apply_url(window, cx);
        }
        cx.refresh_windows();
    }

    /// The URL box lost focus: a URL that is not one gets its error line.
    fn on_url_blur(&self, window: &mut Window, cx: &mut App) {
        let text = self.uri.read(cx).value();
        let uri = text.trim();
        let kind = self.kind.get();
        // A NATS token typed as `nats://TOKEN@host` has gone to the secret field: the box stops showing it. (Not while it is
        // typed: the box is not rewritten under the caret.)
        if kind == ConnectionKind::Nats && self.nats_auth.get() == NatsAuth::Token && password_range(uri).is_none() && uri.contains('@') {
            self.sync_url_from_fields(window, cx);
        }
        *self.url_error.borrow_mut() = if uri.is_empty() || kind.is_file_database() {
            None
        } else {
            parse_url(kind, uri).err()
        };
        cx.refresh_windows();
    }

    /// The Mode was changed: a port that still holds the default of the mode before (6379, or 26379 for Sentinels) takes the default of the
    /// new one, a port the user typed stays; then the URL box spells the fields again.
    fn redis_mode_changed(&self, window: &mut Window, cx: &mut App) {
        let (was, now) = (self.redis_mode_applied.replace(self.redis_mode.get()), self.redis_mode.get());
        let default = |mode: RedisMode| if mode == RedisMode::Sentinel { "26379" } else { "6379" };
        if default(was) != default(now) {
            let port = self.port.read(cx).value().trim().to_owned();
            if port.is_empty() || port == default(was) {
                replace_input(&self.port, default(now), window, cx);
            }
        }
        self.sync_url_from_fields(window, cx);
    }

    /// The Redis deployment of a URL that was read: the mode and the fields under it. A URL that names no Sentinel password
    /// leaves the one typed (the box never shows it).
    fn set_redis_mode(&self, form: &ConnectionFormState, window: &mut Window, cx: &mut App) {
        if form.kind != ConnectionKind::Redis {
            return;
        }
        self.redis_mode.set(form.redis_mode);
        self.redis_mode_applied.set(form.redis_mode);
        let at = RedisMode::ALL.iter().position(|mode| *mode == form.redis_mode).unwrap_or(0);
        self.redis_mode_select
            .update(cx, |select, cx| select.set_selected_index(Some(gpui_component::IndexPath::default().row(at)), window, cx));
        replace_input(&self.redis_master, &form.redis_master, window, cx);
        replace_input(&self.redis_nodes, &form.redis_nodes, window, cx);
        replace_input(&self.redis_sentinel_user, &form.redis_sentinel_user, window, cx);
        if !form.redis_sentinel_password.is_empty() {
            replace_input(&self.redis_sentinel_password, &form.redis_sentinel_password, window, cx);
        }
    }

    /// The Cassandra options of a URL that was read: the datacenter, the consistency level, the TLS check and the request timeout.
    fn set_cassandra_options(&self, form: &ConnectionFormState, window: &mut Window, cx: &mut App) {
        if form.kind != ConnectionKind::Cassandra {
            return;
        }
        self.cassandra_consistency.set(form.cassandra_consistency);
        let at = CassandraConsistency::ALL.iter().position(|level| *level == form.cassandra_consistency).unwrap_or(0);
        self.cassandra_consistency_select
            .update(cx, |select, cx| select.set_selected_index(Some(gpui_component::IndexPath::default().row(at)), window, cx));
        self.cassandra_verify.set(form.cassandra_verify);
        let at = CassandraVerify::ALL.iter().position(|mode| *mode == form.cassandra_verify).unwrap_or(0);
        self.cassandra_verify_select
            .update(cx, |select, cx| select.set_selected_index(Some(gpui_component::IndexPath::default().row(at)), window, cx));
        replace_input(&self.cassandra_datacenter, &form.cassandra_datacenter, window, cx);
        replace_input(&self.cassandra_request_timeout, &form.cassandra_request_timeout, window, cx);
    }

    /// The Kafka options of a URL that was read: the SASL mechanism, the client certificate files, the TLS check and the request timeout.
    fn set_kafka_options(&self, form: &ConnectionFormState, window: &mut Window, cx: &mut App) {
        if form.kind != ConnectionKind::Kafka {
            return;
        }
        self.kafka_sasl.set(form.kafka_sasl);
        let at = KafkaSasl::ALL.iter().position(|mode| *mode == form.kafka_sasl).unwrap_or(0);
        self.kafka_sasl_select
            .update(cx, |select, cx| select.set_selected_index(Some(gpui_component::IndexPath::default().row(at)), window, cx));
        self.kafka_show_internal.set(form.kafka_show_internal);
        self.cassandra_verify.set(form.cassandra_verify);
        let at = CassandraVerify::ALL.iter().position(|mode| *mode == form.cassandra_verify).unwrap_or(0);
        self.cassandra_verify_select
            .update(cx, |select, cx| select.set_selected_index(Some(gpui_component::IndexPath::default().row(at)), window, cx));
        replace_input(&self.kafka_client_cert, &form.kafka_client_cert, window, cx);
        replace_input(&self.kafka_client_key, &form.kafka_client_key, window, cx);
        replace_input(&self.cassandra_request_timeout, &form.cassandra_request_timeout, window, cx);
    }

    /// The DynamoDB options of a URL that was read. A URL that names no session token leaves the one typed (the box never
    /// shows it).
    fn set_dynamodb_options(&self, form: &ConnectionFormState, window: &mut Window, cx: &mut App) {
        if form.kind != ConnectionKind::Dynamodb {
            return;
        }
        self.aws_temporary.set(form.aws_temporary);
        replace_input(&self.aws_profile, &form.aws_profile, window, cx);
        replace_input(&self.aws_endpoint, &form.aws_endpoint, window, cx);
        if !form.aws_session_token.is_empty() {
            replace_input(&self.aws_session_token, &form.aws_session_token, window, cx);
        }
    }

    /// DynamoDB: the region, the access key (and its session token for temporary ones) or a profile, and the endpoint.
    fn dynamodb_rows(&self) -> AnyElement {
        let temporary = Checkbox::new("dynamodb-temporary")
            .label(ts!("connection_dialog.dynamodb_temporary_keys"))
            .checked(self.aws_temporary.get())
            .on_click({
                let inputs = self.clone();
                move |checked, window, cx| {
                    inputs.aws_temporary.set(*checked);
                    inputs.sync_url_from_fields(window, cx);
                    cx.refresh_windows();
                }
            });
        let mut rows = div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(config_row(t!("connection_dialog.dynamodb_region"), "connection-config-host", Input::new(&self.host).appearance(true)))
            .child(config_row(t!("connection_dialog.dynamodb_access_key_id"), "connection-config-username", Input::new(&self.username).appearance(true)))
            .child(self.password_rows())
            .child(config_row(t!("connection_dialog.dynamodb_temporary"), "connection-config-dynamodb-temporary", temporary));
        if self.aws_temporary.get() {
            rows = rows.child(config_row(
                t!("connection_dialog.dynamodb_session_token"),
                "connection-config-dynamodb-session-token",
                Input::new(&self.aws_session_token).mask_toggle().appearance(true),
            ));
        }
        rows.child(config_row(t!("connection_dialog.dynamodb_profile"), "connection-config-dynamodb-profile", Input::new(&self.aws_profile).appearance(true)))
            .child(
                div()
                    .debug_selector(|| "connection-config-dynamodb-hint".into())
                    .pl(px(LABEL_WIDTH + 12.0))
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(t!("connection_dialog.dynamodb_profile_hint")),
            )
            .child(config_row(t!("connection_dialog.dynamodb_endpoint"), "connection-config-dynamodb-endpoint", Input::new(&self.aws_endpoint).appearance(true)))
            .into_any_element()
    }

    /// The NATS options of a URL that was read: the login, the credentials file, the other servers, the certificate check and the client
    /// certificate.
    fn set_nats_options(&self, form: &ConnectionFormState, window: &mut Window, cx: &mut App) {
        if form.kind != ConnectionKind::Nats {
            return;
        }
        self.nats_auth.set(form.nats_auth);
        let at = NatsAuth::ALL.iter().position(|mode| *mode == form.nats_auth).unwrap_or(0);
        self.nats_auth_select
            .update(cx, |select, cx| select.set_selected_index(Some(gpui_component::IndexPath::default().row(at)), window, cx));
        self.nats_skip_verify.set(form.nats_skip_verify);
        replace_input(&self.nats_creds, &form.nats_creds, window, cx);
        replace_input(&self.nats_servers, &form.nats_servers, window, cx);
        replace_input(&self.nats_client_cert, &form.nats_client_cert, window, cx);
        replace_input(&self.nats_client_key, &form.nats_client_key, window, cx);
    }

    /// The Firebird options of a URL that was read: the character set, the role and the wire encryption.
    fn set_firebird_options(&self, form: &ConnectionFormState, window: &mut Window, cx: &mut App) {
        if form.kind != ConnectionKind::Firebird {
            return;
        }
        self.firebird_wire_crypt.set(form.firebird_wire_crypt);
        let at = FirebirdWireCrypt::ALL.iter().position(|mode| *mode == form.firebird_wire_crypt).unwrap_or(0);
        self.firebird_wire_crypt_select
            .update(cx, |select, cx| select.set_selected_index(Some(gpui_component::IndexPath::default().row(at)), window, cx));
        replace_input(&self.firebird_charset, &form.firebird_charset, window, cx);
        replace_input(&self.firebird_role, &form.firebird_role, window, cx);
    }

    /// The address part of what the fields say, without any password: what the URL box spells and what a save is compared by.
    fn fields_form(&self, kind: ConnectionKind, cx: &App) -> ConnectionFormState {
        ConnectionFormState {
            kind,
            host: self.host.read(cx).value().to_string(),
            port: self.port.read(cx).value().to_string(),
            username: self.username.read(cx).value().to_string(),
            database: self.database.read(cx).value().to_string(),
            auth_database: self.auth_database.read(cx).value().to_string(),
            uri_options: self.uri_options.read(cx).value().to_string(),
            connect_timeout: self.connect_timeout.read(cx).value().trim().to_string(),
            ca_cert: self.ca_cert.read(cx).value().to_string(),
            secure: self.secure.get(),
            // Not the Sentinel password: the URL box is read by anyone looking at the screen.
            redis_mode: self.redis_mode.get(),
            redis_master: self.redis_master.read(cx).value().to_string(),
            redis_nodes: self.redis_nodes.read(cx).value().to_string(),
            redis_sentinel_user: self.redis_sentinel_user.read(cx).value().to_string(),
            firebird_wire_crypt: self.firebird_wire_crypt.get(),
            firebird_charset: self.firebird_charset.read(cx).value().trim().to_string(),
            firebird_role: self.firebird_role.read(cx).value().trim().to_string(),
            cassandra_datacenter: self.cassandra_datacenter.read(cx).value().trim().to_string(),
            cassandra_request_timeout: self.cassandra_request_timeout.read(cx).value().trim().to_string(),
            cassandra_consistency: self.cassandra_consistency.get(),
            cassandra_verify: self.cassandra_verify.get(),
            search_api_key: self.search_api_key.get(),
            search_skip_verify: self.search_skip_verify.get(),
            search_system_indices: self.search_system_indices.get(),
            kafka_sasl: self.kafka_sasl.get(),
            kafka_client_cert: self.kafka_client_cert.read(cx).value().trim().to_string(),
            kafka_client_key: self.kafka_client_key.read(cx).value().trim().to_string(),
            kafka_show_internal: self.kafka_show_internal.get(),
            nats_auth: self.nats_auth.get(),
            nats_creds: self.nats_creds.read(cx).value().trim().to_string(),
            nats_servers: self.nats_servers.read(cx).value().trim().to_string(),
            nats_client_cert: self.nats_client_cert.read(cx).value().trim().to_string(),
            nats_client_key: self.nats_client_key.read(cx).value().trim().to_string(),
            nats_skip_verify: self.nats_skip_verify.get(),
            aws_profile: self.aws_profile.read(cx).value().trim().to_string(),
            aws_endpoint: self.aws_endpoint.read(cx).value().trim().to_string(),
            // Not the session token: the URL box is read by anyone looking at the screen.
            aws_temporary: self.aws_temporary.get(),
            tls: self.tls.read(cx),
            tls_secure_default: self.tls_secure_default,
            ssh: Some(crate::ssh_tunnel::SshSettings { enabled: self.ssh.enabled.get(), ..Default::default() }),
            use_uri: false,
            preset: self.preset.get(),
            ..Default::default()
        }
    }

    /// A field changed: the URL box spells the fields again (the password as the mask, or as it
    /// is while the eye is open). Not while the fields cannot make a URL (no host, a bad port),
    /// nor for a cluster URL, which the fields do not show.
    /// A saved session token is for the address it was saved with, and only one that was saved.
    fn keeps_saved_session_token(&self, cx: &App) -> bool {
        self.saved_password.as_ref().is_some_and(|saved| crate::connections::uri_has_session_token(&saved.uri) && self.same_server(saved, cx))
    }

    /// DynamoDB: the token box says that leaving it empty keeps the saved one, when there is one for the address in the fields.
    fn sync_session_token_placeholder(&self, window: &mut Window, cx: &mut App) {
        if self.kind.get() != ConnectionKind::Dynamodb {
            return;
        }
        let text: gpui::SharedString = match self.keeps_saved_session_token(cx) {
            true => t!("connection_dialog.dynamodb_session_token_placeholder").into_owned().into(),
            false => "".into(),
        };
        self.aws_session_token.update(cx, |state, cx| state.set_placeholder(text, window, cx));
    }

    fn sync_url_from_fields(&self, window: &mut Window, cx: &mut App) {
        self.sync_session_token_placeholder(window, cx);
        let kind = self.kind.get();
        if kind.is_file_database() {
            return;
        }
        if self.use_uri.get() {
            self.sync_url_userinfo(window, cx);
            return;
        }
        let form = self.fields_form(kind, cx);
        // No URL from the fields: the box is not rewritten, so what it shows (a default included)
        // stands, and so does `url_default_tls`.
        let Some(mut uri) = form.fields_uri() else {
            return;
        };
        // The URL says `sslmode=require` (or `secure=true`) only because the host is a remote one.
        self.url_default_tls.set(form.tls_default_applied());
        let password = self.password.read(cx).value();
        let has_password = !password.is_empty();
        if has_password {
            uri = insert_password(&uri, &self.shown_password(&password));
        }
        self.url_has_secret.set(has_password);
        self.url_error.borrow_mut().take();
        if self.uri.read(cx).value().as_ref() != uri.as_str() {
            replace_input(&self.uri, &uri, window, cx);
        }
        cx.refresh_windows();
    }

    /// A URL used as entered has no fields to spell again, but its password is the Password
    /// field's: the field changed, so the password part of the URL says the new one (the mask,
    /// or the password itself while the eye is open; nothing for an empty field).
    fn sync_url_userinfo(&self, window: &mut Window, cx: &mut App) {
        let password = self.password.read(cx).value();
        let shown = (!password.is_empty()).then(|| self.shown_password(&password));
        let text = self.uri.read(cx).value().to_string();
        let new = set_password_text(&text, shown.as_deref());
        self.url_has_secret.set(password_range(&new).is_some_and(|range| !range.is_empty()));
        if new != text {
            replace_input(&self.uri, &new, window, cx);
        }
        cx.refresh_windows();
    }

    /// What the URL box shows for `password`.
    fn shown_password(&self, password: &str) -> String {
        if self.url_revealed.get() {
            encode_password(password)
        } else {
            URL_PASSWORD_MASK.to_owned()
        }
    }

    /// The URL box as it is saved and tested: the mask is never a password, the Password field is.
    /// A password part with bullets in it (the mask, or the mask with something typed next to it)
    /// is read the way `apply_url` reads it, so no bullet is ever part of a password.
    fn unmasked_uri(&self, cx: &App) -> String {
        let text = self.uri.read(cx).value().to_string();
        let Some(range) = password_range(&text)
            .filter(|range| {
                let part = &text[range.clone()];
                part == URL_PASSWORD_MASK || (!self.url_revealed.get() && part.contains(MASK_CHAR))
            })
        else {
            return text;
        };
        let typed = crate::connection_form::decode_uri_component(&text[range.clone()]);
        let password = merge_into_masked_password(&typed, &self.password.read(cx).value());
        set_password_text(&text, (!password.is_empty()).then(|| encode_password(&password)).as_deref())
    }

    /// The eye of the URL box: shows the password in its place, or the mask again.
    pub fn toggle_url_reveal(&self, window: &mut Window, cx: &mut App) {
        let revealed = !self.url_revealed.get();
        self.url_revealed.set(revealed);
        if revealed {
            // The mask gives way to the password; with no password there is nothing to show, and
            // the mask goes (it would be taken for text typed next to it).
            let password = self.password.read(cx).value();
            let text = self.uri.read(cx).value().to_string();
            let mut new = text.clone();
            if password_range(&text).is_some_and(|range| text[range].contains(MASK_CHAR)) {
                let shown = (!password.is_empty()).then(|| encode_password(&password));
                new = set_password_text(&text, shown.as_deref());
                self.url_has_secret.set(shown.is_some());
            }
            // A mask anywhere else (a URL being edited that has no `@` yet) goes too: once the
            // box shows the password, bullets in it would be taken for characters.
            if new.contains(URL_PASSWORD_MASK) {
                new = new.replace(&format!(":{URL_PASSWORD_MASK}"), "").replace(URL_PASSWORD_MASK, "");
                self.url_has_secret.set(false);
            }
            if new != text {
                replace_input(&self.uri, &new, window, cx);
            }
        } else {
            // What was typed over the open password is read first (its bullets are characters),
            // then the mask goes back.
            let _ = self.apply_url_with(false, window, cx);
        }
        cx.refresh_windows();
    }

    /// Reads the URL box into the fields. `Ok(true)`: the fields were filled; `Ok(false)`: a
    /// cluster URL (`mongodb+srv`, several hosts) the fields cannot show, kept as entered.
    fn apply_url(&self, window: &mut Window, cx: &mut App) -> Result<bool, String> {
        self.apply_url_with(!self.url_revealed.get(), window, cx)
    }

    /// [`Self::apply_url`]; `mask_in_box`: the box showed the mask before this edit, so bullets in
    /// its password part are the mask. With the password shown a bullet is a character the user
    /// typed or pasted (the mask never is in a box that shows the password).
    fn apply_url_with(&self, mask_in_box: bool, window: &mut Window, cx: &mut App) -> Result<bool, String> {
        let text = self.uri.read(cx).value().to_string();
        let uri = text.trim();
        if uri.is_empty() {
            // The URL was emptied: what it said about a password goes with it.
            self.use_uri.set(false);
            if self.url_has_secret.replace(false) {
                replace_input(&self.password, "", window, cx);
            }
            return Err(t!("connection_form.invalid_uri").into_owned());
        }
        let mut kind = self.kind.get();
        let mut parsed = parse_url(kind, uri);
        if parsed.is_err() {
            // A URL of another database type than the selected one switches the type.
            let other = kind_named_by(uri).filter(|other| *other != kind && self.is_available(*other));
            if let Some((other, found)) = other.and_then(|other| Some((other, parse_url(other, uri).ok()?))) {
                self.switch_kind(other, window, cx);
                (kind, parsed) = (other, Ok(found));
            }
        }
        let mut parsed = parsed?;
        // The scheme says which of the two search servers this is: a URL spelled from the fields later keeps it.
        if kind == ConnectionKind::Elasticsearch {
            match uri.split_once("://").map(|(scheme, _)| scheme.to_ascii_lowercase()).as_deref() {
                Some("opensearch") => self.preset.set(engine_connect::preset::by_id("opensearch")),
                Some("elasticsearch") => self.preset.set(None),
                _ => {}
            }
        }
        let url_password = match &parsed {
            Some(form) => form.password.clone(),
            None => ConnectionFormState { kind, uri: uri.to_owned(), ..Default::default() }
                .userinfo_password()
                .unwrap_or_default(),
        };
        let had_password = self.url_has_secret.replace(!url_password.is_empty());
        // The Password field is the truth. A password part with bullets in it is the mask (open
        // or not: the eye may have been opened over one): what was typed around or inside it is
        // put into the password where it was typed, the bullets themselves are never part of
        // it. A URL without a password clears the field only when the URL had one; anything
        // else is a password typed in the URL and replaces it.
        // The mask exactly is the mask, shown password or not (nobody types it by hand).
        let has_bullets = password_range(&text).is_some_and(|range| {
            let part = &text[range];
            part == URL_PASSWORD_MASK || (mask_in_box && part.contains(MASK_CHAR))
        });
        let password = if url_password.is_empty() {
            had_password.then(String::new)
        } else if has_bullets {
            let current = self.password.read(cx).value();
            let merged = merge_into_masked_password(&url_password, &current);
            (merged != current.as_ref()).then_some(merged)
        } else {
            Some(url_password)
        };
        // What the box showed only as the automatic default for a remote host (a new connection)
        // is not a choice of the user's: it stays "Default" in the fields.
        // Only when the address the URL names would get that default anyway: a mode typed for a
        // host that gets none is the user's, and stays.
        let default_shown = self.url_default_tls.get();
        let mut default_kept = false;
        if let Some(form) = parsed.as_mut().filter(|_| default_shown) {
            let mut as_default = ConnectionFormState {
                tls_secure_default: self.tls_secure_default,
                ssh: Some(crate::ssh_tunnel::SshSettings { enabled: self.ssh.enabled.get(), ..Default::default() }),
                use_uri: false,
                ..form.clone()
            };
            let automatic = TlsSettings { mode: TlsMode::Require, ..TlsSettings::default() };
            if matches!(TlsFamily::of(kind), Some(TlsFamily::Postgres | TlsFamily::MySql)) && form.tls == automatic {
                as_default.tls.mode = TlsMode::Default;
                if as_default.tls_default_applied() {
                    form.tls.mode = TlsMode::Default;
                    default_kept = true;
                }
            }
            if ConnectionFormState::has_secure_switch(kind) && form.secure && !self.secure.get() {
                as_default.secure = false;
                if as_default.tls_default_applied() {
                    form.secure = false;
                    default_kept = true;
                }
            }
        }
        self.url_default_tls.set(default_kept);
        let filled = parsed.is_some();
        match parsed {
            Some(form) => {
                replace_input(&self.host, &form.host, window, cx);
                replace_input(&self.port, &form.port, window, cx);
                replace_input(&self.username, &form.username, window, cx);
                replace_input(&self.database, &form.database, window, cx);
                replace_input(&self.auth_database, &form.auth_database, window, cx);
                replace_input(&self.uri_options, &form.uri_options, window, cx);
                replace_input(&self.connect_timeout, &form.connect_timeout, window, cx);
                replace_input(&self.ca_cert, &form.ca_cert, window, cx);
                self.secure.set(form.secure);
                self.set_redis_mode(&form, window, cx);
                self.set_firebird_options(&form, window, cx);
                self.set_cassandra_options(&form, window, cx);
                self.set_kafka_options(&form, window, cx);
                self.search_api_key.set(form.search_api_key);
                self.search_skip_verify.set(form.search_skip_verify);
                self.search_system_indices.set(form.search_system_indices);
                self.set_nats_options(&form, window, cx);
                self.set_dynamodb_options(&form, window, cx);
                self.read_only.set(form.read_only);
                self.tls.fill(&form.tls, window, cx);
                replace_input(&self.file_path, &form.file_path, window, cx);
                self.use_uri.set(false);
            }
            None => self.use_uri.set(true),
        }
        if let Some(password) = password {
            replace_input(&self.password, &password, window, cx);
        }
        // The box says the password the way it is shown: the mask (or the password, with the eye
        // open) where the user typed one, nothing for an empty field.
        let password = self.password.read(cx).value();
        if has_bullets || (self.url_has_secret.get() && !self.url_revealed.get()) {
            self.url_has_secret.set(!password.is_empty());
            let shown = (!password.is_empty()).then(|| self.shown_password(&password));
            self.rewrite_url_userinfo(&text, shown.as_deref(), window, cx);
        }
        cx.refresh_windows();
        Ok(filled)
    }

    /// Sets the password part of `text` (the URL box) to `shown` (`None`: takes it out), keeping the
    /// caret where it was in the text around it. The one rewrite of a box that has focus.
    fn rewrite_url_userinfo(&self, text: &str, shown: Option<&str>, window: &mut Window, cx: &mut App) {
        let Some(range) = password_range(text) else {
            return;
        };
        let (cut, insert) = match shown {
            Some(shown) => (range.clone(), shown),
            None => (range.start.saturating_sub(1)..range.end, ""),
        };
        if &text[cut.clone()] == insert {
            return;
        }
        let rewritten = format!("{}{insert}{}", &text[..cut.start], &text[cut.end..]);
        let cursor = self.uri.read(cx).cursor();
        let cursor = if cursor >= cut.end {
            cursor - cut.len() + insert.len()
        } else if cursor > cut.start {
            cut.start + insert.len()
        } else {
            cursor
        };
        self.uri.update(cx, |state, cx| {
            state.set_value(rewritten, window, cx);
            state.set_selected_range(cursor..cursor, cx);
        });
    }

    /// What the fields say is still the address (and type) the connection was saved with.
    fn same_server(&self, saved: &SavedPassword, cx: &App) -> bool {
        self.kind.get() == saved.kind
            && self
                .current_persisted_uri(cx)
                .is_some_and(|uri| ConnectionFormState::is_saved_address(saved.kind, &saved.uri, &uri))
    }

    /// The address the fields (or a URL used as entered) would be saved with, no password in it.
    fn current_persisted_uri(&self, cx: &App) -> Option<String> {
        let uri = if self.use_uri.get() {
            crate::connections::normalize_uri_scheme(self.unmasked_uri(cx).trim())
        } else {
            self.fields_form(self.kind.get(), cx).fields_uri()?
        };
        crate::connections::sanitized_uri(&uri).ok()
    }

    /// The app is reading the saved password off the UI thread: the field says so until
    /// `finish_saved_password_load`.
    pub fn begin_saved_password_load(&self, window: &mut Window, cx: &mut App) {
        if self.saved_password.is_some() {
            let text = t!("connection_dialog.loading_the_saved_password").into_owned();
            self.password.update(cx, |state, cx| state.set_placeholder(text, window, cx));
        }
    }

    /// The saved password was read (`Ok(None)`: the store has none). It fills the Password field,
    /// unless the user typed one meanwhile, and the URL box shows its mask. A failed read leaves
    /// the field empty (a save then keeps the saved password, as it always did) with a note.
    pub fn finish_saved_password_load(
        &self,
        result: Result<Option<String>, String>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(saved) = self.saved_password.as_ref().filter(|saved| !saved.released.get()) else {
            return;
        };
        self.password.update(cx, |state, cx| state.set_placeholder("", window, cx));
        match result {
            Ok(Some(password)) if !password.is_empty() => {
                // What the user typed meanwhile wins.
                if self.password.read(cx).value().is_empty() {
                    replace_input(&self.password, &password, window, cx);
                    // The URL box shows the mask too, a cluster URL as well: the box and the fields
                    // read the same, so editing either leaves the password where it is.
                    let text = self.uri.read(cx).value().to_string();
                    if password_range(&text).is_none() && text.contains("://") {
                        let shown = insert_password(&text, &self.shown_password(&password));
                        replace_input(&self.uri, &shown, window, cx);
                        self.url_has_secret.set(true);
                    }
                }
                *saved.loaded.borrow_mut() = Some(password);
            }
            Ok(_) => {}
            Err(_) => saved.read_failed.set(true),
        }
        cx.refresh_windows();
    }

    /// The dialog is closing: the password it read from the store does not outlive it, and a read
    /// that is still running finds nothing to fill.
    pub fn clear_secrets(&self, window: &mut Window, cx: &mut App) {
        if let Some(saved) = &self.saved_password {
            saved.released.set(true);
            saved.loaded.borrow_mut().take();
        }
        replace_input(&self.password, "", window, cx);
        // And the box no longer has one in it, hidden or shown.
        self.url_revealed.set(false);
        let text = self.uri.read(cx).value().to_string();
        let bare = set_password_text(&text, None);
        self.url_has_secret.set(false);
        if bare != text {
            replace_input(&self.uri, &bare, window, cx);
        }
    }

    /// A handle that does not keep the dialog's inputs alive (for a handler the dialog itself
    /// stores: holding the inputs there would make a cycle that outlives the dialog).
    pub fn downgrade(&self) -> std::rc::Weak<ConnectionDialogInputs> {
        self._sync_handler.as_ref().map_or_else(std::rc::Weak::new, Rc::downgrade)
    }

    fn is_available(&self, kind: ConnectionKind) -> bool {
        connection_picker_catalog::entry_for_kind(kind).is_some_and(|entry| entry.is_available(&self.drivers.borrow()))
    }

    /// The chosen type changes (a URL of another database was typed).
    fn switch_kind(&self, kind: ConnectionKind, window: &mut Window, cx: &mut App) {
        self.kind.set(kind);
        if self.preset.get().is_some_and(|preset| preset.kind != kind) {
            self.preset.set(None);
        }
        self.picker_category.set(category_for_kind(kind));
        self.apply_kind_placeholders(kind, window, cx);
    }

    /// Reads the URL box into the fields; a cluster URL is an error here (the box is used as
    /// entered, see `use_uri`).
    #[cfg(test)]
    pub fn apply_uri_to_fields(&self, window: &mut Window, cx: &mut App) -> Result<(), String> {
        match self.apply_url(window, cx)? {
            true => Ok(()),
            false => Err(t!("connection_dialog.cluster_url_keep_url_mode").into_owned()),
        }
    }

    #[cfg(test)]
    pub fn set_uri_mode(
        &self,
        use_uri: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<(), String> {
        if use_uri {
            let mut form = self.read_form(cx, ConnectionFormState::new(self.kind.get()));
            form.use_uri = false;
            form.password.clear();
            let uri = uri_for_url_mode(&form)?;
            if uri.is_empty() {
                return Err(t!("connection_dialog.enter_fields_before_url_mode").into_owned());
            }
            replace_input(&self.uri, &uri, window, cx);
        } else {
            self.apply_uri_to_fields(window, cx)?;
        }
        self.use_uri.set(use_uri);
        cx.refresh_windows();
        Ok(())
    }
}

/// Runs `work` on the dialog after the current event, with the window of the dialog.
fn defer_sync(
    handle: gpui::AnyWindowHandle,
    handler: &std::rc::Weak<ConnectionDialogInputs>,
    cx: &mut App,
    work: fn(&ConnectionDialogInputs, &mut Window, &mut App),
) {
    let Some(handler) = handler.upgrade() else {
        return;
    };
    cx.defer(move |cx| {
        let _ = handle.update(cx, |_, window, cx| work(&handler, window, cx));
    });
}

/// The password saved for a connection, read the way "copy URL with password" reads it (the
/// record's id in capitals, else in lowercase). An error is a store that could not be read.
pub fn read_saved_password(
    store: &(dyn crate::credentials::CredentialStore + Send + Sync),
    id: &str,
) -> Result<Option<String>, String> {
    let load = |account: &str| store.load(crate::credentials::SecretKind::Database, account);
    match load(&id.to_uppercase()).map_err(|error| error.to_string())? {
        Some(password) => Ok(Some(password)),
        None => load(&id.to_lowercase()).map_err(|error| error.to_string()),
    }
}

/// The saved password of the connection being edited: what it was saved for and, once read, what it was.
struct SavedPassword {
    kind: ConnectionKind,
    uri: String,
    /// The password the store held when the dialog opened (`None` until read, or when it has none).
    loaded: RefCell<Option<String>>,
    /// The store could not be read.
    read_failed: Cell<bool>,
    /// The dialog closed: nothing is read into it any more.
    released: Cell<bool>,
}

impl SavedPassword {
    fn new(kind: ConnectionKind, uri: &str) -> Self {
        Self { kind, uri: uri.to_owned(), loaded: RefCell::new(None), read_failed: Cell::new(false), released: Cell::new(false) }
    }
}

/// The character of the mask.
const MASK_CHAR: char = '\u{2022}';

/// What the URL box shows in place of a password. Fixed, so it tells nothing of the password.
const URL_PASSWORD_MASK: &str = "••••••";

/// The password after the user typed in the URL box next to (or inside) the mask: `typed` is the
/// password segment as the box now has it (the bullets of the mask, and what was typed among
/// them), `current` the password the mask stands for. Every typed character goes into `current`
/// at the place the caret was, taking the mask for as wide as the password.
fn merge_into_masked_password(typed: &str, current: &str) -> String {
    let mask_width = URL_PASSWORD_MASK.chars().count();
    let mut password: Vec<char> = current.chars().collect();
    let base = password.len();
    let (mut bullets, mut added) = (0, 0);
    for character in typed.chars() {
        if character == MASK_CHAR {
            bullets += 1;
        } else {
            let at = (base * bullets.min(mask_width) + mask_width / 2) / mask_width + added;
            password.insert(at, character);
            added += 1;
        }
    }
    password.into_iter().collect()
}

/// Where the password of the URL `uri` is in its text (after the first `:` of the user info).
fn password_range(uri: &str) -> Option<std::ops::Range<usize>> {
    let start = uri.find("://")? + 3;
    let end = uri[start..].find(['/', '?', '#']).map_or(uri.len(), |at| start + at);
    let at = start + uri[start..end].rfind('@')?;
    let colon = start + uri[start..at].find(':')?;
    Some(colon + 1..at)
}

/// `text` (a URL) with the part after the first `:` of its user info set to `shown` (as it is
/// written); `None` takes the password out, `:` and all. Text with no password part gets one.
fn set_password_text(text: &str, shown: Option<&str>) -> String {
    match (password_range(text), shown) {
        (Some(range), Some(shown)) => format!("{}{shown}{}", &text[..range.start], &text[range.end..]),
        (Some(range), None) => format!("{}{}", &text[..range.start.saturating_sub(1)], &text[range.end..]),
        (None, Some(shown)) => insert_password(text, shown),
        (None, None) => text.to_owned(),
    }
}

/// `uri` (a URL without a password) with `password` (as it is written) after its user.
fn insert_password(uri: &str, password: &str) -> String {
    let Some(start) = uri.find("://").map(|at| at + 3) else {
        return uri.to_owned();
    };
    let end = uri[start..].find(['/', '?', '#']).map_or(uri.len(), |at| start + at);
    match uri[start..end].rfind('@') {
        Some(at) => format!("{}:{password}{}", &uri[..start + at], &uri[start + at..]),
        None => format!("{}:{password}@{}", &uri[..start], &uri[start..]),
    }
}

/// `password` as a URL writes it (percent-encoded where the user info needs it).
fn encode_password(password: &str) -> String {
    let mut url = url::Url::parse("a://h").expect("a constant URL");
    let _ = url.set_password(Some(&crate::connections::url_userinfo(password)));
    url.password().unwrap_or_default().to_owned()
}

/// A text copied out of the URL box without the mask: the `:` and the mask go, so what is left
/// is the URL without a password (a half-selected mask goes bullet by bullet).
fn without_mask(text: &str) -> String {
    text.replace(&format!(":{URL_PASSWORD_MASK}"), "").replace('•', "")
}

/// Copy / Cut in the URL box while the password is hidden: the clipboard gets the selection
/// without the mask. A selection without it is left to the box.
fn copy_url_selection(
    uri: &Entity<InputState>,
    revealed: &Cell<bool>,
    cut: bool,
    window: &mut Window,
    cx: &mut App,
) {
    if revealed.get() || !uri.read(cx).focus_handle(cx).is_focused(window) {
        return;
    }
    let selected = uri.read(cx).selected_text().to_string();
    if !selected.contains('•') {
        return;
    }
    cx.stop_propagation();
    let text = without_mask(&selected);
    if !text.is_empty() {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
    }
    if cut {
        window.dispatch_action(Box::new(gpui_component::input::Backspace), cx);
    }
}

/// What a URL says: `Ok(Some(form))` the fields of a URL for `kind`, `Ok(None)` a cluster URL
/// (`mongodb+srv`, several hosts) that has no fields, `Err` what is wrong with it.
fn parse_url(kind: ConnectionKind, uri: &str) -> Result<Option<ConnectionFormState>, String> {
    crate::connections::validate_uri(kind, uri)?;
    if kind == ConnectionKind::Mongodb && is_mongodb_cluster_uri(uri) {
        return Ok(None);
    }
    let mut form = ConnectionFormState { kind, uri: uri.to_owned(), use_uri: true, ..Default::default() };
    form.parse_uri_fields();
    if form.use_uri {
        return Err(t!("connection_form.invalid_uri").into_owned());
    }
    Ok(Some(form))
}

/// The database type a URL's scheme names (`http(s)` is ClickHouse's too, but names no database).
pub(crate) fn kind_named_by(uri: &str) -> Option<ConnectionKind> {
    let (scheme, rest) = uri.split_once("://")?;
    if rest.is_empty() {
        return None;
    }
    Some(match scheme.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" => ConnectionKind::Postgres,
        "mysql" => ConnectionKind::Mysql,
        "mariadb" => ConnectionKind::Mariadb,
        "mongodb" | "mongodb+srv" => ConnectionKind::Mongodb,
        "redis" | "rediss" => ConnectionKind::Redis,
        "clickhouse" => ConnectionKind::Clickhouse,
        "sqlserver" | "mssql" => ConnectionKind::Mssql,
        "db2" => ConnectionKind::Db2,
        "firebird" => ConnectionKind::Firebird,
        "trino" => ConnectionKind::Trino,
        "cassandra" => ConnectionKind::Cassandra,
        "elasticsearch" | "opensearch" => ConnectionKind::Elasticsearch,
        "kafka" => ConnectionKind::Kafka,
        "nats" => ConnectionKind::Nats,
        "dynamodb" => ConnectionKind::Dynamodb,
        _ => return None,
    })
}

/// One overridable setting on the Overrides tab.
#[derive(Clone)]
struct OverrideRow {
    descriptor: &'static SettingDescriptor,
    /// "Use global" is unchecked: the connection has its own value.
    custom: Rc<Cell<bool>>,
    /// The own value of a toggle.
    toggle: Rc<Cell<bool>>,
    /// The own value of a number.
    input: Option<Entity<InputState>>,
    /// The own value of a time zone: the zone and the searchable list that picks it.
    zone: Option<ZonePick>,
}

/// The picker of a time zone row of the Overrides tab.
#[derive(Clone)]
struct ZonePick {
    zone: Rc<RefCell<crate::time_zone::Zone>>,
    select: Entity<SelectState<SearchableVec<gpui::SharedString>>>,
}

/// How the global value reads in "Use global (...)".
/// A picker category's name in the interface language (`label` is the English one, kept for searching).
fn category_label(category: PickerCategory) -> std::borrow::Cow<'static, str> {
    match category {
        PickerCategory::Relational => t!("connection_dialog.category_relational"),
        PickerCategory::Analytics => t!("connection_dialog.category_analytics"),
        PickerCategory::Lightweight => t!("connection_dialog.category_lightweight"),
        PickerCategory::DocsCacheSearch => t!("connection_dialog.category_docs_cache_search"),
        PickerCategory::GraphVector => t!("connection_dialog.category_graph_vector"),
        PickerCategory::TimeSeries => t!("connection_dialog.category_time_series"),
        PickerCategory::MessageQueues => t!("connection_dialog.category_message_queues"),
        PickerCategory::RegistryConfig => t!("connection_dialog.category_registry_config"),
    }
}

/// The select of a time zone override with `chosen` picked.
fn zone_pick(chosen: crate::time_zone::Zone, window: &mut Window, cx: &mut App) -> ZonePick {
    let choices = Rc::new(crate::time_zone::ZoneChoices::new(true));
    let row = choices.index_of(&chosen);
    let select = cx.new(|cx| {
        SelectState::new(
            SearchableVec::new(choices.labels.clone()),
            row.map(|row| gpui_component::IndexPath::default().row(row)),
            window,
            cx,
        )
        .searchable(true)
    });
    let zone = Rc::new(RefCell::new(chosen));
    cx.subscribe(&select, {
        let (zone, choices) = (zone.clone(), choices.clone());
        move |_, event: &SelectEvent<SearchableVec<gpui::SharedString>>, cx| {
            if let SelectEvent::Confirm(Some(label)) = event {
                if let Some(picked) = choices.zone_of(label) {
                    *zone.borrow_mut() = picked.clone();
                    cx.refresh_windows();
                }
            }
        }
    })
    .detach();
    ZonePick { zone, select }
}

fn global_label(descriptor: &SettingDescriptor, settings: &Settings) -> String {
    match descriptor.get(settings) {
        Value::Text(text) if matches!(descriptor.kind, Kind::Zone) => {
            let choices = crate::time_zone::ZoneChoices::new(true);
            let zone = crate::time_zone::Zone::from(text);
            choices.index_of(&zone).map_or_else(|| zone.text().into_owned(), |row| choices.labels[row].to_string())
        }
        Value::Bool(true) => t!("connection_dialog.global_on").into_owned(),
        Value::Bool(false) => t!("connection_dialog.global_off").into_owned(),
        Value::Number(number) => format_number(number),
        Value::Text(text) => text,
        Value::Choice(id) => id.into(),
    }
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        value.to_string()
    }
}

/// What a connection type does, for the line under the Environment select.
fn preset_summary(ty: &ConnectionType) -> String {
    let mut parts = Vec::new();
    if ty.confirm_execute {
        parts.push("asks before running SQL");
    }
    if ty.confirm_data_change {
        parts.push("asks before applying data changes");
    }
    if ty.read_only {
        parts.push("blocks writes (read-only)");
    }
    if parts.is_empty() {
        format!("{}: no safety presets.", ty.name)
    } else {
        format!("{}: {}.", ty.name, parts.join(", "))
    }
}

fn input(window: &mut Window, cx: &mut App, value: &str, masked: bool) -> Entity<InputState> {
    let value = value.to_string();
    cx.new(move |cx| {
        InputState::new(window, cx)
            .default_value(value)
            .masked(masked)
    })
}

/// The name the "new file" dialog suggests for a file database.
fn new_file_name(kind: ConnectionKind) -> &'static str {
    if kind == ConnectionKind::Duckdb {
        "database.duckdb"
    } else {
        "database.sqlite"
    }
}

fn replace_input(input: &Entity<InputState>, value: &str, window: &mut Window, cx: &mut App) {
    let value = value.to_string();
    input.update(cx, |state, cx| state.set_value(value, window, cx));
}

#[allow(clippy::too_many_arguments)] // each parameter is one input of the operation; a parameter struct would only rename the list
fn database_picker(
    selected: Chosen,
    search: Entity<InputState>,
    filter: Rc<RefCell<String>>,
    (category, view): (Rc<Cell<PickerCategory>>, Rc<Cell<PickerView>>),
    step: Rc<Cell<ConnectionDialogStep>>,
    on_select: OnKindSelected,
    drivers: DriverAvailability,
    height: Pixels,
) -> impl IntoElement {
    let query = filter.borrow().trim().to_ascii_lowercase();
    let search_active = !query.is_empty();
    let visible_categories = PickerCategory::all()
        .into_iter()
        .filter(|candidate| {
            (search_active || *candidate == category.get())
                && connection_picker_catalog::available_entries(*candidate, &drivers)
                    .any(|entry| connection_picker_catalog::matches_query(entry, &query))
        })
        .collect::<Vec<_>>();

    let mut results = div()
        .debug_selector(|| "connection-picker-results".into())
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .gap(px(16.0))
        .overflow_y_scrollbar();
    if search_active {
        results = results.child(
            div()
                .text_size(px(13.0))
                .font_semibold()
                .text_color(theme::text())
                .child(t!("settings.search_results")),
        );
    }
    for candidate in visible_categories.iter().copied() {
        let entries = connection_picker_catalog::available_entries(candidate, &drivers)
            .filter(|entry| connection_picker_catalog::matches_query(*entry, &query))
            .collect::<Vec<_>>();
        let mut section = div().flex().flex_col().gap(px(8.0));
        if search_active {
            section = section.child(
                div()
                    .text_size(px(12.0))
                    .font_semibold()
                    .text_color(theme::text_muted())
                    .child(category_label(candidate)),
            );
        }
        if view.get() == PickerView::Grid {
            let mut grid = div()
                .debug_selector(|| "connection-picker-grid".into())
                .flex()
                .flex_wrap()
                .w_full()
                .gap(px(8.0));
            for entry in entries {
                grid = grid.child(picker_tile(
                    entry,
                    not_installed_driver(entry, &drivers),
                    selected.clone(),
                    category.clone(),
                    step.clone(),
                    on_select.clone(),
                ));
            }
            section = section.child(grid);
        } else {
            let mut list = div()
                .debug_selector(|| "connection-picker-list".into())
                .flex()
                .flex_col()
                .gap(px(6.0));
            for entry in entries {
                list = list.child(picker_row(
                    entry,
                    not_installed_driver(entry, &drivers),
                    selected.clone(),
                    category.clone(),
                    step.clone(),
                    on_select.clone(),
                ));
            }
            section = section.child(list);
        }
        results = results.child(section);
    }

    let results = if visible_categories.is_empty() {
        div()
            .debug_selector(|| "connection-picker-empty".into())
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.0))
            .text_color(theme::text_muted())
            .child(if search_active {
                t!("connection_dialog.no_matching_databases")
            } else {
                t!("connection_dialog.no_database_types_available_in_this_category_yet")
            })
            .into_any_element()
    } else {
        results.into_any_element()
    };

    let mut categories = div()
        .debug_selector(|| "connection-picker-categories".into())
        .w(px(160.0))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .border_r_1()
        .border_color(theme::border())
        .pr(px(8.0));
    for candidate in PickerCategory::all()
        .into_iter()
        .filter(|candidate| candidate.has_available(&drivers))
    {
        let selected_category = category.get() == candidate && !search_active;
        categories = categories.child(
            Button::new(picker_category_selector(candidate))
                .debug_selector(move || picker_category_selector(candidate).into())
                .w(px(152.0))
                .h(px(32.0))
                .px(px(10.0))
                .justify_start()
                .compact()
                .ghost()
                .selected(selected_category)
                .tooltip(category_label(candidate))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_left()
                        .text_size(px(14.0))
                        .text_color(if selected_category {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .child(category_label(candidate)),
                )
                .on_click({
                    let category = category.clone();
                    move |_, _, cx| {
                        category.set(candidate);
                        cx.refresh_windows();
                    }
                }),
        );
    }

    div()
        .debug_selector(|| "connection-picker".into())
        .h(height)
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            div()
                .debug_selector(|| "connection-picker-toolbar".into())
                .flex()
                .items_center()
                .h(px(32.0))
                .gap(px(8.0))
                .child(
                    div()
                        .debug_selector(|| "connection-picker-view-switch".into())
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .h(px(28.0))
                        .rounded(px(6.0))
                        .overflow_hidden()
                        .border_1()
                        .border_color(theme::border())
                        .child(view_toggle_button(
                            "connection-picker-grid-toggle",
                            "icons/layout-dashboard.svg",
                            t!("connection_dialog.grid_view"),
                            view.get() == PickerView::Grid,
                            view.clone(),
                            PickerView::Grid,
                        ))
                        .child(div().w(px(1.0)).h_full().flex_shrink_0().bg(theme::border()))
                        .child(view_toggle_button(
                            "connection-picker-list-toggle",
                            "icons/list-ordered.svg",
                            t!("connection_dialog.list_view"),
                            view.get() == PickerView::List,
                            view.clone(),
                            PickerView::List,
                        )),
                )
                .child(
                    div()
                        .debug_selector(|| "connection-picker-search".into())
                        .w(px(260.0))
                        .child(
                            Input::new(&search)
                                .prefix(Icon::empty().path("icons/search.svg").size(px(14.0)))
                                .appearance(true),
                        ),
                ),
        )
        .child(
            div()
                .debug_selector(|| "connection-picker-body".into())
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .gap(px(18.0))
                .overflow_hidden()
                .child(categories)
                .child(results),
        )
}

fn view_toggle_button(
    id: &'static str,
    icon: &'static str,
    tooltip: std::borrow::Cow<'static, str>,
    active: bool,
    view: Rc<Cell<PickerView>>,
    target: PickerView,
) -> Button {
    Button::new(id)
        .debug_selector(move || id.into())
        .icon(
            Icon::empty()
                .path(icon)
                .size(px(14.0))
                .text_color(if active { theme::text() } else { theme::text_muted() }),
        )
        .compact()
        .ghost()
        .selected(active)
        .rounded(px(0.0))
        .w(px(28.0))
        .h(px(26.0))
        .tooltip(tooltip)
        .on_click(move |_, _, cx| {
            view.set(target);
            cx.refresh_windows();
        })
}

/// The name of the driver `entry` needs when it is not installed yet. Several tiles can share one
/// driver (Neon and PostgreSQL), so the mark and the tooltip name it.
fn not_installed_driver(entry: PickerEntry, drivers: &DriverAvailability) -> Option<&'static str> {
    entry.kind.filter(|_| entry.needs_download(drivers)).map(kind_label)
}

/// The mark of a tile whose driver is not installed yet: a grey cloud with an arrow, "available,
/// not downloaded" (not a warning: a driver installed on demand is the normal state). It is
/// only a hint, not a button (installing is asked for by Next, Test and Save), so a click on it
/// chooses the tile like a click anywhere else on it. In a tile it sits in the corner of the
/// tile's box.
fn not_installed_mark(entry: PickerEntry, corner: bool, driver: &'static str) -> impl IntoElement {
    div()
        .id(gpui::SharedString::from(format!("picker-not-installed-{}", entry.id)))
        .debug_selector(move || format!("connection-picker-not-installed-{}", entry.id))
        .when(corner, |this| this.absolute().top(px(0.0)).right(px(0.0)))
        .flex_shrink_0()
        .size(px(18.0))
        .flex()
        .items_center()
        .justify_center()
        // No box around it: it marks the tile and is not a button of its own.
        .tooltip(move |window, cx| {
            gpui_component::tooltip::Tooltip::new(gpui::SharedString::from(not_installed_tooltip(driver))).build(window, cx)
        })
        .child(Icon::empty().path("icons/cloud-download.svg").size(px(13.0)).text_color(theme::text_muted()))
}

fn not_installed_tooltip(driver: &str) -> String {
    t!("connection_dialog.driver_not_installed_yet", driver = driver).into_owned()
}

/// Tests: the driver name the picker tile `id` shows as not installed under `drivers`.
#[cfg(test)]
pub(crate) fn not_installed_driver_of(id: &str, drivers: &DriverAvailability) -> Option<&'static str> {
    let entry = connection_picker_catalog::all_entries().iter().find(|entry| entry.id == id).copied()?;
    not_installed_driver(entry, drivers)
}

/// Tests: whether `kind` has a tile that shows the not-installed mark under `drivers`.
#[cfg(test)]
pub(crate) fn picker_marks_not_installed(kind: ConnectionKind, drivers: &DriverAvailability) -> bool {
    connection_picker_catalog::entry_for_kind(kind).is_some_and(|entry| not_installed_driver(entry, drivers).is_some())
}

/// Tests: whether the picker lists the tile of `kind` under `drivers`.
#[cfg(test)]
pub(crate) fn picker_lists(kind: ConnectionKind, drivers: &DriverAvailability) -> bool {
    connection_picker_catalog::entry_for_kind(kind).is_some_and(|entry| entry.is_available(drivers))
}

fn picker_tile(
    entry: PickerEntry,
    not_installed: Option<&'static str>,
    selected: Chosen,
    category: Rc<Cell<PickerCategory>>,
    step: Rc<Cell<ConnectionDialogStep>>,
    on_select: OnKindSelected,
) -> Button {
    let is_selected = selected.is(entry);
    picker_button(entry, selected, category, step, on_select)
        .debug_selector(move || picker_selector(entry))
        .relative()
        .w(px(124.0))
        .h(px(100.0))
        .p(px(6.0))
        .outline()
        .selected(is_selected)
        .when_some(not_installed, |this, driver| this.tooltip(not_installed_tooltip(driver)))
        .child(
            // The tile's own box: the Button centres its content in a wrapper,
            // so the corner mark is placed against this one instead.
            div()
                .relative()
                .w(px(108.0))
                .h(px(88.0))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .child(
                    div()
                        .size(px(32.0))
                        .debug_selector(move || picker_logo_selector(entry))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.0))
                        .bg(theme::hover())
                        .child(picker_logo(entry, 24.0)),
                )
                .child(
                    div()
                        .debug_selector(move || {
                            format!("connection-picker-label-{}", entry.id)
                        })
                        .w(px(108.0))
                        .h(px(30.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.0))
                        .line_height(px(15.0))
                        .text_center()
                        .text_color(theme::text())
                        .child(
                            div()
                                .debug_selector(move || {
                                    format!("connection-picker-label-text-{}", entry.id)
                                })
                                .w_full()
                                .whitespace_normal()
                                .child(picker_tile_label(entry.label)),
                        ),
                )
                // Last, so it is drawn over nothing and nothing over it.
                .when_some(not_installed, |this, driver| this.child(not_installed_mark(entry, true, driver))),
        )
}

fn picker_row(
    entry: PickerEntry,
    not_installed: Option<&'static str>,
    selected: Chosen,
    category: Rc<Cell<PickerCategory>>,
    step: Rc<Cell<ConnectionDialogStep>>,
    on_select: OnKindSelected,
) -> Button {
    let is_selected = selected.is(entry);
    picker_button(entry, selected, category, step, on_select)
        .debug_selector(move || picker_selector(entry))
        .w_full()
        .h(px(40.0))
        .px(px(10.0))
        .outline()
        .selected(is_selected)
        .when_some(not_installed, |this, driver| this.tooltip(not_installed_tooltip(driver)))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_start()
                .gap(px(10.0))
                .child(
                    div()
                        .size(px(28.0))
                        .debug_selector(move || picker_logo_selector(entry))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.0))
                        .bg(theme::hover())
                        .child(picker_logo(entry, 18.0)),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(theme::text())
                        .child(entry.label),
                )
                .when_some(not_installed, |this, driver| this.child(not_installed_mark(entry, false, driver))),
        )
}

/// Runs when a picker entry is chosen (updates the config placeholders).
type OnKindSelected = Rc<dyn Fn(ConnectionKind, Option<&'static Preset>, &mut Window, &mut App)>;

/// What the picker has chosen: the driver kind, and the database on top of it when there is one.
#[derive(Clone)]
struct Chosen {
    kind: Rc<Cell<ConnectionKind>>,
    preset: Rc<Cell<Option<&'static Preset>>>,
}

impl Chosen {
    /// `entry` is the one chosen (a preset's tile and its kind's own tile are different entries).
    fn is(&self, entry: PickerEntry) -> bool {
        entry.kind == Some(self.kind.get()) && entry.preset() == self.preset.get()
    }
}

fn picker_button(
    entry: PickerEntry,
    selected: Chosen,
    category: Rc<Cell<PickerCategory>>,
    step: Rc<Cell<ConnectionDialogStep>>,
    on_select: OnKindSelected,
) -> Button {
    let button = Button::new(entry.id);
    if !entry.is_supported() {
        // Listed with the catalog, but dimmed and not selectable.
        return button.disabled(true).tooltip(t!("connection_dialog.not_supported_yet"));
    }
    button.on_click(move |event, window, cx| {
        let Some(kind) = entry.kind else {
            return;
        };
        selected.kind.set(kind);
        selected.preset.set(entry.preset());
        on_select(kind, entry.preset(), window, cx);
        // The tile's own category: a preset sits in another one than its kind's (TimescaleDB, Redshift), and the
        // selection would leave the list on screen otherwise.
        category.set(entry.category);
        if event.click_count() >= 2 {
            step.set(ConnectionDialogStep::Config);
        }
        cx.refresh_windows();
    })
}

fn database_logo(kind: ConnectionKind, size: f32) -> impl IntoElement {
    if let Some(asset) = database_asset(kind) {
        return crate::brand_logo::brand_logo(asset, size).into_any_element();
    }
    monogram_logo(kind_label(kind), size).into_any_element()
}

fn database_asset(kind: ConnectionKind) -> Option<&'static str> {
    match kind {
        ConnectionKind::Postgres => Some("icons/postgres.svg"),
        ConnectionKind::Sqlite => Some("icons/sqlite.svg"),
        ConnectionKind::Duckdb => Some("icons/duckdb.svg"),
        ConnectionKind::Mongodb => Some("icons/mongodb.svg"),
        ConnectionKind::Clickhouse => Some("icons/clickhouse.svg"),
        ConnectionKind::Redis => Some("icons/redis.svg"),
        ConnectionKind::Mysql => Some("icons/mysql-mark.svg"),
        ConnectionKind::Mariadb => Some("icons/mariadb.svg"),
        ConnectionKind::Mssql => Some("icons/sql-server.svg"),
        ConnectionKind::Oracle => Some("icons/oracle.svg"),
        ConnectionKind::Db2 => Some("icons/db2.svg"),
        ConnectionKind::Firebird => Some("icons/firebird.svg"),
        ConnectionKind::Trino => Some("icons/trino.svg"),
        ConnectionKind::Cassandra => Some("icons/cassandra.svg"),
        ConnectionKind::Elasticsearch => Some("icons/elasticsearch.svg"),
        ConnectionKind::Kafka => Some("icons/kafka.svg"),
        ConnectionKind::Nats => Some("icons/nats.svg"),
        ConnectionKind::Dynamodb => Some("icons/dynamodb.svg"),
    }
}

/// The logo of a chosen kind, or of the database chosen on top of it (its own mark, else its
/// monogram: never the kind's logo, which would say it is another database).
fn chosen_logo(kind: ConnectionKind, chosen: Option<&'static Preset>, size: f32) -> AnyElement {
    let Some(preset) = chosen else {
        return database_logo(kind, size).into_any_element();
    };
    match connection_picker_catalog::logo_asset(preset.id) {
        Some(asset) => crate::brand_logo::brand_logo(asset, size).into_any_element(),
        None => monogram_logo(connection_picker_catalog::monogram_of(preset.id), size).into_any_element(),
    }
}

fn picker_logo(entry: PickerEntry, size: f32) -> AnyElement {
    picker_logo_asset(entry)
        .map(|asset| crate::brand_logo::brand_logo(asset, size).into_any_element())
        .unwrap_or_else(|| monogram_logo(entry.monogram, size).into_any_element())
}

fn picker_logo_asset(entry: PickerEntry) -> Option<&'static str> {
    connection_picker_catalog::logo_asset(entry.id)
        .or_else(|| entry.kind.filter(|_| entry.preset().is_none()).and_then(database_asset))
}

fn picker_tile_label(label: &'static str) -> &'static str {
    match label {
        "Custom (MySQL)" => "Custom\n(MySQL)",
        "Custom (PostgreSQL)" => "Custom\n(PostgreSQL)",
        _ => label,
    }
}

fn monogram_logo(label: &'static str, size: f32) -> impl IntoElement {
    div()
        .text_size(px((size * 0.48).min(14.0)))
        .font_semibold()
        .text_color(theme::text())
        .child(label)
}

#[cfg(test)]
fn uri_for_url_mode(form: &ConnectionFormState) -> Result<String, String> {
    if form.kind == ConnectionKind::Mongodb && is_mongodb_cluster_uri(&form.uri) {
        return Ok(crate::connections::normalize_uri_scheme(&form.uri));
    }
    form.generated_uri()
}

fn is_mongodb_cluster_uri(uri: &str) -> bool {
    let uri = uri.trim();
    if uri
        .get(..14)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("mongodb+srv://"))
    {
        return true;
    }
    let Some((scheme, authority_and_rest)) = uri.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("mongodb") {
        return false;
    }
    let authority = authority_and_rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let hosts = authority
        .rsplit_once('@')
        .map(|(_, hosts)| hosts)
        .unwrap_or(authority);
    hosts.contains(',')
}

fn category_for_kind(kind: ConnectionKind) -> PickerCategory {
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird => PickerCategory::Relational,
        ConnectionKind::Clickhouse | ConnectionKind::Duckdb | ConnectionKind::Trino => PickerCategory::Analytics,
        ConnectionKind::Sqlite => PickerCategory::Lightweight,
        ConnectionKind::Mongodb | ConnectionKind::Redis | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Dynamodb => PickerCategory::DocsCacheSearch,
        ConnectionKind::Kafka => PickerCategory::MessageQueues,
        ConnectionKind::Nats => PickerCategory::MessageQueues,
    }
}

fn picker_category_selector(category: PickerCategory) -> &'static str {
    match category {
        PickerCategory::Relational => "connection-picker-category-relational",
        PickerCategory::Analytics => "connection-picker-category-analytics",
        PickerCategory::Lightweight => "connection-picker-category-lightweight",
        PickerCategory::DocsCacheSearch => "connection-picker-category-docs-cache-search",
        PickerCategory::GraphVector => "connection-picker-category-graph-vector",
        PickerCategory::TimeSeries => "connection-picker-category-time-series",
        PickerCategory::MessageQueues => "connection-picker-category-message-queues",
        PickerCategory::RegistryConfig => "connection-picker-category-registry-config",
    }
}

fn picker_logo_selector(entry: PickerEntry) -> String {
    format!("connection-picker-logo-{}", entry.id)
}

fn picker_selector(entry: PickerEntry) -> String {
    format!("connection-picker-{}", entry.id)
}

pub(crate) fn kind_label(kind: ConnectionKind) -> &'static str {
    match kind {
        ConnectionKind::Postgres => "PostgreSQL",
        ConnectionKind::Sqlite => "SQLite",
        ConnectionKind::Mongodb => "MongoDB",
        ConnectionKind::Mysql => "MySQL",
        ConnectionKind::Mariadb => "MariaDB",
        ConnectionKind::Redis => "Redis",
        ConnectionKind::Clickhouse => "ClickHouse",
        ConnectionKind::Duckdb => "DuckDB",
        ConnectionKind::Mssql => "SQL Server",
        ConnectionKind::Oracle => "Oracle",
        ConnectionKind::Db2 => "IBM Db2",
        ConnectionKind::Firebird => "Firebird",
        ConnectionKind::Trino => "Trino",
        ConnectionKind::Cassandra => "Cassandra",
        ConnectionKind::Elasticsearch => "Elasticsearch",
        ConnectionKind::Kafka => "Apache Kafka",
        ConnectionKind::Nats => "NATS",
        ConnectionKind::Dynamodb => "DynamoDB",
    }
}

pub(crate) const LABEL_WIDTH: f32 = 144.0;

/// What a person connecting to `preset` needs to know that the fields do not say: how its user or its server is set up, and what
/// the app leaves off for it (see `engine_connect::preset::Quirk`) and why.
fn preset_note(preset: &Preset) -> Option<String> {
    Some(match preset.id {
        "oceanbase" => t!("connection_dialog.preset_note_oceanbase").into_owned(),
        "databend" => t!("connection_dialog.preset_note_databend").into_owned(),
        "pglite" => t!("connection_dialog.preset_note_pglite").into_owned(),
        "polardbmysql" | "polardbpostgres" => t!("connection_dialog.preset_note_polardb").into_owned(),
        "opengauss" => t!("connection_dialog.preset_note_opengauss").into_owned(),
        _ => return None,
    })
}

fn config_row(
    label: std::borrow::Cow<'static, str>,
    selector: &'static str,
    control: impl IntoElement,
) -> AnyElement {
    config_row_aligned(label, selector, control, false)
}

/// A row whose control may take more than one line (an input and a hint under it): the label stays on the
/// first line, level with the input, instead of centring on the whole control.
fn config_row_top(
    label: std::borrow::Cow<'static, str>,
    selector: &'static str,
    control: impl IntoElement,
) -> AnyElement {
    config_row_aligned(label, selector, control, true)
}

/// The height of the single-line controls (an input, a select) the label of a [`config_row_top`] is centred on.
const CONFIG_CONTROL_HEIGHT: f32 = 32.0;

fn config_row_aligned(
    label: std::borrow::Cow<'static, str>,
    selector: &'static str,
    control: impl IntoElement,
    top: bool,
) -> AnyElement {
    let label_selector = format!("{selector}-label");
    let text_selector = format!("{selector}-label-text");
    div()
        .debug_selector(move || selector.into())
        .flex()
        .when(top, |this| this.items_start())
        .when(!top, |this| this.items_center())
        .gap(px(12.0))
        .child(
            div()
                .debug_selector(move || label_selector.clone())
                .w(px(LABEL_WIDTH))
                .flex_shrink_0()
                .when(top, |this| this.min_h(px(CONFIG_CONTROL_HEIGHT)).flex().items_center())
                .text_size(px(14.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme::text())
                // A label wider than the column wraps inside it instead of running under the control.
                .child(
                    div()
                        .debug_selector(move || text_selector.clone())
                        .w_full()
                        .min_w(px(0.0))
                        .whitespace_normal()
                        .child(label),
                ),
        )
        .child(div().flex_1().min_w(px(0.0)).child(control))
        .into_any_element()
}

fn notice(selector: &'static str, text: std::borrow::Cow<'static, str>) -> AnyElement {
    div()
        .debug_selector(move || selector.into())
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(theme::border())
        .bg(theme::surface())
        .text_size(px(12.0))
        .text_color(theme::text_muted())
        .child(text)
        .into_any_element()
}

fn is_hex_color(text: &str) -> bool {
    text.len() == 7
        && text.starts_with('#')
        && text[1..].bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_preset_color(value: &str) -> bool {
    COLOR_SWATCHES
        .iter()
        .any(|(preset, _)| preset.eq_ignore_ascii_case(value))
}

fn parse_swatch(value: &str) -> Option<gpui::Rgba> {
    is_hex_color(value)
        .then(|| u32::from_str_radix(&value[1..], 16).ok())
        .flatten()
        .map(gpui::rgb)
}

fn config_type_selector(
    (kind, chosen): (ConnectionKind, Option<&'static Preset>),
    step: Rc<Cell<ConnectionDialogStep>>,
    dialog_id: u64,
    scenario_enabled: bool,
) -> AnyElement {
    #[cfg(not(feature = "ui-scenarios"))]
    let _ = scenario_enabled;
    #[cfg(not(feature = "ui-scenarios"))]
    let _ = dialog_id;
    let button = Button::new("connection-config-type-control")
        .debug_selector(|| "connection-config-type-control".into())
        .w_full()
        .h(px(32.0))
        .px(px(10.0))
        .justify_start()
        .gap(px(8.0))
        .outline()
        .child(chosen_logo(kind, chosen, 18.0))
        .child(
            div()
                .flex_1()
                .text_size(px(14.0))
                .text_color(theme::text())
                .child(chosen.map_or_else(|| kind_label(kind), |preset| preset.label)),
        )
        .child(
            Icon::empty()
                .path("icons/pencil.svg")
                .size(px(13.0))
                .text_color(theme::text_muted()),
        )
        .on_click(move |_, _, cx| {
            step.set(ConnectionDialogStep::Picker);
            cx.refresh_windows();
        });
    #[cfg(feature = "ui-scenarios")]
    {
        div()
            .on_children_prepainted(move |children, window, _| {
                if !scenario_enabled {
                    return;
                }
                if let [bounds] = children.as_slice() {
                    crate::ui_scenario::emit_ui_bounds(
                        "connection-config-type-control",
                        "config",
                        dialog_id,
                        *bounds,
                        true,
                        window,
                    );
                }
            })
            .child(button)
            .into_any_element()
    }
    #[cfg(not(feature = "ui-scenarios"))]
    {
        button.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[test]
    fn new_connection_picker_keeps_driver_availability_truthful() {
        assert!(ConnectionKind::Postgres.is_supported());
        assert!(ConnectionKind::Sqlite.is_supported());
        assert!(ConnectionKind::Mongodb.is_supported());
        assert!(ConnectionKind::Mysql.is_supported());
        assert!(ConnectionKind::Mariadb.is_supported());
        assert!(ConnectionKind::Clickhouse.is_supported());
        assert!(ConnectionKind::Redis.is_supported());
    }

    #[test]
    fn picker_uses_matching_brand_assets_for_every_available_logo() {
        for (id, asset) in [
            ("mysql", "icons/mysql.svg"),
            ("custom-mysql", "icons/mysql.svg"),
            ("postgres", "icons/postgres.svg"),
            ("custom-postgresql", "icons/postgres.svg"),
            ("mariadb", "icons/mariadb.svg"),
            ("sql-server", "icons/sql-server.svg"),
            ("oracle", "icons/oracle.svg"),
            ("firebird", "icons/firebird.svg"),
            ("trino", "icons/trino.svg"),
            ("cockroachdb", "icons/cockroachlabs.svg"),
            ("cloud-spanner", "icons/cloud-spanner.svg"),
            ("db2", "icons/db2.svg"),
            ("informix", "icons/informix.svg"),
            ("iris", "icons/iris.svg"),
            ("intersystems-cache", "icons/iris.svg"),
            ("dolt", "icons/dolt.svg"),
            ("tidb", "icons/tidb.svg"),
            ("yugabytedb", "icons/yugabytedb.svg"),
            ("singlestore", "icons/singlestore.svg"),
            ("planetscale", "icons/planetscale.svg"),
            ("neon", "icons/neon.svg"),
            ("supabase", "icons/supabase.svg"),
            ("azuresql", "icons/azure-sql.svg"),
            ("doris", "icons/apache-doris.svg"),
            ("timescaledb", "icons/timescale.svg"),
            ("ferretdb", "icons/ferretdb.svg"),
            ("materialize", "icons/materialize.svg"),
            ("questdb", "icons/questdb.svg"),
            ("starrocks", "icons/starrocks.svg"),
            ("oceanbase", "icons/oceanbase.svg"),
            ("databend", "icons/databend.svg"),
            ("pglite", "icons/pglite.svg"),
            ("valkey", "icons/valkey.svg"),
            ("redshift", "icons/redshift.svg"),
            ("elasticache", "icons/elasticache.svg"),
            ("memorydb", "icons/memorydb.svg"),
            ("opengauss", "icons/opengauss.svg"),
            ("dragonfly", "icons/dragonfly.svg"),
            ("keydb", "icons/keydb.svg"),
            ("polardbmysql", "icons/polardb.svg"),
            ("polardbpostgres", "icons/polardb.svg"),
        ] {
            let entry = connection_picker_catalog::all_entries()
                .iter()
                .find(|entry| entry.id == id)
                .expect("catalog entry should exist");
            assert_eq!(picker_logo_asset(*entry), Some(asset));
            assert!(crate::assets::asset(asset).is_some(), "{asset} is not in the asset source");
        }
        // Every database the app can open has a picture; the letters are left for the ones it cannot.
        for entry in connection_picker_catalog::all_entries().iter().filter(|entry| entry.is_supported()) {
            let asset = picker_logo_asset(*entry).unwrap_or_else(|| panic!("{} has no picture", entry.label));
            assert!(crate::assets::asset(asset).is_some(), "{asset} is not in the asset source");
        }
        // JDBCX's logo embeds a raster image, which the SVG renderer here
        // does not draw, so it keeps its monogram.
        let jdbcx = connection_picker_catalog::all_entries()
            .iter()
            .find(|entry| entry.id == "jdbcx")
            .expect("JDBCX should be catalogued");
        assert_eq!(connection_picker_catalog::logo_asset(jdbcx.id), None);
    }

    #[test]
    fn picker_tile_labels_break_before_parenthesized_subtypes() {
        assert_eq!(picker_tile_label("Custom (MySQL)"), "Custom\n(MySQL)");
        assert_eq!(
            picker_tile_label("Custom (PostgreSQL)"),
            "Custom\n(PostgreSQL)"
        );
        assert_eq!(
            picker_tile_label("InterSystems Caché"),
            "InterSystems Caché"
        );
    }

    #[gpui::test]
    fn picker_selects_redis_now_that_its_driver_route_is_enabled(cx: &mut TestAppContext) {
        cx.update(|app| {
                gpui_component::init(app);
                // Dialog slide-in is a wall-clock animation; end it immediately.
                app.set_reduce_motion(true);
            });
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });

        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Redis);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            assert!(inputs.picker_selection_is_visible());
        });
    }

    /// A preset tile is clicked like any other: the kind, the preset and the port / user / database a
    /// new connection starts with follow, only the chosen tile is selected (TiDB's and MySQL's are
    /// both MySQL), the choice is saved as the record's preset, and the dialog of that record opens
    /// on it again. Picking the plain kind afterwards takes the suggestions back out.
    #[gpui::test]
    fn picking_a_preset_sets_its_defaults_and_is_saved_with_the_connection(cx: &mut TestAppContext) {
        cx.update(|app| {
            gpui_component::init(app);
            app.set_reduce_motion(true);
        });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app).view().clone().downcast::<crate::app::AppRoot>().expect("root should contain AppRoot")
        });
        let holder = Rc::new(RefCell::new(None));
        let held = holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            held.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| dialog.w(px(880.0)).title("New Connection").child(inputs.render()));
        });
        fn settle(app: &Entity<crate::app::AppRoot>, cx: &mut gpui::VisualTestContext) {
            for _ in 0..2 {
                app.update(cx, |_, cx| cx.notify());
                cx.update(|window, _| window.refresh());
                cx.run_until_parked();
            }
        }
        fn click(app: &Entity<crate::app::AppRoot>, cx: &mut gpui::VisualTestContext, selector: &'static str) {
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is shown"));
            cx.simulate_click(bounds.center(), Default::default());
            settle(app, cx);
        }
        settle(&app, cx);
        let inputs = holder.borrow().clone().expect("the dialog's inputs");

        click(&app, cx, "connection-picker-tidb");
        assert_eq!((inputs.kind.get(), inputs.preset.get().map(|preset| preset.id)), (ConnectionKind::Mysql, Some("tidb")));
        assert_eq!((text_of(cx, &inputs.port), text_of(cx, &inputs.username)), ("4000".to_string(), "root".to_string()));
        assert!(inputs.picker_selection_is_visible());

        // The plain MySQL tile is another choice of the same kind: the suggestions go with the preset.
        click(&app, cx, "connection-picker-mysql");
        assert_eq!((inputs.kind.get(), inputs.preset.get()), (ConnectionKind::Mysql, None));
        assert_eq!((text_of(cx, &inputs.port), text_of(cx, &inputs.username)), (String::new(), String::new()));

        click(&app, cx, "connection-picker-cockroachdb");
        assert_eq!((inputs.kind.get(), inputs.preset.get().map(|preset| preset.id)), (ConnectionKind::Postgres, Some("cockroachdb")));
        assert_eq!(
            (text_of(cx, &inputs.port), text_of(cx, &inputs.username), text_of(cx, &inputs.database)),
            ("26257".to_string(), "root".to_string(), "defaultdb".to_string())
        );
        // A value the user typed is not overwritten by the next preset.
        cx.update(|window, app| {
            replace_input(&inputs.username, "alice", window, app);
        });
        click(&app, cx, "connection-picker-yugabytedb");
        assert_eq!((text_of(cx, &inputs.port), text_of(cx, &inputs.username)), ("5433".to_string(), "alice".to_string()));

        // Saved: the driver kind stays the record's type, the preset is one key of its settings, and a
        // dialog opened on that record is on the preset again.
        cx.update(|window, app| {
            replace_input(&inputs.name, "Warehouse", window, app);
            replace_input(&inputs.host, "db.example.com", window, app);
        });
        let record = cx.read(|app| {
            let mut form = inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Postgres));
            form.to_record_saving(1.0, None, true).expect("the form saves")
        });
        assert_eq!(record.db_type, "postgresql");
        assert!(record.uri.starts_with("postgresql://alice@db.example.com:5433/"), "{}", record.uri);
        assert_eq!(engine_connect::preset::of_network_json(&record.network_settings_json).map(|preset| preset.id), Some("yugabytedb"));
        let saved = crate::connections::SavedConnection::from_record(&record);
        assert_eq!(saved.preset.map(|preset| preset.label), Some("YugabyteDB"));
        let reopened = ConnectionFormState::from_saved(&saved);
        assert_eq!(reopened.preset.map(|preset| preset.id), Some("yugabytedb"));
        let again = reopened.clone().to_record_saving(2.0, Some(&record), true).expect("the form saves");
        assert_eq!(again.network_settings_json, record.network_settings_json, "saving the form again changes nothing");
        // Typing a URL of another kind drops a preset that does not fit it.
        cx.update(|window, app| inputs.switch_kind(ConnectionKind::Mysql, window, app));
        assert_eq!(inputs.preset.get(), None);
    }

    /// The presets of the cloud, analytics, time-series and cache services: each tile is in its category, fills the port, user and
    /// database of its service, and a Redis service that takes only TLS starts with Secure on (the URI says `rediss://`).
    #[gpui::test]
    fn the_service_presets_start_with_their_own_defaults_and_tls(cx: &mut TestAppContext) {
        cx.update(|app| {
            gpui_component::init(app);
            app.set_reduce_motion(true);
        });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app).view().clone().downcast::<crate::app::AppRoot>().expect("root should contain AppRoot")
        });
        let holder = Rc::new(RefCell::new(None));
        let held = holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            held.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| dialog.w(px(880.0)).title("New Connection").child(inputs.render()));
        });
        fn settle(app: &Entity<crate::app::AppRoot>, cx: &mut gpui::VisualTestContext) {
            for _ in 0..2 {
                app.update(cx, |_, cx| cx.notify());
                cx.update(|window, _| window.refresh());
                cx.run_until_parked();
            }
        }
        fn click(app: &Entity<crate::app::AppRoot>, cx: &mut gpui::VisualTestContext, selector: String) {
            let selector: &'static str = Box::leak(selector.into_boxed_str());
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is shown"));
            cx.simulate_click(bounds.center(), Default::default());
            settle(app, cx);
        }
        settle(&app, cx);
        let inputs = holder.borrow().clone().expect("the dialog's inputs");
        let category_slug = |category: connection_picker_catalog::PickerCategory| {
            match category {
                connection_picker_catalog::PickerCategory::Relational => "relational",
                connection_picker_catalog::PickerCategory::Analytics => "analytics",
                connection_picker_catalog::PickerCategory::TimeSeries => "time-series",
                connection_picker_catalog::PickerCategory::Lightweight => "lightweight",
                connection_picker_catalog::PickerCategory::DocsCacheSearch => "docs-cache-search",
                _ => unreachable!("no service preset in this category"),
            }
        };

        for (id, port, user, database) in [
            ("redshift", "5439", "awsuser", "dev"),
            ("neon", "5432", "neondb_owner", "neondb"),
            ("supabase", "5432", "postgres", "postgres"),
            ("materialize", "6875", "materialize", "materialize"),
            ("questdb", "8812", "admin", "qdb"),
            ("starrocks", "9030", "root", ""),
            ("doris", "9030", "root", ""),
            ("oceanbase", "2881", "root@test", ""),
            ("databend", "3307", "root", ""),
            ("pglite", "5432", "postgres", "postgres"),
            ("polardbmysql", "3306", "", ""),
            ("polardbpostgres", "5432", "", ""),
            ("opengauss", "5432", "gaussdb", "postgres"),
            ("singlestore", "3306", "root", ""),
            ("planetscale", "3306", "", ""),
            ("azuresql", "1433", "", ""),
            ("elasticache", "6379", "", ""),
            ("memorydb", "6379", "", ""),
        ] {
            let entry = connection_picker_catalog::all_entries().iter().find(|entry| entry.id == id).copied().expect("a tile");
            click(&app, cx, format!("connection-picker-category-{}", category_slug(entry.category)));
            click(&app, cx, format!("connection-picker-{id}"));
            let chosen = inputs.preset.get().expect(id);
            assert_eq!((chosen.id, chosen.kind, Some(chosen.kind) == entry.kind), (id, inputs.kind.get(), true), "{id}");
            assert_eq!(
                (text_of(cx, &inputs.port), text_of(cx, &inputs.username), text_of(cx, &inputs.database)),
                (port.to_string(), user.to_string(), database.to_string()),
                "{id}"
            );
            assert!(inputs.picker_selection_is_visible(), "{id}");
            // Secure is the Redis switch: on for a service that takes only TLS, off for the plain kind and every other kind.
            assert_eq!(inputs.secure.get(), chosen.kind == ConnectionKind::Redis && chosen.tls, "{id}");
        }

        // A new connection to ElastiCache is `rediss://`; the plain Redis tile takes it back.
        click(&app, cx, "connection-picker-elasticache".to_string());
        cx.update(|window, app| {
            replace_input(&inputs.name, "Sessions", window, app);
            replace_input(&inputs.host, "cache.example.com", window, app);
            inputs.use_uri.set(false);
        });
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Redis)));
        assert_eq!(form.runtime_uri().unwrap(), "rediss://cache.example.com:6379");
        click(&app, cx, "connection-picker-redis".to_string());
        assert!(!inputs.secure.get());
    }

    #[gpui::test]
    fn picker_shows_only_connection_kinds_the_app_can_open(cx: &mut TestAppContext) {
        cx.update(|app| {
            gpui_component::init(app);
            app.set_reduce_motion(true);
        });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app)
                .view()
                .clone()
                .downcast::<crate::app::AppRoot>()
                .expect("root should contain AppRoot")
        });
        let inputs_holder = Rc::new(RefCell::new(None));
        let inputs_for_test = inputs_holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            inputs_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog
                    .w(px(880.0))
                    .px(px(18.0))
                    .title("New Connection")
                    .child(inputs.render())
            });
        });
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        assert!(cx.debug_bounds("connection-picker").is_some());
        // Only kinds the app can open are offered; the rest of the catalog
        // stays hidden until its driver route is supported.
        for selector in [
            "connection-picker-postgres",
            "connection-picker-mysql",
            "connection-picker-mariadb",
            "connection-picker-sql-server",
            "connection-picker-oracle",
            "connection-picker-db2",
            "connection-picker-firebird",
            // Presets: a database that speaks a driver's protocol.
            "connection-picker-cockroachdb",
            "connection-picker-tidb",
            "connection-picker-yugabytedb",
            "connection-picker-dolt",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing entry: {selector}");
        }
        for selector in [
            "connection-picker-informix",
            "connection-picker-jdbcx",
            "connection-picker-cloud-spanner",
            "connection-picker-iris",
            "connection-picker-intersystems-cache",
            "connection-picker-custom-mysql",
            "connection-picker-custom-postgresql",
            "connection-picker-jdbc",
        ] {
            assert!(
                cx.debug_bounds(selector).is_none(),
                "unsupported entry must be hidden: {selector}"
            );
        }
        // Categories without an available kind are hidden too.
        for (category, visible) in [
            (PickerCategory::Relational, true),
            (PickerCategory::Lightweight, true),
            (PickerCategory::DocsCacheSearch, true),
            (PickerCategory::Analytics, true),
            (PickerCategory::GraphVector, false),
            (PickerCategory::TimeSeries, true),
            (PickerCategory::MessageQueues, true),
            (PickerCategory::RegistryConfig, false),
        ] {
            assert_eq!(
                cx.debug_bounds(picker_category_selector(category)).is_some(),
                visible,
                "category visibility: {}",
                category.label()
            );
        }
        // Tile and grid geometry is unchanged.
        let tile = cx
            .debug_bounds("connection-picker-postgres")
            .expect("PostgreSQL tile should render");
        assert_eq!(tile.size.width, px(124.0));
        assert_eq!(tile.size.height, px(100.0));
        let grid = cx
            .debug_bounds("connection-picker-grid")
            .expect("grid should render");
        assert_eq!(grid.size.width, px(664.0));
        let label = cx
            .debug_bounds("connection-picker-label-postgres")
            .expect("card label");
        assert!(label.origin.x >= tile.origin.x && label.right() <= tile.right());
        assert!(label.origin.y >= tile.origin.y && label.bottom() <= tile.bottom());
        let switch = cx.debug_bounds("connection-picker-view-switch").expect("view switch");
        assert_eq!(switch.size.height, px(28.0));
        assert!(switch.right() <= cx.debug_bounds("connection-picker-search").unwrap().left());
    }

    #[gpui::test]
    fn the_analytics_category_offers_clickhouse_with_its_brand_logo(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        cx.update(|app| {
            gpui_component::init(app);
            app.set_reduce_motion(true);
        });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let _ = root;
        let holder = Rc::new(RefCell::new(None));
        let holder_for_test = holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            holder_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog.w(px(880.0)).title("New Connection").child(inputs.render())
            });
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("connection-picker-clickhouse").is_none(), "Relational is shown first");

        let category = cx
            .debug_bounds(picker_category_selector(PickerCategory::Analytics))
            .expect("Analytics category");
        cx.simulate_click(category.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("connection-picker-clickhouse").is_some());
        assert!(cx.debug_bounds("connection-picker-logo-clickhouse").is_some());
        assert_eq!(
            connection_picker_catalog::all_entries()
                .iter()
                .find(|entry| entry.id == "clickhouse")
                .map(|entry| picker_logo_asset(*entry)),
            Some(Some("icons/clickhouse.svg"))
        );

        // Selecting the tile selects the kind, and the footer names it.
        let tile = cx.debug_bounds("connection-picker-clickhouse").unwrap();
        cx.simulate_click(tile.center(), Default::default());
        cx.run_until_parked();
        let inputs = holder.borrow().clone().expect("inputs");
        assert_eq!(inputs.kind.get(), ConnectionKind::Clickhouse);
        assert!(inputs.picker_selection_is_visible());
    }

    #[gpui::test]
    fn the_cache_category_offers_redis_and_its_form_saves_rediss_with_an_acl_user(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        cx.update(|app| {
            gpui_component::init(app);
            app.set_reduce_motion(true);
        });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let _ = root;
        let holder = Rc::new(RefCell::new(None));
        let holder_for_test = holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            holder_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog.w(px(880.0)).title("New Connection").child(inputs.render())
            });
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("connection-picker-redis").is_none(), "Relational is shown first");

        // The category, then the tile: the real Redis entry with its brand logo.
        let category = cx
            .debug_bounds(picker_category_selector(PickerCategory::DocsCacheSearch))
            .expect("Docs / cache category");
        cx.simulate_click(category.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("connection-picker-redis").is_some(), "Redis is offered");
        assert!(cx.debug_bounds("connection-picker-logo-redis").is_some());
        let tile = cx.debug_bounds("connection-picker-redis").unwrap();
        cx.simulate_click(tile.center(), Default::default());
        cx.run_until_parked();
        let inputs = holder.borrow().clone().expect("inputs");
        assert_eq!(inputs.kind.get(), ConnectionKind::Redis);
        assert!(inputs.picker_selection_is_visible());

        // The form: host, port, ACL user, password, db index and TLS fill the URI.
        cx.update(|window, app| {
            inputs.apply_kind_placeholders(ConnectionKind::Redis, window, app);
            for (input, text) in [
                (&inputs.name, "cache"),
                (&inputs.host, "cache.example.com"),
                (&inputs.port, "6380"),
                (&inputs.username, "app"),
                (&inputs.password, "s3cret"),
                (&inputs.database, "4"),
            ] {
                input.update(app, |state, cx| state.set_value(text, window, cx));
            }
            inputs.secure.set(true);
            inputs.use_uri.set(false);
        });
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Redis)));
        assert!(form.secure);
        form.validate().expect("the Redis form validates");
        assert_eq!(form.runtime_uri().unwrap(), "rediss://app:s3cret@cache.example.com:6380/4");
        // The password never reaches the stored URI.
        assert_eq!(form.persisted_uri().unwrap(), "rediss://app@cache.example.com:6380/4");
    }

    #[gpui::test]
    fn picker_matches_regions_and_category_selection(cx: &mut TestAppContext) {
        cx.update(|app| {
            gpui_component::init(app);
            // The dialog slides in on a wall-clock animation; bounds read
            // before it ends would miss the settled controls.
            app.set_reduce_motion(true);
        });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app)
                .view()
                .clone()
                .downcast::<crate::app::AppRoot>()
                .expect("root should contain AppRoot")
        });
        let inputs_holder = Rc::new(RefCell::new(None));
        let inputs_for_test = inputs_holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            inputs_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog.title("New Connection").child(inputs.render())
            });
        });
        // The dialog centers from the previous frame's size: settle two frames.
        for _ in 0..2 {
            app.update(cx, |_, cx| cx.notify());
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }

        for selector in [
            "connection-picker",
            "connection-picker-toolbar",
            "connection-picker-categories",
            "connection-picker-results",
            "connection-picker-grid",
            "connection-picker-logo-postgres",
            "connection-picker-grid-toggle",
            "connection-picker-list-toggle",
        ] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "missing selector: {selector}"
            );
        }

        let category = cx
            .debug_bounds("connection-picker-category-docs-cache-search")
            .expect("document category should render");
        cx.simulate_click(category.center(), Default::default());
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        assert_eq!(
            inputs_holder
                .borrow()
                .as_ref()
                .expect("picker inputs should be retained")
                .kind
                .get(),
            ConnectionKind::Postgres
        );
        assert!(cx.debug_bounds("connection-picker-mongodb").is_some());
        assert!(!inputs_holder
            .borrow()
            .as_ref()
            .expect("picker inputs should be retained")
            .picker_selection_is_visible());
    }

    #[gpui::test]
    fn picker_switches_between_grid_and_list_views(cx: &mut TestAppContext) {
        cx.update(|app| {
                gpui_component::init(app);
                // Dialog slide-in is a wall-clock animation; end it immediately.
                app.set_reduce_motion(true);
            });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app)
                .view()
                .clone()
                .downcast::<crate::app::AppRoot>()
                .expect("root should contain AppRoot")
        });
        let inputs_holder = Rc::new(RefCell::new(None));
        let inputs_for_test = inputs_holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            inputs_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog.title("New Connection").child(inputs.render())
            });
        });
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let list_toggle = cx
            .debug_bounds("connection-picker-list-toggle")
            .expect("list view toggle should render");
        cx.simulate_click(list_toggle.center(), Default::default());
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        assert!(cx.debug_bounds("connection-picker-list").is_some());
        assert_eq!(
            inputs_holder
                .borrow()
                .as_ref()
                .expect("picker inputs should be retained")
                .picker_view
                .get(),
            PickerView::List
        );
    }

    #[gpui::test]
    fn double_clicking_a_picker_tile_advances_to_config(cx: &mut TestAppContext) {
        cx.update(|app| {
                gpui_component::init(app);
                // Dialog slide-in is a wall-clock animation; end it immediately.
                app.set_reduce_motion(true);
            });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app)
                .view()
                .clone()
                .downcast::<crate::app::AppRoot>()
                .expect("root should contain AppRoot")
        });
        let inputs_holder = Rc::new(RefCell::new(None));
        let inputs_for_test = inputs_holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            inputs_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog.title("New Connection").child(inputs.render())
            });
        });
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let tile = cx
            .debug_bounds("connection-picker-postgres")
            .expect("PostgreSQL tile should render");
        cx.simulate_event(gpui::MouseDownEvent {
            position: tile.center(),
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseUpEvent {
            position: tile.center(),
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count: 2,
        });
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        assert!(!inputs_holder
            .borrow()
            .as_ref()
            .expect("picker inputs should be retained")
            .is_picker());
    }

    #[gpui::test]
    fn config_renders_ordered_connection_fields(cx: &mut TestAppContext) {
        cx.update(|app| {
                gpui_component::init(app);
                // Dialog slide-in is a wall-clock animation; end it immediately.
                app.set_reduce_motion(true);
            });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app)
                .view()
                .clone()
                .downcast::<crate::app::AppRoot>()
                .expect("root should contain AppRoot")
        });
        cx.update(|window, app| {
            let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
            form.id = Some(uuid::Uuid::nil());
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            window.open_dialog(app, move |dialog, _, _| {
                dialog.title("Edit Connection").child(inputs.render())
            });
        });
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let selectors = [
            "connection-config",
            "connection-config-url",
            "connection-config-name",
            "connection-config-type",
            "connection-config-password",
            "connection-config-save-password",
        ];
        for selector in selectors {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "missing selector: {selector}"
            );
        }
        assert!(
            cx.debug_bounds("connection-config-url").unwrap().origin.y
                < cx.debug_bounds("connection-config-name").unwrap().origin.y
        );
        assert!(
            cx.debug_bounds("connection-config-name").unwrap().origin.y
                < cx.debug_bounds("connection-config-type").unwrap().origin.y
        );
    }


    /// Opens the config step for `kind` in a plain dialog and returns the inputs.
    fn open_config(
        cx: &mut TestAppContext,
        kind: ConnectionKind,
    ) -> (&mut gpui::VisualTestContext, ConnectionDialogInputs) {
        let mut form = ConnectionFormState::new(kind);
        form.id = Some(uuid::Uuid::nil());
        open_form(cx, form)
    }

    /// Opens the config step of a dialog made from `form`.
    fn open_form(
        cx: &mut TestAppContext,
        form: ConnectionFormState,
    ) -> (&mut gpui::VisualTestContext, ConnectionDialogInputs) {
        cx.update(|app| {
            gpui_component::init(app);
            crate::theme::init(app);
        });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let _ = root;
        let holder = Rc::new(RefCell::new(None));
        let holder_for_test = holder.clone();
        cx.update(|window, app| {
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            inputs.step.set(ConnectionDialogStep::Config);
            holder_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog.w(px(560.0)).title("Edit Connection").child(inputs.render())
            });
        });
        // A window that is not the active one never reports a box losing focus.
        cx.update(|window, _| window.activate_window());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let inputs = holder.borrow().clone().expect("inputs");
        (cx, inputs)
    }

    #[gpui::test]
    fn type_row_is_read_only_and_advanced_timeout_maps_to_url_params(cx: &mut TestAppContext) {
        let (cx, inputs) = open_config(cx, ConnectionKind::Postgres);
        let type_row = cx.debug_bounds("connection-config-type-control").unwrap();
        assert_eq!(type_row.size.height, px(32.0));
        cx.update(|window, app| {
            replace_input(&inputs.host, "h", window, app);
            replace_input(&inputs.name, "n", window, app);
            replace_input(&inputs.connect_timeout, "15", window, app);
        });
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Postgres)));
        assert_eq!(form.connect_timeout, "15");
        assert!(form.generated_uri().unwrap().contains("connect_timeout=15"));
    }

    #[gpui::test]
    fn duckdb_config_is_a_file_with_read_only_and_a_memory_shortcut(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_config(cx, ConnectionKind::Duckdb);
        // A file database: its path and options, no host, user, password or network tab.
        for selector in ["connection-config-file", "connection-config-duckdb-options", "duckdb-in-memory"] {
            assert!(cx.debug_bounds(selector).is_some(), "missing selector: {selector}");
        }
        for selector in ["connection-config-host", "connection-config-password", "connection-config-username", "connection-config-tab-tls", "connection-config-tab-tunnel"] {
            assert!(cx.debug_bounds(selector).is_none(), "unexpected selector: {selector}");
        }
        cx.update(|window, app| {
            replace_input(&inputs.name, "analytics", window, app);
            replace_input(&inputs.file_path, "/data/sales.duckdb", window, app);
        });
        inputs.read_only.set(true);
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Duckdb)));
        assert_eq!(form.persisted_uri().unwrap(), "duckdb:///data/sales.duckdb?mode=ro");
        // "In memory" fills the path with `:memory:` and drops the read-only choice, with the real button.
        for _ in 0..2 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
        let button = cx.debug_bounds("duckdb-in-memory").unwrap();
        cx.simulate_click(button.center(), Default::default());
        cx.run_until_parked();
        assert!(!inputs.read_only.get());
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Duckdb)));
        assert_eq!(form.file_path, ":memory:");
        assert_eq!(form.persisted_uri().unwrap(), "duckdb://:memory:");
    }

    /// The real button: a save dialog opens (not the open dialog) and its answer fills the path.
    fn new_file_fills_the_path(cx: &mut TestAppContext, kind: ConnectionKind, suggested: &str) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_config(cx, kind);
        let dir = tempfile::tempdir().unwrap();
        let chosen = dir.path().join("fresh.db");
        assert!(!chosen.exists());
        assert!(cx.debug_bounds("connection-browse-file").is_some());
        let button = cx.debug_bounds("connection-new-file").expect("a New file button next to Browse");
        cx.simulate_click(button.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.did_prompt_for_new_path(), "a save dialog opens");
        assert!(!cx.did_prompt_for_paths(), "not the open dialog");
        cx.simulate_new_path_selection(|_| Some(chosen.clone()));
        cx.run_until_parked();
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(kind)));
        assert_eq!(form.file_path, chosen.display().to_string());
        assert_eq!(new_file_name(kind), suggested);
    }

    #[gpui::test]
    fn sqlite_new_file_names_a_file_that_does_not_exist_yet(cx: &mut TestAppContext) {
        new_file_fills_the_path(cx, ConnectionKind::Sqlite, "database.sqlite");
    }

    #[gpui::test]
    fn duckdb_new_file_names_a_file_that_does_not_exist_yet(cx: &mut TestAppContext) {
        new_file_fills_the_path(cx, ConnectionKind::Duckdb, "database.duckdb");
    }

    #[gpui::test]
    fn clickhouse_config_offers_secure_ca_cert_and_settings_and_secure_moves_the_default_port(
        cx: &mut TestAppContext,
    ) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_config(cx, ConnectionKind::Clickhouse);
        for selector in [
            "connection-config-host",
            "connection-config-username",
            "connection-config-password",
            "connection-config-database",
            "connection-config-secure",
            "connection-config-ca-cert",
            "connection-config-uri-options",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing selector: {selector}");
        }
        // ClickHouse has no mode or client certificate: TLS is on the Connection tab, no TLS tab.
        assert!(cx.debug_bounds("connection-config-tab-tls").is_none());
        assert!(cx.debug_bounds("connection-config-tab-tunnel").is_some());

        let click_secure = |cx: &mut gpui::VisualTestContext| {
            // A freshly opened dialog centers itself from the previous frame.
            for _ in 0..2 {
                cx.update(|window, _| window.refresh());
                cx.run_until_parked();
            }
            let row = cx.debug_bounds("connection-config-secure").unwrap();
            // On the checkbox's own label, right of the row label.
            let checkbox = gpui::point(
                row.origin.x + px(LABEL_WIDTH + 12.0 + 40.0),
                row.origin.y + row.size.height / 2.0,
            );
            cx.simulate_click(checkbox, Default::default());
            cx.run_until_parked();
        };
        cx.update(|window, app| replace_input(&inputs.port, "8123", window, app));
        click_secure(cx);
        assert!(inputs.secure.get());
        assert_eq!(cx.read(|app| inputs.port.read(app).value().to_string()), "8443");
        click_secure(cx);
        assert!(!inputs.secure.get());
        assert_eq!(cx.read(|app| inputs.port.read(app).value().to_string()), "8123");
        // A custom port is the user's: the toggle leaves it alone.
        cx.update(|window, app| replace_input(&inputs.port, "9440", window, app));
        click_secure(cx);
        assert_eq!(cx.read(|app| inputs.port.read(app).value().to_string()), "9440");

        cx.update(|window, app| {
            replace_input(&inputs.host, "ch.example.com", window, app);
            replace_input(&inputs.name, "n", window, app);
            replace_input(&inputs.ca_cert, "/etc/ca.pem", window, app);
            replace_input(&inputs.uri_options, "max_execution_time=30", window, app);
        });
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Clickhouse)));
        assert!(form.secure);
        assert_eq!(
            form.generated_uri().unwrap(),
            "clickhouse://ch.example.com:9440?max_execution_time=30&secure=true&ca_cert=%2Fetc%2Fca.pem"
        );

        // Parsing a URL into the fields fills Secure and the certificate too.
        cx.update(|window, app| {
            replace_input(
                &inputs.uri,
                "clickhouse://u@h2:8443/db?secure=false&ca_cert=%2Ftmp%2Fother.pem&async_insert=1",
                window,
                app,
            );
            inputs.apply_uri_to_fields(window, app).unwrap();
        });
        assert!(!inputs.secure.get());
        assert_eq!(cx.read(|app| inputs.ca_cert.read(app).value().to_string()), "/tmp/other.pem");
        assert_eq!(cx.read(|app| inputs.uri_options.read(app).value().to_string()), "async_insert=1");
    }

    /// The search dialog sends only what it shows: an API key hides the User field and the name left in it (the OpenSearch tile fills
    /// `admin`) is not sent, and a CA file left in the field that the unchecked certificate hides is not sent either.
    #[gpui::test]
    fn the_search_dialog_sends_neither_the_hidden_user_nor_the_hidden_ca_file(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_config(cx, ConnectionKind::Elasticsearch);
        let drawn = |cx: &mut gpui::VisualTestContext, selector: &'static str| cx.debug_bounds(selector).is_some();
        let click_row = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            for _ in 0..2 {
                cx.update(|window, _| window.refresh());
                cx.run_until_parked();
            }
            let row = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is shown"));
            cx.simulate_click(gpui::point(row.origin.x + px(LABEL_WIDTH + 12.0 + 40.0), row.origin.y + row.size.height / 2.0), Default::default());
            cx.run_until_parked();
        };
        cx.update(|window, app| {
            replace_input(&inputs.host, "es.example.com", window, app);
            replace_input(&inputs.username, "admin", window, app);
            replace_input(&inputs.password, "KEY123", window, app);
            replace_input(&inputs.ca_cert, "/etc/ca.pem", window, app);
        });
        let form = |cx: &mut gpui::VisualTestContext| cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Elasticsearch)));
        // HTTPS on (the picker does it for a new connection); the login is a user and a password.
        if !inputs.secure.get() {
            click_row(cx, "connection-config-secure");
        }
        assert!(inputs.secure.get() && drawn(cx, "connection-config-username") && drawn(cx, "connection-config-ca-cert"));
        assert!(form(cx).runtime_uri().unwrap().starts_with("elasticsearch://admin:KEY123@es.example.com"));

        // Use an API key: the User field goes, and the URL has no user, nor does the form refuse it.
        click_row(cx, "connection-config-search-api-key");
        assert!(inputs.search_api_key.get() && !drawn(cx, "connection-config-username"));
        let keyed = form(cx);
        let uri = keyed.runtime_uri().unwrap();
        assert!(uri.starts_with("elasticsearch://es.example.com") && uri.contains("api_key=KEY123") && !uri.contains("admin"), "{uri}");
        assert!(keyed.validate().is_ok(), "{:?}", keyed.validate());

        // Check the certificate off: the CA file field goes, and the file is not sent.
        click_row(cx, "connection-config-search-verify");
        assert!(inputs.search_skip_verify.get() && !drawn(cx, "connection-config-ca-cert"));
        let unchecked = form(cx);
        let uri = unchecked.runtime_uri().unwrap();
        assert!(uri.contains("tls_verify=false") && !uri.contains("ca_cert"), "{uri}");
        assert!(unchecked.validate().is_ok(), "{:?}", unchecked.validate());
    }

    #[gpui::test]
    fn applying_a_url_fills_the_tls_tab_and_keeps_the_url_params_free_of_tls(cx: &mut TestAppContext) {
        use crate::connection_tls::TlsMode;
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_config(cx, ConnectionKind::Postgres);
        cx.update(|window, app| {
            replace_input(
                &inputs.uri,
                "postgresql://u@h/db?application_name=x&sslmode=verify-ca&sslrootcert=%2Fetc%2Fca.pem",
                window,
                app,
            );
            inputs.apply_uri_to_fields(window, app).unwrap();
        });
        let tls = cx.read(|app| inputs.tls.read(app));
        assert_eq!((tls.mode, tls.ca_file.as_str()), (TlsMode::VerifyCa, "/etc/ca.pem"));
        assert_eq!(cx.read(|app| inputs.uri_options.read(app).value().to_string()), "application_name=x");
        assert_eq!(cx.read(|app| inputs.tls.shown_for_test(app)), (Some("Verify the certificate".into()), None));
        // A URL without TLS parameters resets the tab.
        cx.update(|window, app| {
            replace_input(&inputs.uri, "postgresql://u@h/db", window, app);
            inputs.apply_uri_to_fields(window, app).unwrap();
        });
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, TlsMode::Default);
        assert_eq!(cx.read(|app| inputs.tls.shown_for_test(app)).0.as_deref(), Some("Default (required on a new remote host, else TLS if offered)"));
    }

    #[gpui::test]
    fn config_type_control_returns_to_picker(cx: &mut TestAppContext) {
        cx.update(|app| {
            gpui_component::init(app);
            app.set_reduce_motion(true);
        });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app)
                .view()
                .clone()
                .downcast::<crate::app::AppRoot>()
                .expect("root should contain AppRoot")
        });
        let inputs_holder = Rc::new(RefCell::new(None));
        let inputs_for_test = inputs_holder.clone();
        cx.update(|window, app| {
            let mut form = ConnectionFormState::new(ConnectionKind::Postgres);
            form.id = Some(uuid::Uuid::nil());
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            inputs_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog.title("Edit Connection").child(inputs.render())
            });
        });
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let type_control = cx
            .debug_bounds("connection-config-type-control")
            .expect("type selector should render");
        cx.simulate_click(type_control.center(), Default::default());
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        assert!(inputs_holder
            .borrow()
            .as_ref()
            .expect("config inputs should be retained")
            .is_picker());
        assert!(cx.debug_bounds("connection-picker-postgres").is_some());
    }

    #[gpui::test]
    fn sqlite_config_only_renders_file_connection_controls(cx: &mut TestAppContext) {
        cx.update(|app| {
                gpui_component::init(app);
                // Dialog slide-in is a wall-clock animation; end it immediately.
                app.set_reduce_motion(true);
            });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app)
                .view()
                .clone()
                .downcast::<crate::app::AppRoot>()
                .expect("root should contain AppRoot")
        });
        cx.update(|window, app| {
            let mut form = ConnectionFormState::new(ConnectionKind::Sqlite);
            form.id = Some(uuid::Uuid::nil());
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            window.open_dialog(app, move |dialog, _, _| {
                dialog.title("Edit Connection").child(inputs.render())
            });
        });
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        assert!(cx.debug_bounds("connection-config-file").is_some());
        assert!(cx.debug_bounds("connection-config-password").is_none());
        assert!(cx.debug_bounds("connection-config-save-password").is_none());
        assert!(cx.debug_bounds("connection-config-username").is_none());
    }

    #[test]
    fn mongodb_cluster_url_is_preserved_when_switching_to_url_mode() {
        let form = ConnectionFormState {
            kind: ConnectionKind::Mongodb,
            uri: "mongodb+srv://cluster.example.com/app".to_string(),
            host: "old-host.example.com".to_string(),
            database: "old-app".to_string(),
            ..ConnectionFormState::new(ConnectionKind::Mongodb)
        };

        assert_eq!(uri_for_url_mode(&form).unwrap(), form.uri);

        let uppercase_form = ConnectionFormState {
            uri: "MONGODB+SRV://cluster.example.com/app".to_string(),
            ..form.clone()
        };
        assert_eq!(
            uri_for_url_mode(&uppercase_form).unwrap(),
            "mongodb+srv://cluster.example.com/app"
        );

        let seed_list_form = ConnectionFormState {
            uri: "mongodb://cluster-a:27017,cluster-b:27017/app".to_string(),
            ..form
        };
        assert_eq!(
            uri_for_url_mode(&seed_list_form).unwrap(),
            seed_list_form.uri
        );
        assert!(!is_mongodb_cluster_uri("postgres://host-a,host-b/app"));
    }

    #[gpui::test]
    fn switching_from_url_to_fields_preserves_password_without_uri_password(
        cx: &mut TestAppContext,
    ) {
        cx.update(|app| {
                gpui_component::init(app);
                // Dialog slide-in is a wall-clock animation; end it immediately.
                app.set_reduce_motion(true);
            });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app)
                .view()
                .clone()
                .downcast::<crate::app::AppRoot>()
                .expect("root should contain AppRoot")
        });
        let inputs_holder = Rc::new(RefCell::new(None));
        let inputs_for_test = inputs_holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState {
                name: "Password preservation".to_string(),
                kind: ConnectionKind::Postgres,
                uri: "postgresql://alice@localhost/app".to_string(),
                password: "p@ss:word".to_string(),
                use_uri: true,
                ..Default::default()
            };
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            inputs_for_test.borrow_mut().replace(inputs.clone());
            inputs.set_uri_mode(false, window, app).unwrap();
            window.open_dialog(app, move |dialog, _, _| {
                dialog.title("Edit Connection").child(inputs.render())
            });
        });
        app.update(cx, |_, cx| cx.notify());

        let password = cx.cx.read(|app| {
            inputs_holder
                .borrow()
                .as_ref()
                .expect("inputs should be retained")
                .password
                .read(app)
                .value()
                .to_string()
        });
        assert_eq!(password, "p@ss:word");
    }

    #[gpui::test]
    fn picker_search_filters_database_buttons(cx: &mut TestAppContext) {
        cx.update(|app| {
                gpui_component::init(app);
                // Dialog slide-in is a wall-clock animation; end it immediately.
                app.set_reduce_motion(true);
            });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let app = cx.cx.read(|app| {
            root.read(app)
                .view()
                .clone()
                .downcast::<crate::app::AppRoot>()
                .expect("root should contain AppRoot")
        });
        let inputs_holder = Rc::new(RefCell::new(None));
        let inputs_for_test = inputs_holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            inputs_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog.title("New Connection").child(inputs.render())
            });
        });
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let search = cx
            .debug_bounds("connection-picker-search")
            .expect("picker search should render");
        cx.simulate_click(search.center(), Default::default());
        cx.simulate_keystrokes("Mongo");
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let search_value = inputs_holder
            .borrow()
            .as_ref()
            .expect("picker inputs should be retained")
            .picker_search
            .clone();
        assert_eq!(
            cx.cx.read(|app| search_value.read(app).value().to_string()),
            "mongo"
        );
        assert_eq!(
            inputs_holder
                .borrow()
                .as_ref()
                .unwrap()
                .picker_filter
                .borrow()
                .as_str(),
            "mongo"
        );
        assert!(!inputs_holder
            .borrow()
            .as_ref()
            .unwrap()
            .picker_selection_is_visible());
        let mongodb = cx
            .debug_bounds("connection-picker-mongodb")
            .expect("MongoDB should match the search");
        cx.simulate_click(mongodb.center(), Default::default());
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(inputs_holder
            .borrow()
            .as_ref()
            .unwrap()
            .picker_selection_is_visible());

        cx.simulate_keystrokes("secondary-a");
        cx.simulate_keystrokes("missing");
        app.update(cx, |_, cx| cx.notify());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        assert!(cx.debug_bounds("connection-picker-empty").is_some());
        assert!(!inputs_holder
            .borrow()
            .as_ref()
            .unwrap()
            .picker_selection_is_visible());
    }

    #[gpui::test]
    fn the_footer_stops_naming_a_database_whose_tile_is_not_on_screen(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        cx.update(|app| {
            gpui_component::init(app);
            app.set_reduce_motion(true);
        });
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(crate::app::AppRoot::new_for_test);
            gpui_component::Root::new(view, window, cx)
        });
        let _ = root;
        let holder = Rc::new(RefCell::new(None));
        let holder_for_test = holder.clone();
        cx.update(|window, app| {
            let form = ConnectionFormState::new(ConnectionKind::Postgres);
            let inputs = ConnectionDialogInputs::new(window, app, &form, &Arc::new(Settings::default()));
            holder_for_test.borrow_mut().replace(inputs.clone());
            window.open_dialog(app, move |dialog, _, _| {
                dialog
                    .w(px(880.0))
                    .title("New Connection")
                    .child(inputs.render())
                    .child(inputs.picker_footer())
            });
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let inputs = holder.borrow().clone().expect("inputs");
        assert_eq!(inputs.kind.get(), ConnectionKind::Postgres);
        assert!(inputs.picker_selection_is_visible());
        assert!(cx.debug_bounds("connection-picker-selected").is_some(), "PostgreSQL is named");
        assert!(cx.debug_bounds("connection-picker-hint").is_none());

        // Another category: PostgreSQL is no longer on screen, Next is off, and the footer says so.
        let category = cx
            .debug_bounds(picker_category_selector(PickerCategory::DocsCacheSearch))
            .expect("Docs / cache category");
        cx.simulate_click(category.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("connection-picker-postgres").is_none());
        assert!(!inputs.picker_selection_is_visible(), "Next is disabled");
        assert!(cx.debug_bounds("connection-picker-selected").is_none(), "no stale Selected: text");
        assert!(cx.debug_bounds("connection-picker-hint").is_some(), "a hint to choose instead");

        // Back to the category of the selection: it is named again.
        let category = cx
            .debug_bounds(picker_category_selector(PickerCategory::Relational))
            .expect("Relational category");
        cx.simulate_click(category.center(), Default::default());
        cx.run_until_parked();
        assert!(inputs.picker_selection_is_visible());
        assert!(cx.debug_bounds("connection-picker-selected").is_some());
        assert!(cx.debug_bounds("connection-picker-hint").is_none());
    }

    // ---- the URL box and the fields stay in step ----

    const MASK: &str = URL_PASSWORD_MASK;

    /// A new connection whose TLS "Default" stays as it is (the URL box shows only what is typed).
    fn plain_form(kind: ConnectionKind) -> ConnectionFormState {
        ConnectionFormState { tls_secure_default: false, ..ConnectionFormState::new(kind) }
    }

    /// The form of a saved connection (a first save of `first`, read back), and its record.
    fn saved_form(first: ConnectionFormState) -> (ConnectionFormState, engine_storage::connection::SavedConnectionRecord) {
        let mut first = first;
        first.id = Some(uuid::Uuid::new_v4());
        first.name = "Saved".into();
        let record = first.to_record_saving(1.0, None, true).unwrap();
        (ConnectionFormState::from_saved(&crate::connections::SavedConnection::from_record(&record)), record)
    }

    fn put_caret(cx: &mut gpui::VisualTestContext, input: &Entity<InputState>, at: usize) {
        cx.update(|window, app| {
            input.update(app, |state, cx| {
                state.focus(window, cx);
                state.set_selected_range(at..at, cx);
            })
        });
    }

    fn text_of(cx: &mut gpui::VisualTestContext, input: &Entity<InputState>) -> String {
        cx.read(|app| input.read(app).value().to_string())
    }

    fn settle_dialog(cx: &mut gpui::VisualTestContext) {
        for _ in 0..2 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
    }

    /// Focuses the input, selects what it holds and types `text` with the keyboard (an empty
    /// `text` deletes the selection).
    fn type_in(cx: &mut gpui::VisualTestContext, input: &Entity<InputState>, text: &str) {
        settle_dialog(cx);
        cx.update(|window, app| input.update(app, |state, cx| state.focus(window, cx)));
        cx.simulate_keystrokes("secondary-a");
        if text.is_empty() {
            cx.simulate_keystrokes("backspace");
        } else {
            cx.simulate_input(text);
        }
        settle_dialog(cx);
    }

    /// The same with one paste: the box changes once, to the whole text.
    fn paste_in(cx: &mut gpui::VisualTestContext, input: &Entity<InputState>, text: &str) {
        settle_dialog(cx);
        cx.update(|window, app| {
            app.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_owned()));
            input.update(app, |state, cx| state.focus(window, cx))
        });
        cx.simulate_keystrokes("secondary-a secondary-v");
        settle_dialog(cx);
    }

    fn clipboard_text(cx: &mut gpui::VisualTestContext) -> Option<String> {
        cx.update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
    }

    fn masked(url: &str) -> String {
        url.replace("@@", &format!(":{MASK}@"))
    }

    #[gpui::test]
    fn typing_a_url_fills_the_fields_of_each_database(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        let value = |cx: &mut gpui::VisualTestContext, input: &Entity<InputState>| text_of(cx, input);

        paste_in(cx, &inputs.uri, "postgresql://alice:p%40ss@db.example.com:6543/shop?application_name=x");
        assert_eq!(value(cx, &inputs.host), "db.example.com");
        assert_eq!(value(cx, &inputs.port), "6543");
        assert_eq!(value(cx, &inputs.username), "alice");
        assert_eq!(value(cx, &inputs.password), "p@ss");
        assert_eq!(value(cx, &inputs.database), "shop");
        assert_eq!(value(cx, &inputs.uri_options), "application_name=x");
        assert!(!inputs.use_uri.get());
        // The URL box shows the mask at once, never the password.
        assert_eq!(
            value(cx, &inputs.uri),
            masked("postgresql://alice@@db.example.com:6543/shop?application_name=x")
        );
        assert_eq!(cx.read(|app| inputs.uri.read(app).cursor()), value(cx, &inputs.uri).len(), "the caret stays at the end");

        // Another database type than the selected one: the type follows the URL.
        paste_in(cx, &inputs.uri, "mongodb://root:pw@mongo.example.com:27018/app?authSource=admin&retryWrites=true&connectTimeoutMS=5000");
        assert_eq!(inputs.selected_kind(), ConnectionKind::Mongodb);
        assert_eq!(value(cx, &inputs.host), "mongo.example.com");
        assert_eq!(value(cx, &inputs.port), "27018");
        assert_eq!(value(cx, &inputs.username), "root");
        assert_eq!(value(cx, &inputs.password), "pw");
        assert_eq!(value(cx, &inputs.database), "app");
        assert_eq!(value(cx, &inputs.auth_database), "admin");
        assert_eq!(value(cx, &inputs.uri_options), "retryWrites=true");
        assert_eq!(value(cx, &inputs.connect_timeout), "5");

        paste_in(cx, &inputs.uri, "mysql://u:pw@my.example.com:3307/db?charset=utf8");
        assert_eq!(inputs.selected_kind(), ConnectionKind::Mysql);
        assert_eq!(value(cx, &inputs.host), "my.example.com");
        assert_eq!(value(cx, &inputs.port), "3307");
        assert_eq!(value(cx, &inputs.database), "db");
        assert_eq!(value(cx, &inputs.uri_options), "charset=utf8");

        paste_in(cx, &inputs.uri, "rediss://:secret@cache.example.com:6380/4");
        assert_eq!(inputs.selected_kind(), ConnectionKind::Redis);
        assert_eq!(value(cx, &inputs.host), "cache.example.com");
        assert_eq!(value(cx, &inputs.port), "6380");
        assert_eq!(value(cx, &inputs.username), "");
        assert_eq!(value(cx, &inputs.password), "secret");
        assert_eq!(value(cx, &inputs.database), "4");
        assert!(inputs.secure.get());
    }

    #[gpui::test]
    fn typing_an_https_url_fills_the_clickhouse_fields(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_config(cx, ConnectionKind::Clickhouse);
        type_in(cx, &inputs.uri, "https://ana:pw@ch.example.com:8443/logs?async_insert=1&ca_cert=%2Fetc%2Fca.pem");
        assert_eq!(inputs.selected_kind(), ConnectionKind::Clickhouse);
        assert_eq!(text_of(cx, &inputs.host), "ch.example.com");
        assert_eq!(text_of(cx, &inputs.port), "8443");
        assert_eq!(text_of(cx, &inputs.username), "ana");
        assert_eq!(text_of(cx, &inputs.database), "logs");
        assert_eq!(text_of(cx, &inputs.uri_options), "async_insert=1");
        assert_eq!(text_of(cx, &inputs.ca_cert), "/etc/ca.pem");
        assert!(inputs.secure.get());
    }

    #[gpui::test]
    fn an_unfinished_url_changes_nothing_and_says_nothing(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        paste_in(cx, &inputs.uri, "postgresql://alice@db.example.com/shop");
        let before: Vec<String> = [&inputs.host, &inputs.username, &inputs.database]
            .iter()
            .map(|input| text_of(cx, input))
            .collect();
        for unfinished in ["post", "postgresql:/", "postgresql://", "postgresql://alice:pw@", "postgresql://al ice"] {
            paste_in(cx, &inputs.uri, unfinished);
            let after: Vec<String> = [&inputs.host, &inputs.username, &inputs.database]
                .iter()
                .map(|input| text_of(cx, input))
                .collect();
            assert_eq!(after, before, "{unfinished:?} left the fields alone");
            assert!(cx.debug_bounds("connection-config-url-error").is_none(), "no error while typing {unfinished:?}");
        }
        // The error waits for the box to lose focus.
        type_in(cx, &inputs.name, "x");
        assert!(cx.debug_bounds("connection-config-url-error").is_some());
        // And goes when the URL is right again.
        paste_in(cx, &inputs.uri, "postgresql://alice@db.example.com/shop");
        assert!(cx.debug_bounds("connection-config-url-error").is_none());
        type_in(cx, &inputs.name, "x");
        assert!(cx.debug_bounds("connection-config-url-error").is_none());
    }

    #[gpui::test]
    fn a_cluster_url_is_kept_as_entered_with_a_hint_and_no_error(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Mongodb));
        paste_in(cx, &inputs.uri, "mongodb://root:pw@mongo.example.com:27018/app");
        assert_eq!(text_of(cx, &inputs.host), "mongo.example.com");
        for cluster in ["mongodb+srv://u:pw@cluster0.example.com/app", "mongodb://a.example.com:27017,b.example.com:27017/app"] {
            paste_in(cx, &inputs.uri, cluster);
            assert!(inputs.use_uri.get(), "{cluster}");
            assert!(cx.debug_bounds("connection-config-cluster-url").is_some(), "the hint shows");
            assert!(cx.debug_bounds("connection-config-host").is_none(), "the fields are not shown");
            assert!(cx.debug_bounds("connection-config-url-error").is_none());
            assert_eq!(text_of(cx, &inputs.host), "mongo.example.com", "the fields are untouched");
            type_in(cx, &inputs.name, "x");
            assert!(cx.debug_bounds("connection-config-url-error").is_none(), "no error on blur either");
        }
        // The password of a cluster URL goes to the Password field too; saving reads it back.
        paste_in(cx, &inputs.uri, "mongodb+srv://u:pw%2Fx@cluster0.example.com/app");
        assert_eq!(text_of(cx, &inputs.password), "pw/x");
        assert_eq!(text_of(cx, &inputs.uri), masked("mongodb+srv://u@@cluster0.example.com/app"));
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Mongodb)));
        assert_eq!(form.uri, "mongodb+srv://u:pw%2Fx@cluster0.example.com/app");
        assert_eq!(form.persisted_uri().unwrap(), "mongodb+srv://u@cluster0.example.com/app");
        // A URL the fields can show brings them back.
        paste_in(cx, &inputs.uri, "mongodb://root:pw@other.example.com/app");
        assert!(!inputs.use_uri.get());
        assert_eq!(text_of(cx, &inputs.host), "other.example.com");
        assert!(cx.debug_bounds("connection-config-host").is_some());
    }

    #[gpui::test]
    fn editing_a_field_rewrites_the_url_and_keeps_the_options_it_cannot_show(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        // A URL typed by hand is not rewritten (no loop: the fields it fills do not wake it).
        let typed = "postgresql://alice@db.example.com:5432/shop?zeta=1&alpha=2";
        type_in(cx, &inputs.uri, typed);
        assert_eq!(text_of(cx, &inputs.uri), typed);
        assert_eq!(text_of(cx, &inputs.uri_options), "zeta=1&alpha=2");
        // A field edit rewrites it, the options in their order.
        type_in(cx, &inputs.host, "db2.example.com");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db2.example.com:5432/shop?zeta=1&alpha=2");
        type_in(cx, &inputs.username, "bob");
        type_in(cx, &inputs.database, "orders");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://bob@db2.example.com:5432/orders?zeta=1&alpha=2");
        // The timeout and the TLS mode are fields too.
        cx.update(|window, app| inputs.tls.fill(&crate::connection_tls::TlsSettings { mode: crate::connection_tls::TlsMode::Require, ..Default::default() }, window, app));
        type_in(cx, &inputs.uri_options, "zeta=1");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://bob@db2.example.com:5432/orders?zeta=1&sslmode=require");
        // The password is a field that shows as the mask.
        type_in(cx, &inputs.password, "s3cret");
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://bob@@db2.example.com:5432/orders?zeta=1&sslmode=require"));
        type_in(cx, &inputs.password, "");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://bob@db2.example.com:5432/orders?zeta=1&sslmode=require");
        // An unfinished host or a bad port leaves the URL as it was.
        type_in(cx, &inputs.host, "");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://bob@db2.example.com:5432/orders?zeta=1&sslmode=require");
    }

    #[gpui::test]
    fn the_password_in_the_url_is_the_password_field_and_the_mask_stands_for_it(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        type_in(cx, &inputs.uri, "postgresql://alice:s3cret@db.example.com/shop");
        assert_eq!(text_of(cx, &inputs.password), "s3cret");
        // Typing on in the URL with the mask intact keeps the password.
        cx.simulate_input("2");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop2"));
        assert_eq!(text_of(cx, &inputs.database), "shop2");
        assert_eq!(text_of(cx, &inputs.password), "s3cret");
        // A bullet taken out of the mask is put back and the password stays.
        let url = text_of(cx, &inputs.uri);
        let start = url.find('•').unwrap();
        cx.update(|_, app| inputs.uri.update(app, |state, cx| state.set_selected_range(start + 3..start + 6, cx)));
        cx.simulate_keystrokes("backspace");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.uri), url);
        assert_eq!(text_of(cx, &inputs.password), "s3cret");
        // Taking the mask out of the URL clears the password.
        cx.update(|_, app| inputs.uri.update(app, |state, cx| state.set_selected_range(start - 1..start + 18, cx)));
        cx.simulate_keystrokes("backspace");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db.example.com/shop2");
        assert_eq!(text_of(cx, &inputs.password), "");
        // A URL without a password does not clear one typed before it.
        type_in(cx, &inputs.password, "typed");
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop2"));
        type_in(cx, &inputs.uri, "postgresql://carol@other.example.com/db");
        assert_eq!(text_of(cx, &inputs.password), ""); // the URL had the mask: replacing it took it out
        type_in(cx, &inputs.password, "typed");
        cx.update(|_, _| inputs.url_has_secret.set(false));
        type_in(cx, &inputs.uri, "postgresql://carol@other.example.com/db");
        assert_eq!(text_of(cx, &inputs.password), "typed");
    }

    #[gpui::test]
    fn the_eye_of_the_url_shows_and_hides_the_password_and_edits_reach_the_field(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        type_in(cx, &inputs.uri, "postgresql://alice:p%40ss@db.example.com/shop");
        let hidden = masked("postgresql://alice@@db.example.com/shop");
        assert_eq!(text_of(cx, &inputs.uri), hidden);
        let eye = |cx: &mut gpui::VisualTestContext| {
            settle_dialog(cx);
            let bounds = cx.debug_bounds("connection-config-url-reveal").expect("the eye is shown");
            cx.simulate_click(bounds.center(), Default::default());
            settle_dialog(cx);
        };
        eye(cx);
        assert!(inputs.url_revealed.get());
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice:p%40ss@db.example.com/shop");
        // Editing the shown password edits the Password field; the URL stays as typed.
        let url = text_of(cx, &inputs.uri);
        let start = url.find("p%40ss").unwrap();
        cx.update(|_, app| inputs.uri.update(app, |state, cx| state.set_selected_range(start..start + 6, cx)));
        cx.simulate_input("n%2Fw");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "n/w");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice:n%2Fw@db.example.com/shop");
        // A field edit keeps what is shown, in the URL way.
        type_in(cx, &inputs.database, "orders");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice:n%2Fw@db.example.com/orders");
        eye(cx);
        assert!(!inputs.url_revealed.get());
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/orders"));
        assert_eq!(text_of(cx, &inputs.password), "n/w");
    }

    #[gpui::test]
    fn copying_the_url_never_carries_the_mask_out(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        type_in(cx, &inputs.uri, "postgresql://alice:s3cret@db.example.com/shop");
        cx.update(|_, app| app.write_to_clipboard(gpui::ClipboardItem::new_string("before".into())));
        cx.simulate_keystrokes("secondary-a secondary-c");
        let copied = clipboard_text(cx).expect("something was copied");
        assert_eq!(copied, "postgresql://alice@db.example.com/shop");
        // Cut takes the selection out of the box and gives the clipboard the same text.
        cx.simulate_keystrokes("secondary-a secondary-x");
        settle_dialog(cx);
        assert_eq!(clipboard_text(cx).unwrap(), "postgresql://alice@db.example.com/shop");
        // A selection without the mask copies as it is.
        type_in(cx, &inputs.uri, "postgresql://alice:s3cret@db.example.com/shop");
        cx.update(|_, app| inputs.uri.update(app, |state, cx| state.set_selected_range(0..10, cx)));
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(clipboard_text(cx).unwrap(), "postgresql");
        // With the eye open the box copies what it shows.
        cx.update(|_, _| inputs.url_revealed.set(true));
        cx.update(|window, app| {
            replace_input(&inputs.uri, "postgresql://alice:s3cret@db.example.com/shop", window, app)
        });
        cx.simulate_keystrokes("secondary-a secondary-c");
        assert_eq!(clipboard_text(cx).unwrap(), "postgresql://alice:s3cret@db.example.com/shop");
    }

    #[gpui::test]
    fn saving_keeps_the_password_out_of_the_url_and_the_mask_out_of_everything(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        type_in(cx, &inputs.uri, "postgresql://alice:p%40ss@db.example.com:6543/shop");
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Postgres)));
        form.name = "Shop".into();
        assert!(!form.uri.contains('•'), "the form never holds the mask: {}", form.uri);
        assert_eq!(form.password, "p@ss");
        let runtime = form.runtime_uri().unwrap();
        assert!(runtime.contains("alice:p%40ss@db.example.com:6543"), "{runtime}");
        let record = form.to_record_saving(0.0, None, true).unwrap();
        assert!(!record.uri.contains("p%40ss") && !record.uri.contains("p@ss") && !record.uri.contains('•'), "{}", record.uri);
        assert!(record.uri.starts_with("postgresql://alice@db.example.com:6543/shop"), "{}", record.uri);
        assert!(record.save_password, "the password is saved");
        assert_eq!(form.password, "p@ss");
        // With "Save password" off the record keeps no password, the URL is the same.
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Postgres)));
        form.name = "Shop".into();
        form.save_password = false;
        let record = form.to_record_saving(0.0, None, true).unwrap();
        assert!(!record.save_password);
        assert!(!record.uri.contains('•') && !record.uri.contains("p%40ss"));
    }


    #[gpui::test]
    fn the_port_stepper_steps_within_the_valid_ports_and_rewrites_the_url(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        paste_in(cx, &inputs.uri, "postgresql://alice@db.example.com:5432/shop");
        let click = |cx: &mut gpui::VisualTestContext, plus: bool| {
            settle_dialog(cx);
            let bounds = cx.debug_bounds("connection-config-port").expect("the port control is shown");
            let x = if plus { bounds.right() - px(16.0) } else { bounds.left() + px(16.0) };
            cx.simulate_click(gpui::point(x, bounds.center().y), Default::default());
            settle_dialog(cx);
        };
        click(cx, true);
        assert_eq!(text_of(cx, &inputs.port), "5433");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db.example.com:5433/shop", "the URL follows the step");
        click(cx, false);
        click(cx, false);
        assert_eq!(text_of(cx, &inputs.port), "5431");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db.example.com:5431/shop");
        // The ends of the range hold.
        type_in(cx, &inputs.port, "65535");
        click(cx, true);
        assert_eq!(text_of(cx, &inputs.port), "65535");
        type_in(cx, &inputs.port, "1");
        click(cx, false);
        assert_eq!(text_of(cx, &inputs.port), "1");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db.example.com:1/shop");
    }


    #[gpui::test]
    fn typing_a_password_key_by_key_into_the_url_keeps_it_and_never_saves_bullets(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        paste_in(cx, &inputs.uri, "postgresql://alice@db.example.com/shop");
        put_caret(cx, &inputs.uri, "postgresql://alice".len());
        for key in [":", "p", "w"] {
            cx.simulate_input(key);
            settle_dialog(cx);
        }
        assert_eq!(text_of(cx, &inputs.password), "pw", "the keys, not the mask");
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop"));
        // Typing inside the mask, before it and after it puts the keys in the password there.
        let url = text_of(cx, &inputs.uri);
        let start = url.find('•').unwrap();
        put_caret(cx, &inputs.uri, start + 2 * '•'.len_utf8());
        cx.simulate_input("X");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "pXw");
        put_caret(cx, &inputs.uri, start);
        cx.simulate_input("Q");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "QpXw");
        let url = text_of(cx, &inputs.uri);
        let end = url.find('@').unwrap();
        put_caret(cx, &inputs.uri, end);
        cx.simulate_input("Z");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "QpXwZ");
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop"));
        // What a save sees.
        let mut form = cx.read(|app| inputs.read_form(app, plain_form(ConnectionKind::Postgres)));
        form.name = "n".into();
        assert_eq!(form.password, "QpXwZ");
        assert!(!form.uri.contains('•'));
        let record = form.to_record_saving(0.0, None, true).unwrap();
        assert!(!record.uri.contains('•') && !record.uri.contains("QpXwZ"), "{}", record.uri);
        assert!(!form.runtime_uri().unwrap().contains('•'));
        // A bullet text that is not the mask never replaces the password.
        paste_in(cx, &inputs.uri, "postgresql://alice:••••@db.example.com/shop");
        assert_eq!(text_of(cx, &inputs.password), "QpXwZ");
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop"));
    }

    #[gpui::test]
    fn a_password_with_percent_signs_at_and_colon_survives_the_mask_the_eye_and_a_save(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        let eye = |cx: &mut gpui::VisualTestContext| {
            settle_dialog(cx);
            let bounds = cx.debug_bounds("connection-config-url-reveal").expect("the eye is shown");
            cx.simulate_click(bounds.center(), Default::default());
            settle_dialog(cx);
        };
        for (password, written) in [("a%41b", "a%2541b"), ("p@ss:w", "p%40ss%3Aw"), ("100%", "100%25")] {
            paste_in(cx, &inputs.uri, &format!("postgresql://alice:{written}@db.example.com/shop"));
            assert_eq!(text_of(cx, &inputs.password), password, "{written}");
            assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop"));
            // Eye open, eye closed: the password is what it was.
            eye(cx);
            assert_eq!(text_of(cx, &inputs.uri), format!("postgresql://alice:{written}@db.example.com/shop"));
            eye(cx);
            assert_eq!(text_of(cx, &inputs.password), password, "after the eye");
            assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop"));
            // A field edit with the eye open writes it the same way.
            eye(cx);
            type_in(cx, &inputs.database, "orders");
            assert_eq!(text_of(cx, &inputs.uri), format!("postgresql://alice:{written}@db.example.com/orders"));
            type_in(cx, &inputs.database, "shop");
            // Pasting it with the eye open reads it back.
            paste_in(cx, &inputs.uri, &format!("postgresql://alice:{written}@db.example.com/shop"));
            assert_eq!(text_of(cx, &inputs.password), password, "pasted with the eye open");
            eye(cx);
            // Saved and connected with: the password itself, nowhere in the record.
            let mut form = cx.read(|app| inputs.read_form(app, plain_form(ConnectionKind::Postgres)));
            form.name = "n".into();
            assert_eq!(form.password, password);
            let runtime = form.runtime_uri().unwrap();
            assert!(runtime.contains(&format!("alice:{written}@db.example.com")), "{runtime}");
            let record = form.to_record_saving(0.0, None, true).unwrap();
            assert!(!record.uri.contains(written) && !record.uri.contains('•'), "{}", record.uri);
        }
    }

    #[gpui::test]
    fn the_url_box_shows_what_a_save_writes_for_a_new_remote_server(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Postgres));
        paste_in(cx, &inputs.uri, "postgresql://alice@db.example.com/shop");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db.example.com/shop", "what was typed stays");
        type_in(cx, &inputs.database, "orders");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db.example.com/orders?sslmode=require");
        type_in(cx, &inputs.host, "localhost");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@localhost/orders");
        // A mode the URL names is the user's: it is kept.
        paste_in(cx, &inputs.uri, "postgresql://alice@db.example.com/shop?sslmode=disable");
        type_in(cx, &inputs.database, "orders");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db.example.com/orders?sslmode=disable");
    }

    /// "The saved one is kept" is said only when a token is saved for the address the fields spell.
    #[gpui::test]
    fn the_token_box_says_a_saved_token_stays_only_for_the_address_it_was_saved_with(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let keys = ConnectionFormState { kind: ConnectionKind::Dynamodb, host: "eu-west-1".into(), username: "AKIDEXAMPLE".into(), password: "s3cret".into(), use_uri: false, ..Default::default() };
        let (without, _) = saved_form(keys.clone());
        let (temporary, _) = saved_form(ConnectionFormState { aws_temporary: true, aws_session_token: "a-token".into(), ..keys });
        for (form, hinted) in [(ConnectionFormState::new(ConnectionKind::Dynamodb), false), (without, false), (temporary, true)] {
            let (cx, inputs) = open_form(cx, form);
            settle_dialog(cx);
            assert_eq!(cx.read(|app| inputs.keeps_saved_session_token(app)), hinted);
            if hinted {
                type_in(cx, &inputs.host, "us-east-1");
                assert!(!cx.read(|app| inputs.keeps_saved_session_token(app)), "another region, another token");
            }
        }
    }

    /// The DynamoDB tile's form: a region instead of a host and port, the access key and secret, the session token only for
    /// temporary keys, the profile and the endpoint; no TLS or Tunnel tab; and the URL box spells the fields without the token.
    #[gpui::test]
    fn the_dynamodb_form_asks_for_a_region_keys_and_an_endpoint_and_offers_no_tunnel(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        assert_eq!(ConfigTab::for_kind(ConnectionKind::Dynamodb), [ConfigTab::Connection, ConfigTab::Advanced, ConfigTab::Overrides]);
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Dynamodb));
        settle_dialog(cx);
        for shown in ["connection-config-host", "connection-config-username", "connection-config-password", "connection-config-dynamodb-temporary", "connection-config-dynamodb-profile", "connection-config-dynamodb-endpoint"] {
            assert!(cx.debug_bounds(shown).is_some(), "{shown}");
        }
        for hidden in ["connection-config-port", "connection-config-database", "connection-config-uri-options", "connection-config-tab-tunnel", "connection-config-tab-tls", "connection-config-dynamodb-session-token"] {
            assert!(cx.debug_bounds(hidden).is_none(), "{hidden}");
        }
        type_in(cx, &inputs.host, "eu-west-1");
        type_in(cx, &inputs.username, "AKIDEXAMPLE");
        type_in(cx, &inputs.password, "s3cret");
        type_in(cx, &inputs.aws_endpoint, "http://localhost:8000");
        let shown = text_of(cx, &inputs.uri);
        assert!(shown.starts_with("dynamodb://AKIDEXAMPLE:") && shown.ends_with("@eu-west-1?endpoint=http%3A%2F%2Flocalhost%3A8000") && !shown.contains("s3cret"), "{shown}");

        // A pasted URL with temporary keys shows the token's field, and the box never spells the token again.
        paste_in(cx, &inputs.uri, "dynamodb://ASIAEXAMPLE:k@us-east-1?session_token=TOKEN123");
        assert!(cx.debug_bounds("connection-config-dynamodb-session-token").is_some());
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Dynamodb)));
        assert_eq!((form.host.as_str(), form.aws_session_token.as_str(), form.aws_temporary), ("us-east-1", "TOKEN123", true));
        assert_eq!(form.ssh.as_ref().map(|ssh| ssh.enabled), Some(false));
        type_in(cx, &inputs.host, "eu-west-1");
        assert!(!text_of(cx, &inputs.uri).contains("TOKEN123"), "{}", text_of(cx, &inputs.uri));
    }

    #[gpui::test]
    fn a_saved_cluster_url_keeps_its_loaded_password_when_the_url_is_edited(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (form, original) = saved_form(ConnectionFormState {
            kind: ConnectionKind::Mongodb,
            uri: "mongodb+srv://u@cluster0.example.com/app".into(),
            password: "s3cret".into(),
            use_uri: true,
            ..Default::default()
        });
        assert!(form.use_uri && original.save_password);
        let (cx, inputs) = open_form(cx, form.clone());
        cx.update(|window, app| {
            inputs.begin_saved_password_load(window, app);
            inputs.finish_saved_password_load(Ok(Some("s3cret".into())), window, app);
        });
        settle_dialog(cx);
        assert!(inputs.use_uri.get());
        assert_eq!(text_of(cx, &inputs.password), "s3cret");
        assert_eq!(text_of(cx, &inputs.uri), masked("mongodb+srv://u@@cluster0.example.com/app"));
        // Untouched: nothing typed.
        assert_eq!(cx.read(|app| inputs.read_form(app, form.clone())).password, "");
        // An option added to the URL: the password stays, in the field and for the save.
        let end = text_of(cx, &inputs.uri).len();
        put_caret(cx, &inputs.uri, end);
        cx.simulate_input("?retryWrites=true");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "s3cret");
        assert_eq!(text_of(cx, &inputs.uri), masked("mongodb+srv://u@@cluster0.example.com/app?retryWrites=true"));
        let mut edited = cx.read(|app| inputs.read_form(app, form.clone()));
        assert_eq!(edited.password, "s3cret", "saved for the changed address");
        assert!(edited.uri.contains("retryWrites=true") && !edited.uri.contains('•'), "{}", edited.uri);
        let record = edited.to_record_saving(2.0, Some(&original), true).unwrap();
        assert!(record.save_password, "the secret is not deleted");
    }

    fn saved_postgres_form() -> ConnectionFormState {
        saved_form(ConnectionFormState {
            kind: ConnectionKind::Postgres,
            host: "db.example.com".into(),
            username: "alice".into(),
            database: "shop".into(),
            password: "s3cret".into(),
            use_uri: false,
            ..Default::default()
        })
        .0
    }

    /// A saved connection of a preset is still the same server while only its name changes: what the URL box spells and what the
    /// save is compared by keep the preset's own scheme (OpenSearch's) and address.
    #[gpui::test]
    fn a_preset_connection_keeps_its_url_and_its_saved_password_until_its_address_changes(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        for (preset, scheme) in [("opensearch", "opensearch://"), ("scylladb", "cassandra://"), ("polardbmysql", "mysql://"), ("polardbpostgres", "postgresql://")] {
            let preset = engine_connect::preset::by_id(preset).expect("a preset");
            let (form, record) = saved_form(ConnectionFormState {
                kind: preset.kind,
                preset: Some(preset),
                host: "db.example.com".into(),
                port: preset.port.to_string(),
                username: "alice".into(),
                password: "s3cret".into(),
                use_uri: false,
                // A search server takes a password over HTTPS only.
                secure: preset.kind == ConnectionKind::Elasticsearch,
                ..Default::default()
            });
            assert!(record.uri.starts_with(scheme), "{}: {}", preset.id, record.uri);
            let (cx, inputs) = open_form(cx, form.clone());
            cx.update(|window, app| {
                inputs.begin_saved_password_load(window, app);
                inputs.finish_saved_password_load(Ok(Some("s3cret".into())), window, app);
            });
            settle_dialog(cx);
            assert!(text_of(cx, &inputs.uri).starts_with(scheme), "{}: {}", preset.id, text_of(cx, &inputs.uri));
            assert_eq!(cx.read(|app| inputs.read_form(app, form.clone())).password, "", "{}: the same server", preset.id);
            type_in(cx, &inputs.port, "19999");
            settle_dialog(cx);
            assert!(text_of(cx, &inputs.uri).starts_with(scheme) && text_of(cx, &inputs.uri).contains(":19999"), "{}: {}", preset.id, text_of(cx, &inputs.uri));
            assert_eq!(cx.read(|app| inputs.read_form(app, form.clone())).password, "s3cret", "{}: another server", preset.id);
        }
    }

    #[gpui::test]
    fn a_search_url_typed_without_a_tile_keeps_its_scheme_when_a_field_changes(cx: &mut TestAppContext) {
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Elasticsearch));
        for (scheme, preset) in [("opensearch://", Some("opensearch")), ("elasticsearch://", None)] {
            type_in(cx, &inputs.uri, &format!("{scheme}search.example.com:9200"));
            settle_dialog(cx);
            type_in(cx, &inputs.port, "9201");
            settle_dialog(cx);
            assert_eq!(text_of(cx, &inputs.uri), format!("{scheme}search.example.com:9201"));
            assert_eq!(inputs.preset.get().map(|preset| preset.id), preset);
        }
    }

    #[gpui::test]
    fn a_password_typed_in_the_field_before_the_saved_one_arrives_wins(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let form = saved_postgres_form();
        let (cx, inputs) = open_form(cx, form.clone());
        cx.update(|window, app| inputs.begin_saved_password_load(window, app));
        type_in(cx, &inputs.password, "mine");
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop"));
        cx.update(|window, app| inputs.finish_saved_password_load(Ok(Some("s3cret".into())), window, app));
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "mine", "the late read does not overwrite it");
        assert_eq!(cx.read(|app| inputs.read_form(app, form)).password, "mine");
    }

    #[gpui::test]
    fn a_password_typed_in_the_url_before_the_saved_one_arrives_wins(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, saved_postgres_form());
        cx.update(|window, app| inputs.begin_saved_password_load(window, app));
        paste_in(cx, &inputs.uri, "postgresql://alice:typed@db.example.com/shop");
        cx.update(|window, app| inputs.finish_saved_password_load(Ok(Some("s3cret".into())), window, app));
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "typed");
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop"));
    }

    #[gpui::test]
    fn a_dialog_closed_before_the_saved_password_arrives_reads_nothing(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, saved_postgres_form());
        cx.update(|window, app| {
            inputs.begin_saved_password_load(window, app);
            inputs.clear_secrets(window, app);
            inputs.finish_saved_password_load(Ok(Some("s3cret".into())), window, app);
        });
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "");
        assert!(inputs.saved_password.as_ref().unwrap().loaded.borrow().is_none());
    }

    #[gpui::test]
    fn the_recovery_card_counts_the_saved_password_in_the_field_as_the_password(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (form, _) = saved_form(ConnectionFormState {
            kind: ConnectionKind::Postgres,
            host: "db.example.com".into(),
            username: "alice".into(),
            database: "shop".into(),
            password: "s3cret".into(),
            use_uri: false,
            ..Default::default()
        });
        let (cx, inputs) = open_form(cx, form.clone());
        cx.update(|window, app| inputs.finish_saved_password_load(Ok(Some("s3cret".into())), window, app));
        settle_dialog(cx);
        let kept = cx.read(|app| inputs.read_form_keeping_password(app, form.clone()));
        assert_eq!(kept.password, "s3cret");
        assert!(kept.validate_recovery().is_ok());
        let plain = cx.read(|app| inputs.read_form(app, form));
        assert_eq!(plain.password, "", "a plain save leaves the secret alone");
    }


    fn saved_cluster_form() -> (ConnectionFormState, engine_storage::connection::SavedConnectionRecord) {
        saved_form(ConnectionFormState {
            kind: ConnectionKind::Mongodb,
            uri: "mongodb+srv://u@cluster0.example.com/app".into(),
            password: "s3cret".into(),
            use_uri: true,
            ..Default::default()
        })
    }

    /// Nothing the dialog hands to a save or a connect holds a character of the mask.
    fn assert_no_mask_anywhere(cx: &mut gpui::VisualTestContext, inputs: &ConnectionDialogInputs, step: &str) {
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(inputs.selected_kind())));
        form.name = "n".into();
        let kept = cx.read(|app| inputs.read_form_keeping_password(app, ConnectionFormState::new(inputs.selected_kind())));
        for (what, text) in [
            ("the Password field", text_of(cx, &inputs.password)),
            ("the form's password", form.password.clone()),
            ("the form's URL", form.uri.clone()),
            ("the recovery form's password", kept.password.clone()),
            ("the recovery form's URL", kept.uri.clone()),
            ("the password in the URL", form.password_from_uri().unwrap_or_default()),
            ("the persisted URL", form.persisted_uri().unwrap_or_default()),
            ("the runtime URL", form.runtime_uri().unwrap_or_default()),
        ] {
            assert!(!text.contains(MASK_CHAR), "{step}: {what} holds the mask: {text}");
        }
    }

    #[gpui::test]
    fn no_path_leaves_the_mask_in_a_password_a_save_or_a_connect(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (form, _) = saved_cluster_form();
        let (cx, inputs) = open_form(cx, form);
        cx.update(|window, app| {
            inputs.begin_saved_password_load(window, app);
            inputs.finish_saved_password_load(Ok(Some("s3cret".into())), window, app);
        });
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.uri), masked("mongodb+srv://u@@cluster0.example.com/app"));
        assert_no_mask_anywhere(cx, &inputs, "loaded");
        let eye = |cx: &mut gpui::VisualTestContext| {
            settle_dialog(cx);
            let bounds = cx.debug_bounds("connection-config-url-reveal").expect("the eye is shown");
            cx.simulate_click(bounds.center(), Default::default());
            settle_dialog(cx);
        };
        // The Password field emptied: the URL used as entered loses its mask with it.
        type_in(cx, &inputs.password, "");
        assert_eq!(text_of(cx, &inputs.uri), "mongodb+srv://u@cluster0.example.com/app");
        assert_no_mask_anywhere(cx, &inputs, "emptied");
        // The eye over no password shows nothing; typing after it is just typing.
        eye(cx);
        let end = text_of(cx, &inputs.uri).len();
        put_caret(cx, &inputs.uri, end);
        cx.simulate_input("x");
        settle_dialog(cx);
        assert_no_mask_anywhere(cx, &inputs, "typed after the eye");
        eye(cx);

        // A mask left in the URL with an empty field (however it got there): the eye takes it
        // out, and what is typed beside it never becomes a password with bullets.
        for revealed_first in [false, true] {
            cx.update(|window, app| {
                replace_input(&inputs.password, "", window, app);
                replace_input(&inputs.uri, &masked("mongodb+srv://u@@cluster0.example.com/app"), window, app);
                inputs.url_has_secret.set(true);
            });
            if revealed_first {
                eye(cx);
                assert!(!text_of(cx, &inputs.uri).contains(MASK_CHAR), "the eye over no password takes the mask out");
                eye(cx);
                cx.update(|window, app| {
                    replace_input(&inputs.uri, &masked("mongodb+srv://u@@cluster0.example.com/app"), window, app);
                    inputs.url_has_secret.set(true);
                });
            }
            let url = text_of(cx, &inputs.uri);
            let after_mask = url.find('@').unwrap();
            put_caret(cx, &inputs.uri, after_mask);
            cx.simulate_input("x");
            settle_dialog(cx);
            assert_no_mask_anywhere(cx, &inputs, "x typed after a stale mask");
            assert_eq!(text_of(cx, &inputs.password), "x");
        }
        // Even a URL the box holds with the mask and text, saved as it stands, carries no bullet.
        cx.update(|window, app| {
            replace_input(&inputs.password, "", window, app);
            replace_input(&inputs.uri, &format!("mongodb+srv://u:{MASK}x@cluster0.example.com/app"), window, app);
        });
        assert_no_mask_anywhere(cx, &inputs, "a stale mask with text, never typed");
    }

    #[gpui::test]
    fn a_new_password_typed_in_the_field_is_written_into_a_url_used_as_entered(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (form, original) = saved_cluster_form();
        let (cx, inputs) = open_form(cx, form.clone());
        cx.update(|window, app| {
            inputs.begin_saved_password_load(window, app);
            inputs.finish_saved_password_load(Ok(Some("old".into())), window, app);
        });
        settle_dialog(cx);
        // The eye open: the URL says the password.
        let bounds = cx.debug_bounds("connection-config-url-reveal").unwrap();
        cx.simulate_click(bounds.center(), Default::default());
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.uri), "mongodb+srv://u:old@cluster0.example.com/app");
        type_in(cx, &inputs.password, "new");
        assert_eq!(text_of(cx, &inputs.uri), "mongodb+srv://u:new@cluster0.example.com/app", "the field is written into the URL");
        // Editing the URL then does not bring the old one back.
        let end = text_of(cx, &inputs.uri).len();
        put_caret(cx, &inputs.uri, end);
        cx.simulate_input("?retryWrites=true");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "new");
        let mut edited = cx.read(|app| inputs.read_form(app, form));
        assert_eq!(edited.password, "new");
        let record = edited.to_record_saving(2.0, Some(&original), true).unwrap();
        assert!(record.save_password && !record.uri.contains("new") && !record.uri.contains("old"), "{}", record.uri);
        // Hidden again: the URL says the mask; emptied: nothing.
        let bounds = cx.debug_bounds("connection-config-url-reveal").unwrap();
        cx.simulate_click(bounds.center(), Default::default());
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.uri), masked("mongodb+srv://u@@cluster0.example.com/app?retryWrites=true"));
        type_in(cx, &inputs.password, "");
        assert_eq!(text_of(cx, &inputs.uri), "mongodb+srv://u@cluster0.example.com/app?retryWrites=true");
    }

    #[gpui::test]
    fn the_automatic_tls_default_shown_in_the_url_does_not_become_a_choice(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Postgres));
        type_in(cx, &inputs.username, "alice");
        type_in(cx, &inputs.host, "db.example.com");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db.example.com?sslmode=require");
        // An edit of the URL (a port typed in it) keeps the mode on "Default".
        put_caret(cx, &inputs.uri, "postgresql://alice@db.example.com".len());
        cx.simulate_input(":5433");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.port), "5433");
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, crate::connection_tls::TlsMode::Default);
        // Then a host that needs no TLS: nothing makes it required.
        type_in(cx, &inputs.host, "localhost");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@localhost:5433");
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Postgres)));
        form.name = "n".into();
        assert!(!form.persisted_uri().unwrap().contains("sslmode"), "{}", form.persisted_uri().unwrap());
        // A mode the user picks in the URL is theirs.
        paste_in(cx, &inputs.uri, "postgresql://alice@db.example.com?sslmode=verify-full");
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, crate::connection_tls::TlsMode::VerifyFull);
    }

    #[gpui::test]
    fn the_automatic_https_default_of_clickhouse_does_not_become_a_choice(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Clickhouse));
        type_in(cx, &inputs.host, "ch.example.com");
        type_in(cx, &inputs.port, "8443");
        assert!(text_of(cx, &inputs.uri).contains("secure=true"), "{}", text_of(cx, &inputs.uri));
        assert!(!inputs.secure.get());
        let end = text_of(cx, &inputs.uri).len();
        put_caret(cx, &inputs.uri, end);
        cx.simulate_input("&x=1");
        settle_dialog(cx);
        assert!(!inputs.secure.get(), "the URL edit made no choice of it");
        type_in(cx, &inputs.port, "8123");
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Clickhouse)));
        form.name = "n".into();
        assert!(!form.persisted_uri().unwrap().contains("secure"), "{}", form.persisted_uri().unwrap());
    }

    #[gpui::test]
    fn the_secure_checkbox_and_the_tunnel_switch_spell_the_url_again(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Clickhouse));
        type_in(cx, &inputs.host, "ch.example.com");
        type_in(cx, &inputs.port, "9440");
        assert_eq!(text_of(cx, &inputs.uri), "clickhouse://ch.example.com:9440");
        settle_dialog(cx);
        let row = cx.debug_bounds("connection-config-secure").unwrap();
        cx.simulate_click(
            gpui::point(row.origin.x + px(LABEL_WIDTH + 12.0 + 40.0), row.origin.y + row.size.height / 2.0),
            Default::default(),
        );
        settle_dialog(cx);
        assert!(inputs.secure.get());
        assert!(text_of(cx, &inputs.uri).contains("secure=true"), "{}", text_of(cx, &inputs.uri));
    }

    #[gpui::test]
    fn the_tunnel_switch_takes_the_automatic_tls_default_out_of_the_url(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Postgres));
        type_in(cx, &inputs.host, "db.example.com");
        assert!(text_of(cx, &inputs.uri).contains("sslmode=require"));
        inputs.tab.set(ConfigTab::Tunnel);
        settle_dialog(cx);
        let bounds = cx.debug_bounds("ssh-enable-switch").expect("the tunnel switch is shown");
        cx.simulate_click(bounds.center(), Default::default());
        settle_dialog(cx);
        assert!(inputs.ssh.enabled.get());
        assert!(!text_of(cx, &inputs.uri).contains("sslmode"), "{}", text_of(cx, &inputs.uri));
    }

    #[gpui::test]
    fn closing_the_dialog_takes_the_password_out_of_the_url_box_too(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        paste_in(cx, &inputs.uri, "postgresql://alice:s3cret@db.example.com/shop");
        let bounds = cx.debug_bounds("connection-config-url-reveal").unwrap();
        cx.simulate_click(bounds.center(), Default::default());
        settle_dialog(cx);
        assert!(text_of(cx, &inputs.uri).contains("s3cret"));
        cx.update(|window, app| inputs.clear_secrets(window, app));
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice@db.example.com/shop");
        assert_eq!(text_of(cx, &inputs.password), "");
        assert!(!inputs.url_revealed.get());
    }


    #[gpui::test]
    fn a_tls_choice_typed_for_an_address_without_the_default_is_kept_for_clickhouse(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Clickhouse));
        for pasted in [
            "clickhouse://u:pw@ch2.example.com:9443/db?secure=true",
            "https://u:pw@ch2.example.com:9443/db",
        ] {
            // The URL shows `secure=true` only as the default for this address ...
            type_in(cx, &inputs.host, "ch.example.com");
            type_in(cx, &inputs.port, "8443");
            assert!(inputs.url_default_tls.get() && !inputs.secure.get());
            // ... and the address pasted over it gets no default: the choice in it is the user's.
            paste_in(cx, &inputs.uri, pasted);
            assert!(inputs.secure.get(), "{pasted}: Secure stays on");
            let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Clickhouse)));
            form.name = "n".into();
            assert!(form.persisted_uri().unwrap().contains("secure=true"), "{pasted}: {}", form.persisted_uri().unwrap());
            cx.update(|window, app| {
                inputs.secure.set(false);
                replace_input(&inputs.port, "", window, app);
            });
        }
        // An address that gets the default anyway: the URL edit still makes no choice of it.
        type_in(cx, &inputs.host, "ch.example.com");
        type_in(cx, &inputs.port, "8443");
        paste_in(cx, &inputs.uri, "clickhouse://u:pw@ch.example.com:8443/db?secure=true");
        assert!(!inputs.secure.get());
    }

    /// A saved connection of `kind` whose URL says `uri`, as the Edit dialog opens it.
    fn reopened(kind: ConnectionKind, uri: &str) -> ConnectionFormState {
        ConnectionFormState::from_saved(&crate::connections::SavedConnection {
            id: uuid::Uuid::new_v4(),
            name: "Saved".into(),
            uri: uri.into(),
            kind,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        })
    }

    #[gpui::test]
    fn a_tls_mode_typed_into_the_url_params_beats_the_saved_one_and_moves_to_the_tab(cx: &mut TestAppContext) {
        use crate::connection_tls::TlsMode;
        cx.dispatcher.allow_parking();
        let saved = reopened(ConnectionKind::Postgres, "postgresql://app_user@db.example.test:5432/app?sslmode=require");
        let (cx, inputs) = open_form(cx, saved.clone());
        let shown = |cx: &mut gpui::VisualTestContext| cx.read(|app| inputs.tls.shown_for_test(app)).0;
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, TlsMode::Require);
        assert_eq!(shown(cx).as_deref(), Some(&*t!("connection_dialog.tls_mode_require")));
        assert_eq!(text_of(cx, &inputs.uri_options), "");
        // The user types in the URL params, the caret still in the box.
        type_in(cx, &inputs.uri_options, "sslmode=disable");
        let form = cx.read(|app| inputs.read_form(app, saved.clone()));
        assert_eq!(form.runtime_uri().unwrap(), "postgresql://app_user@db.example.test:5432/app?sslmode=disable", "Test");
        assert_eq!(form.persisted_uri().unwrap(), "postgresql://app_user@db.example.test:5432/app?sslmode=disable", "Save");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://app_user@db.example.test:5432/app?sslmode=disable", "the URL box");
        assert_eq!(text_of(cx, &inputs.uri_options), "sslmode=disable", "the text is not touched under the caret");
        // The box loses focus: the tab shows the typed mode, and the params no longer say it.
        type_in(cx, &inputs.name, "Renamed");
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, TlsMode::Disable);
        assert_eq!(shown(cx).as_deref(), Some(&*t!("connection_dialog.tls_mode_off")));
        assert_eq!(text_of(cx, &inputs.uri_options), "");
        let form = cx.read(|app| inputs.read_form(app, saved.clone()));
        assert_eq!(form.persisted_uri().unwrap(), "postgresql://app_user@db.example.test:5432/app?sslmode=disable");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://app_user@db.example.test:5432/app?sslmode=disable");
        // Enter commits too, and a CA file typed with it goes to the tab as well.
        type_in(cx, &inputs.uri_options, "application_name=x&sslmode=verify-ca&sslrootcert=%2Fetc%2Fca.pem");
        cx.simulate_keystrokes("enter");
        settle_dialog(cx);
        let tls = cx.read(|app| inputs.tls.read(app));
        assert_eq!((tls.mode, tls.ca_file.as_str()), (TlsMode::VerifyCa, "/etc/ca.pem"));
        assert_eq!(text_of(cx, &inputs.uri_options), "application_name=x");
    }

    /// Opens the Mode dropdown by a click and picks the entry `steps` away from the selected one (`down` or `up`) with the keyboard, as
    /// a user does.
    fn pick_redis_mode(cx: &mut gpui::VisualTestContext, key: &str, steps: usize) {
        let select = cx.debug_bounds("connection-config-redis-mode-select").expect("the Mode select is drawn");
        cx.simulate_click(select.center(), Default::default());
        settle_dialog(cx);
        cx.simulate_keystrokes(&format!("{}enter", format!("{key} ").repeat(steps)));
        settle_dialog(cx);
    }

    #[gpui::test]
    fn the_redis_mode_select_switches_between_standalone_sentinel_and_cluster_and_writes_the_url(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Redis));
        let drawn = |cx: &mut gpui::VisualTestContext, selector: &'static str| cx.debug_bounds(selector).is_some();
        type_in(cx, &inputs.host, "cache-1.example.test");
        type_in(cx, &inputs.port, "26379");

        // Standalone: the select, and none of what a Sentinel or a cluster adds.
        assert_eq!(inputs.redis_mode.get(), RedisMode::Standalone);
        assert!(drawn(cx, "connection-config-redis-mode-select"));
        for selector in ["connection-config-redis-master", "connection-config-redis-nodes", "connection-config-redis-sentinel-user"] {
            assert!(!drawn(cx, selector), "{selector}");
        }
        assert_eq!(text_of(cx, &inputs.uri), "redis://cache-1.example.test:26379");

        // Sentinel: the dropdown lists the three, a pick moves the mode, the rows appear.
        pick_redis_mode(cx, "down", 1);
        assert_eq!(inputs.redis_mode.get(), RedisMode::Sentinel);
        for selector in [
            "connection-config-redis-master",
            "connection-config-redis-nodes",
            "connection-config-redis-sentinel-user",
            "connection-config-redis-sentinel-password",
        ] {
            assert!(drawn(cx, selector), "{selector}");
        }
        assert!(text_of(cx, &inputs.uri).contains("mode=sentinel"), "the URL box says the mode: {}", text_of(cx, &inputs.uri));
        type_in(cx, &inputs.redis_master, "mymaster");
        type_in(cx, &inputs.redis_nodes, "cache-2.example.test:26379, cache-3.example.test");
        type_in(cx, &inputs.redis_sentinel_user, "watch");
        type_in(cx, &inputs.redis_sentinel_password, "s3cret");
        type_in(cx, &inputs.username, "app");
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Redis)));
        assert_eq!(
            form.persisted_uri().unwrap(),
            "redis://app@cache-1.example.test:26379?mode=sentinel&master=mymaster&nodes=cache-2.example.test:26379,cache-3.example.test&sentinel_user=watch",
            "the saved URL keeps no password"
        );
        assert!(form.runtime_uri().unwrap().contains("&sentinel_password=s3cret"), "Test connects with it");
        assert_eq!(form.sentinel_password_from_uri().as_deref(), Some("s3cret"), "Save moves it to the credential store");
        assert!(!text_of(cx, &inputs.uri).contains("s3cret"), "the URL box never shows it");

        // Dismissing the dropdown changes nothing, and it reopens on the selection: one step down is Cluster.
        let select = cx.debug_bounds("connection-config-redis-mode-select").expect("the select");
        cx.simulate_click(select.center(), Default::default());
        settle_dialog(cx);
        cx.simulate_keystrokes("escape");
        settle_dialog(cx);
        assert_eq!(inputs.redis_mode.get(), RedisMode::Sentinel);
        pick_redis_mode(cx, "down", 1);
        assert_eq!(inputs.redis_mode.get(), RedisMode::Cluster);
        assert!(!drawn(cx, "connection-config-redis-master") && !drawn(cx, "connection-config-redis-sentinel-user"));
        assert!(drawn(cx, "connection-config-redis-nodes"));
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Redis)));
        assert_eq!(
            form.persisted_uri().unwrap(),
            "redis://app@cache-1.example.test:6379?mode=cluster&nodes=cache-2.example.test:26379,cache-3.example.test",
            "a cluster has no master and no Sentinel login, and the port was the Sentinels' default"
        );

        // Back to Standalone: the URL is the plain one again.
        pick_redis_mode(cx, "up", 2);
        assert_eq!(inputs.redis_mode.get(), RedisMode::Standalone);
        assert_eq!(text_of(cx, &inputs.uri), "redis://app@cache-1.example.test:6379");
    }

    /// Opens the Sign in dropdown by a click and picks the entry `steps` below the selected one with the keyboard.
    fn pick_kafka_sasl(cx: &mut gpui::VisualTestContext, steps: usize) {
        let select = cx.debug_bounds("connection-config-kafka-sasl-select").expect("the Sign in select is drawn");
        cx.simulate_click(select.center(), Default::default());
        settle_dialog(cx);
        cx.simulate_keystrokes(&format!("{}enter", "down ".repeat(steps)));
        settle_dialog(cx);
    }

    #[gpui::test]
    fn the_kafka_dialog_signs_in_with_the_picked_mechanism_and_writes_the_bootstrap_url(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Kafka));
        let drawn = |cx: &mut gpui::VisualTestContext, selector: &'static str| cx.debug_bounds(selector).is_some();
        type_in(cx, &inputs.host, "b1.example.test, b2.example.test:9093");
        assert_eq!(inputs.kafka_sasl.get(), KafkaSasl::None);
        assert!(drawn(cx, "connection-config-kafka-sasl-select") && !drawn(cx, "connection-config-database"));
        assert_eq!(text_of(cx, &inputs.uri), "kafka://b1.example.test:9092,b2.example.test:9093");
        // Without a mechanism a login is refused with what to do about it.
        type_in(cx, &inputs.username, "ops");
        type_in(cx, &inputs.password, "s3/cret");
        let form = |cx: &mut gpui::VisualTestContext| cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Kafka)));
        assert_eq!(form(cx).validate().unwrap_err(), t!("connection_form.kafka_login_needs_sasl"));
        // The dropdown lists None, PLAIN, SCRAM-SHA-256 and SCRAM-SHA-512: three steps down is the last.
        pick_kafka_sasl(cx, 3);
        assert_eq!(inputs.kafka_sasl.get(), KafkaSasl::Scram512);
        assert!(text_of(cx, &inputs.uri).contains("sasl=scram-sha-512"), "{}", text_of(cx, &inputs.uri));
        assert!(!text_of(cx, &inputs.uri).contains("s3"), "the URL box never shows the password");
        let ready = form(cx);
        assert!(ready.validate().is_ok(), "{:?}", ready.validate());
        assert_eq!(ready.persisted_uri().unwrap(), "kafka://ops@b1.example.test:9092,b2.example.test:9093/?sasl=scram-sha-512");
        assert_eq!(ready.runtime_uri().unwrap(), "kafka://ops:s3%2Fcret@b1.example.test:9092,b2.example.test:9093/?sasl=scram-sha-512");
        // Escape dismisses the dropdown and keeps the choice; back up to None.
        let select = cx.debug_bounds("connection-config-kafka-sasl-select").expect("the select");
        cx.simulate_click(select.center(), Default::default());
        settle_dialog(cx);
        cx.simulate_keystrokes("escape");
        settle_dialog(cx);
        assert_eq!(inputs.kafka_sasl.get(), KafkaSasl::Scram512);
        // TLS shows its rows, and the files of a client certificate go together.
        assert!(!drawn(cx, "connection-config-kafka-client-cert"));
        let secure = cx.debug_bounds("connection-config-secure").expect("the TLS row");
        cx.simulate_click(gpui::point(secure.origin.x + px(LABEL_WIDTH + 12.0 + 40.0), secure.origin.y + secure.size.height / 2.0), Default::default());
        settle_dialog(cx);
        assert!(inputs.secure.get() && drawn(cx, "connection-config-kafka-client-cert") && drawn(cx, "connection-config-kafka-client-key") && drawn(cx, "connection-config-ca-cert"));
        type_in(cx, &inputs.kafka_client_cert, "/etc/ssl/client.pem");
        assert_eq!(form(cx).validate().unwrap_err(), t!("connection_form.kafka_client_files_together"));
        type_in(cx, &inputs.kafka_client_key, "/etc/ssl/client.key");
        let uri = form(cx).persisted_uri().unwrap();
        assert!(uri.contains("tls=true") && uri.contains("client_cert=%2Fetc%2Fssl%2Fclient.pem") && uri.contains("client_key=%2Fetc%2Fssl%2Fclient.key"), "{uri}");
        // A URL typed in fills the fields back.
        type_in(cx, &inputs.uri, "kafka://alice:pw@k1:9094/?sasl=plain&show_internal=true");
        cx.update(|window, app| inputs.apply_uri_to_fields(window, app).unwrap());
        settle_dialog(cx);
        assert_eq!(inputs.kafka_sasl.get(), KafkaSasl::Plain);
        assert!(inputs.kafka_show_internal.get() && !inputs.secure.get());
        assert_eq!((text_of(cx, &inputs.host).as_str(), text_of(cx, &inputs.port).as_str(), text_of(cx, &inputs.username).as_str()), ("k1", "9094", "alice"));
    }

    /// `nats://TOKEN@host` typed in the URL box is a token: it goes to the secret field, is not saved as a user name, and the box
    /// shows it masked once it is left.
    #[gpui::test]
    fn a_nats_url_with_a_user_alone_is_a_token_and_is_masked_in_the_box(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Nats));
        type_in(cx, &inputs.uri, "nats://s3cr3t-token@nats.example.test:4223");
        assert_eq!(inputs.nats_auth.get(), NatsAuth::Token);
        assert_eq!((text_of(cx, &inputs.password).as_str(), text_of(cx, &inputs.username).as_str()), ("s3cr3t-token", ""));
        assert_eq!((text_of(cx, &inputs.host).as_str(), text_of(cx, &inputs.port).as_str()), ("nats.example.test", "4223"));
        cx.update(|window, app| inputs.name.update(app, |state, cx| state.focus(window, cx)));
        settle_dialog(cx);
        let shown = text_of(cx, &inputs.uri);
        assert!(!shown.contains("s3cr3t") && shown.contains(URL_PASSWORD_MASK) && shown.contains("auth=token"), "{shown}");
        let form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Nats)));
        assert_eq!(form.persisted_uri().unwrap(), "nats://nats.example.test:4223?auth=token");
        assert_eq!(form.password, "s3cr3t-token");
    }

    #[gpui::test]
    fn the_redis_port_follows_the_mode_only_while_it_holds_the_default_of_the_one_before(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Redis));
        type_in(cx, &inputs.host, "cache-1.example.test");
        type_in(cx, &inputs.port, "6379");
        pick_redis_mode(cx, "down", 1);
        assert_eq!(text_of(cx, &inputs.port), "26379", "Sentinels listen on 26379");
        pick_redis_mode(cx, "down", 1);
        assert_eq!(text_of(cx, &inputs.port), "6379", "a cluster's nodes on 6379 again");
        // A port the user typed stays through every switch.
        type_in(cx, &inputs.port, "7000");
        pick_redis_mode(cx, "up", 1);
        assert_eq!(text_of(cx, &inputs.port), "7000");
        pick_redis_mode(cx, "up", 1);
        assert_eq!(text_of(cx, &inputs.port), "7000");
        // Standalone to Cluster changes nothing: both use 6379.
        type_in(cx, &inputs.port, "6379");
        pick_redis_mode(cx, "down", 2);
        assert_eq!((inputs.redis_mode.get(), text_of(cx, &inputs.port).as_str()), (RedisMode::Cluster, "6379"));
    }

    #[gpui::test]
    fn a_driver_that_cannot_reach_sentinels_or_clusters_says_so_when_one_is_picked(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Redis));
        let note = |cx: &mut gpui::VisualTestContext| cx.debug_bounds("connection-config-redis-driver-note").is_some();
        inputs.set_redis_topology_support(Some(false));
        settle_dialog(cx);
        assert!(!note(cx), "Standalone needs nothing new");
        pick_redis_mode(cx, "down", 1);
        assert!(note(cx), "Sentinel");
        pick_redis_mode(cx, "down", 1);
        assert!(note(cx), "Cluster");
        inputs.set_redis_topology_support(Some(true));
        settle_dialog(cx);
        assert!(!note(cx), "a driver that has it says nothing");
        inputs.set_redis_topology_support(None);
        settle_dialog(cx);
        assert!(!note(cx), "nor does one that is not known");
        pick_redis_mode(cx, "up", 2);
        inputs.set_redis_topology_support(Some(false));
        settle_dialog(cx);
        assert!(!note(cx));
    }

    #[gpui::test]
    fn a_saved_sentinel_url_reopens_with_its_mode_master_and_nodes_in_their_fields(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let saved = reopened(
            ConnectionKind::Redis,
            "rediss://app@cache-1.example.test:26379/0?mode=sentinel&master=mymaster&nodes=cache-2.example.test:26379,cache-3.example.test:26380&sentinel_user=watch&protocol=resp3",
        );
        assert_eq!(saved.redis_mode, RedisMode::Sentinel);
        let (cx, inputs) = open_form(cx, saved.clone());
        assert_eq!(inputs.redis_mode.get(), RedisMode::Sentinel);
        assert_eq!(text_of(cx, &inputs.redis_master), "mymaster");
        assert_eq!(text_of(cx, &inputs.redis_nodes), "cache-2.example.test:26379, cache-3.example.test:26380");
        assert_eq!(text_of(cx, &inputs.redis_sentinel_user), "watch");
        assert_eq!(text_of(cx, &inputs.uri_options), "protocol=resp3", "the other options stay where they were");
        let form = cx.read(|app| inputs.read_form(app, saved.clone()));
        assert_eq!(
            form.persisted_uri().unwrap(),
            "rediss://app@cache-1.example.test:26379/0?protocol=resp3&mode=sentinel&master=mymaster&nodes=cache-2.example.test:26379,cache-3.example.test:26380&sentinel_user=watch"
        );
        // A connection saved before Sentinel and cluster support is a standalone one, whatever its options say.
        let old = reopened(ConnectionKind::Redis, "redis://:@cache.example.test:6379/2?protocol=resp3&mode=ro");
        assert_eq!(old.redis_mode, RedisMode::Standalone);
        assert_eq!(old.uri_options, "protocol=resp3&mode=ro");
    }

    #[gpui::test]
    fn a_remote_default_does_not_override_a_tls_mode_typed_into_the_url_params(cx: &mut TestAppContext) {
        use crate::connection_tls::TlsMode;
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Postgres));
        type_in(cx, &inputs.host, "db.example.test");
        assert!(inputs.url_default_tls.get());
        type_in(cx, &inputs.uri_options, "sslmode=disable");
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Postgres)));
        form.name = "n".into();
        assert_eq!(form.runtime_uri().unwrap(), "postgresql://db.example.test/postgres?sslmode=disable");
        type_in(cx, &inputs.name, "n");
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, TlsMode::Disable);
        assert!(!inputs.url_default_tls.get());
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://db.example.test?sslmode=disable");
    }

    #[gpui::test]
    fn a_mongo_tls_switch_typed_into_the_url_params_moves_to_the_tab(cx: &mut TestAppContext) {
        use crate::connection_tls::TlsMode;
        cx.dispatcher.allow_parking();
        let saved = reopened(ConnectionKind::Mongodb, "mongodb://app_user@db.example.test:27017/app?tls=true");
        let (cx, inputs) = open_form(cx, saved.clone());
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, TlsMode::VerifyFull);
        type_in(cx, &inputs.uri_options, "tls=false");
        let form = cx.read(|app| inputs.read_form(app, saved.clone()));
        assert_eq!(form.runtime_uri().unwrap(), "mongodb://app_user@db.example.test:27017/app?tls=false");
        type_in(cx, &inputs.name, "Renamed");
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, TlsMode::Disable);
        assert_eq!(cx.read(|app| inputs.tls.shown_for_test(app)).0.as_deref(), Some(&*t!("connection_dialog.tls_mode_off")));
        assert_eq!(text_of(cx, &inputs.uri_options), "");
        assert_eq!(text_of(cx, &inputs.uri), "mongodb://app_user@db.example.test:27017/app?tls=false");
    }

    #[gpui::test]
    fn clickhouse_secure_typed_into_the_url_params_moves_to_the_switch(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let saved = reopened(ConnectionKind::Clickhouse, "clickhouse://app_user@db.example.test:8443/app?secure=true");
        let (cx, inputs) = open_form(cx, saved.clone());
        assert!(inputs.secure.get());
        type_in(cx, &inputs.uri_options, "secure=false&log_comment=x");
        let form = cx.read(|app| inputs.read_form(app, saved.clone()));
        assert_eq!(form.runtime_uri().unwrap(), "clickhouse://app_user@db.example.test:8443/app?log_comment=x");
        type_in(cx, &inputs.name, "Renamed");
        assert!(!inputs.secure.get());
        assert_eq!(text_of(cx, &inputs.uri_options), "log_comment=x");
        assert_eq!(text_of(cx, &inputs.uri), "clickhouse://app_user@db.example.test:8443/app?log_comment=x");
    }

    #[gpui::test]
    fn a_tls_mode_typed_for_a_host_without_the_default_is_kept_for_postgres(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Postgres));
        type_in(cx, &inputs.host, "db.example.com");
        assert!(inputs.url_default_tls.get());
        // With no host there is no URL to rewrite: the box, and the flag, stay.
        type_in(cx, &inputs.host, "");
        assert!(inputs.url_default_tls.get(), "the box is not rewritten: it still shows the default");
        type_in(cx, &inputs.host, "db.example.com");
        assert!(inputs.url_default_tls.get());
        paste_in(cx, &inputs.uri, "postgresql://u@localhost/db?sslmode=require");
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, crate::connection_tls::TlsMode::Require);
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Postgres)));
        form.name = "n".into();
        assert!(form.persisted_uri().unwrap().contains("sslmode=require"), "{}", form.persisted_uri().unwrap());
    }

    #[gpui::test]
    fn a_bullet_typed_in_the_url_with_the_password_shown_is_a_character(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        paste_in(cx, &inputs.uri, "postgresql://alice:abc@db.example.com/shop");
        let eye = |cx: &mut gpui::VisualTestContext| {
            settle_dialog(cx);
            let bounds = cx.debug_bounds("connection-config-url-reveal").expect("the eye is shown");
            cx.simulate_click(bounds.center(), Default::default());
            settle_dialog(cx);
        };
        eye(cx);
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice:abc@db.example.com/shop");
        paste_in(cx, &inputs.uri, "postgresql://alice:x\u{2022}y@db.example.com/shop");
        assert_eq!(text_of(cx, &inputs.password), "x\u{2022}y", "not merged into the old password");
        // Hidden again: the same password, behind the mask.
        eye(cx);
        assert_eq!(text_of(cx, &inputs.password), "x\u{2022}y");
        assert_eq!(text_of(cx, &inputs.uri), masked("postgresql://alice@@db.example.com/shop"));
    }

    #[gpui::test]
    fn a_password_for_a_cluster_url_without_a_user_saves_no_stray_at_sign(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (form, original) = saved_form(ConnectionFormState {
            kind: ConnectionKind::Mongodb,
            uri: "mongodb+srv://cluster0.example.com/app".into(),
            password: "s3cret".into(),
            use_uri: true,
            ..Default::default()
        });
        assert_eq!(original.uri, "mongodb+srv://cluster0.example.com/app");
        let (cx, inputs) = open_form(cx, form.clone());
        cx.update(|window, app| {
            inputs.begin_saved_password_load(window, app);
            inputs.finish_saved_password_load(Ok(Some("s3cret".into())), window, app);
        });
        settle_dialog(cx);
        type_in(cx, &inputs.password, "n3w");
        let mut edited = cx.read(|app| inputs.read_form(app, form));
        edited.name = "n".into();
        assert_eq!(edited.persisted_uri().unwrap(), "mongodb+srv://cluster0.example.com/app");
        assert_eq!(edited.to_record_saving(2.0, Some(&original), true).unwrap().uri, "mongodb+srv://cluster0.example.com/app");
    }


    #[gpui::test]
    fn a_db2_url_fills_the_fields_and_the_options_it_carries_are_saved_as_typed(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        let value = |cx: &mut gpui::VisualTestContext, input: &Entity<InputState>| text_of(cx, input);
        // The scheme names the type, as it does for the other databases.
        paste_in(
            cx,
            &inputs.uri,
            "db2://db2inst1:p%40ss@db.example.com:50443/SAMPLE?tls=true&ca_cert=%2Fca.pem&server_name=db.internal&security=encrypted&connect_timeout=7",
        );
        assert_eq!(inputs.selected_kind(), ConnectionKind::Db2);
        assert_eq!(value(cx, &inputs.host), "db.example.com");
        assert_eq!(value(cx, &inputs.port), "50443");
        assert_eq!(value(cx, &inputs.username), "db2inst1");
        assert_eq!(value(cx, &inputs.password), "p@ss");
        assert_eq!(value(cx, &inputs.database), "SAMPLE");
        assert_eq!(value(cx, &inputs.connect_timeout), "7");
        assert_eq!(value(cx, &inputs.uri_options), "tls=true&ca_cert=%2Fca.pem&server_name=db.internal&security=encrypted");
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Db2)));
        form.name = "n".into();
        assert_eq!(
            form.persisted_uri().unwrap(),
            "db2://db2inst1@db.example.com:50443/SAMPLE?tls=true&ca_cert=%2Fca.pem&server_name=db.internal&security=encrypted&connect_timeout=7"
        );
        assert_eq!(form.to_record(1.0, None).unwrap().db_type, "db2");
        assert_eq!(kind_label(ConnectionKind::Db2), "IBM Db2");
    }

    #[gpui::test]
    fn a_firebird_url_fills_the_fields_and_keeps_the_slash_of_an_absolute_path(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        let value = |cx: &mut gpui::VisualTestContext, input: &Entity<InputState>| text_of(cx, input);
        paste_in(
            cx,
            &inputs.uri,
            "firebird://SYSDBA:p%40ss@db.example.com:3051//var/lib/firebird/data/app.fdb?charset=WIN1252&role=REPORTER&wire_crypt=required&connect_timeout=7",
        );
        assert_eq!(inputs.selected_kind(), ConnectionKind::Firebird);
        assert_eq!((value(cx, &inputs.host).as_str(), value(cx, &inputs.port).as_str()), ("db.example.com", "3051"));
        assert_eq!((value(cx, &inputs.username).as_str(), value(cx, &inputs.password).as_str()), ("SYSDBA", "p@ss"));
        assert_eq!(value(cx, &inputs.database), "/var/lib/firebird/data/app.fdb");
        assert_eq!((value(cx, &inputs.firebird_charset).as_str(), value(cx, &inputs.firebird_role).as_str()), ("WIN1252", "REPORTER"));
        assert_eq!((inputs.firebird_wire_crypt.get(), value(cx, &inputs.connect_timeout).as_str(), value(cx, &inputs.uri_options).as_str()), (FirebirdWireCrypt::Required, "7", ""));
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Firebird)));
        form.name = "n".into();
        assert_eq!(
            form.persisted_uri().unwrap(),
            "firebird://SYSDBA@db.example.com:3051//var/lib/firebird/data/app.fdb?connect_timeout=7&charset=WIN1252&role=REPORTER&wire_crypt=required"
        );
        assert_eq!(form.to_record(1.0, None).unwrap().db_type, "firebird");
        assert_eq!(kind_label(ConnectionKind::Firebird), "Firebird");
        // Editing a field writes the URL box again, the options included.
        type_in(cx, &inputs.firebird_role, "AUDITOR");
        assert!(text_of(cx, &inputs.uri).contains("role=AUDITOR") && !text_of(cx, &inputs.uri).contains("REPORTER"), "{}", text_of(cx, &inputs.uri));
    }

    #[gpui::test]
    fn a_url_edited_while_the_host_field_is_empty_still_makes_no_choice_of_the_default(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, ConnectionFormState::new(ConnectionKind::Postgres));
        type_in(cx, &inputs.username, "u");
        type_in(cx, &inputs.host, "db.example.com");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://u@db.example.com?sslmode=require");
        // The Host field emptied: the box stays as it was, still showing the default.
        type_in(cx, &inputs.host, "");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://u@db.example.com?sslmode=require");
        // The host edited in the URL (another remote one): no choice of the mode.
        paste_in(cx, &inputs.uri, "postgresql://u@db2.example.com?sslmode=require");
        assert_eq!(text_of(cx, &inputs.host), "db2.example.com");
        assert_eq!(cx.read(|app| inputs.tls.read(app)).mode, crate::connection_tls::TlsMode::Default);
        // A host that needs no TLS afterwards: nothing is saved as required.
        type_in(cx, &inputs.host, "localhost");
        let mut form = cx.read(|app| inputs.read_form(app, ConnectionFormState::new(ConnectionKind::Postgres)));
        form.name = "n".into();
        assert!(!form.persisted_uri().unwrap().contains("sslmode"), "{}", form.persisted_uri().unwrap());
    }

    #[gpui::test]
    fn the_eye_takes_a_mask_out_of_a_url_that_has_no_at_sign_yet_and_the_exact_mask_is_always_the_mask(cx: &mut TestAppContext) {
        cx.dispatcher.allow_parking();
        let (cx, inputs) = open_form(cx, plain_form(ConnectionKind::Postgres));
        paste_in(cx, &inputs.uri, "postgresql://alice:s3cret@db.example.com/shop");
        // The URL being edited: everything from the `@` on is deleted, the mask stays.
        let url = text_of(cx, &inputs.uri);
        let at = url.find('@').unwrap();
        cx.update(|_, app| inputs.uri.update(app, |state, cx| state.set_selected_range(at..url.len(), cx)));
        cx.simulate_keystrokes("backspace");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.uri), format!("postgresql://alice:{MASK}"));
        // The eye opens: the mask goes, and what is typed next is not read as a password.
        settle_dialog(cx);
        let bounds = cx.debug_bounds("connection-config-url-reveal").unwrap();
        cx.simulate_click(bounds.center(), Default::default());
        settle_dialog(cx);
        assert!(!text_of(cx, &inputs.uri).contains(MASK_CHAR), "{}", text_of(cx, &inputs.uri));
        let end = text_of(cx, &inputs.uri).len();
        put_caret(cx, &inputs.uri, end);
        cx.simulate_input("@db.example.com/shop");
        settle_dialog(cx);
        assert_eq!(text_of(cx, &inputs.password), "s3cret", "the Password field is where the password is");
        assert_no_mask_anywhere(cx, &inputs, "typed after the mask was taken out");
        // With the eye open, the mask exactly is still the mask (a stale one, or pasted).
        paste_in(cx, &inputs.uri, &format!("postgresql://alice:{MASK}@db.example.com/shop2"));
        assert_eq!(text_of(cx, &inputs.password), "s3cret");
        assert_no_mask_anywhere(cx, &inputs, "the exact mask pasted with the eye open");
        assert_eq!(text_of(cx, &inputs.uri), "postgresql://alice:s3cret@db.example.com/shop2");
    }

}
