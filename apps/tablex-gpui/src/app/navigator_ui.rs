use super::object_actions::append_object_items;
use super::sidebar_names::{self, NameStyle};
use super::table_stats::StatsLabel;
use super::*;
use crate::catalog::TableProperties;
use crate::connection_import::ImportSource;
use crate::navigator::NavigatorAction;
use crate::properties_model::PropertiesKey;
use crate::sidebar_preferences::ConnectionSort;
use gpui::Rgba;
use gpui::Stateful;
use gpui_component::tooltip::Tooltip;

/// Passes of the navigator list and rows they built (test builds only; the sidebar benchmark reads them).
#[cfg(test)]
pub(super) static LIST_PASSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(test)]
pub(super) static ROWS_BUILT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    /// How many times the sidebar view was rendered on this thread (tests only).
    static SIDEBAR_RENDERS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Renders of the sidebar view so far on this thread (tests and the sidebar benchmark).
#[cfg(test)]
pub(super) fn sidebar_renders() -> u64 {
    SIDEBAR_RENDERS.with(std::cell::Cell::get)
}

/// The left pane as a cached view of its own, embedded by the shell like a tab's results (`TabResults`):
/// GPUI replays its previous frame unless the entity was notified, so a window draw that is about the editor,
/// the grid, a hover over them or an animation elsewhere does not rebuild the tree rows.
///
/// It owns nothing: `render` calls [`AppRoot::render_navigator`], so every handler still runs against
/// `AppRoot`. What invalidates it:
///
/// * A notification of `AppRoot` ([`AppRoot::on_root_notified`], its own observer) or of the chrome
///   ([`AppRoot::notify_chrome`]) when what the pane draws moved (`sync_sidebar`: not for the fps counter or a
///   change that is not about the pane).
/// * The pane's own entities (a row's hover, the list's scroll, the search field) as GPUI notifies them.
/// * A window refresh (theme, language), which GPUI applies to every cached view.
/// * A change of the pane's bounds (the sidebar's width, the window's height).
/// * [`AppRoot::sync_sidebar`], which every tab notification runs: the state the pane draws is held in `Watched`
///   fields of `AppRoot` (see `sidebar_watch`, which lists all of it) and any `&mut` borrow of one notifies the
///   pane there. So a change to what the tree shows needs no notification of its own to reach the pane, whichever
///   view the code notifies.
/// * The root's render ([`AppRoot::sidebar_behind`]): a change nothing notified about, or one made during the
///   draw itself (GPUI drops a notification sent from inside a draw), is found there and the pane is embedded
///   uncached for that frame, so it renders in that very draw.
pub(in crate::app) struct SidebarView {
    pub(in crate::app) root: gpui::WeakEntity<AppRoot>,
}

impl Render for SidebarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        SIDEBAR_RENDERS.with(|renders| renders.set(renders.get() + 1));
        // The root is not being updated while its children render (its own `render` has returned), so this is
        // not a re-entrant update.
        self.root
            .update(cx, |root, root_cx| root.render_navigator(window, root_cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}

/// Lucide glyphs vendored under `assets/icons` for the sidebar.
/// Implemented against the pinned `gpui-component` icon contract
/// (`IconNamed -> Icon::new -> app AssetSource`) with no new dependency:
/// every path below must stay registered in `assets.rs`.
#[derive(Clone, Copy)]
pub(super) enum SidebarGlyph {
    Database,
    Table,
    View,
    Refresh,
    Locate,
    NewGroup,
    Transfer,
    Filter,
    SortManual,
    SortAsc,
    SortDesc,
    Connected,
    Collapse,
    MoveToGroup,
    Trash,
    SelectAll,
    Upload,
    Download,
    CollapseAll,
    Sliders,
    Copy,
    Edit,
    History,
    Info,
    CopyPlus,
    PencilRuler,
    TableProperties,
}

impl gpui_component::IconNamed for SidebarGlyph {
    fn path(self) -> gpui::SharedString {
        match self {
            Self::Database => "icons/database.svg",
            Self::Table => "icons/table.svg",
            Self::View => "icons/eye.svg",
            Self::Refresh => "icons/refresh-cw.svg",
            Self::Locate => "icons/locate-fixed.svg",
            Self::NewGroup => "icons/folder-plus.svg",
            Self::Transfer => "icons/arrow-down-up.svg",
            Self::Filter => "icons/filter.svg",
            Self::SortManual => "icons/list-ordered.svg",
            Self::SortAsc => "icons/arrow-down-a-z.svg",
            Self::SortDesc => "icons/arrow-up-z-a.svg",
            Self::Connected => "icons/plug.svg",
            Self::MoveToGroup => "icons/folder-input.svg",
            Self::Trash => "icons/trash.svg",
            Self::Copy => "icons/copy.svg",
            Self::Edit => "icons/pencil.svg",
            Self::History => "icons/list-ordered.svg",
            Self::Info => "icons/eye.svg",
            Self::CopyPlus => "icons/copy-plus.svg",
            Self::PencilRuler => "icons/pencil-ruler.svg",
            Self::TableProperties => "icons/table-properties.svg",
            Self::SelectAll => "icons/list-checks.svg",
            Self::Collapse => "icons/chevrons-left.svg",
            Self::Upload => "icons/upload.svg",
            Self::Download => "icons/download.svg",
            // Active-connection filter button shapes as SVG: a green dot
            // while any connection is live, an outlined circle otherwise.
            // The dot fill matches theme::success().
            Self::CollapseAll => "icons/chevrons-down-up.svg",
            Self::Sliders => "icons/sliders-horizontal.svg",
            // Vector `.*` glyph (dot + asterisk paths, no <text>): Button
            // has no text-child API, so 10px mono type is unreachable; the
            // glyph renders at the 12px icon box in currentColor instead.
        }
        .into()
    }
}

/// Wraps a sidebar element with a ui-scenarios prepaint bounds probe so
/// the capture runner can click real measured geometry instead of guessed
/// coordinates. Probes emit only when bounds change (tracked in
/// `ScenarioUiState.sidebar_bounds`); without the feature this is a
/// pass-through with zero cost.
#[cfg(feature = "ui-scenarios")]
fn sidebar_bounds_probe(
    element: impl IntoElement,
    target: &'static str,
    key: String,
    label: impl FnOnce() -> String,
    node: impl FnOnce() -> String,
    root: gpui::WeakEntity<AppRoot>,
) -> Stateful<Div> {
    let id = key.clone();
    let (label, node) = (label(), node());
    div()
        .on_children_prepainted(move |children, window, app| {
            let [bounds] = &children[..] else {
                return;
            };
            let quad = (
                f32::from(bounds.origin.x),
                f32::from(bounds.origin.y),
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
            );
            let _ = root.update(app, |this, _| {
                let cache = &mut this.scenario_ui.sidebar_bounds;
                // Identity rides along: recycled uniform_list slots reuse
                // geometry, so a label change must re-emit even when the
                // quad is unchanged.
                let fingerprint = (quad, label.clone());
                if cache.get(&key).is_some_and(|cached| *cached == fingerprint) {
                    return;
                }
                cache.insert(key.clone(), fingerprint);
                crate::ui_scenario::emit_sidebar_bounds(
                    target, &key, &label, &node, *bounds, window,
                );
            });
        })
        .child(element)
        .id(id)
}

#[cfg(not(feature = "ui-scenarios"))]
fn sidebar_bounds_probe(
    element: impl IntoElement,
    _target: &'static str,
    key: String,
    _label: impl FnOnce() -> String,
    _node: impl FnOnce() -> String,
    _root: gpui::WeakEntity<AppRoot>,
) -> Stateful<Div> {
    div().child(element).id(key)
}

/// Native drag payload for sidebar reorder/reparent.
#[derive(Clone)]
pub(super) struct SidebarDrag {
    pub(super) id: NavigatorNodeId,
    pub(super) ids: Option<Arc<[NavigatorNodeId]>>,
}

/// Native drag payload of object rows (tables, views, columns, schemas, collections): dropped on a
/// query editor they insert their names (see `sidebar_names`). Dropping anywhere else does nothing.
#[derive(Clone)]
pub(super) struct ObjectDrag {
    pub(super) ids: Arc<[NavigatorNodeId]>,
}

struct SidebarDragGhost {
    label: String,
}

impl Render for SidebarDragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(self.label.clone())
    }
}

/// Parses `#RRGGBB` display colors (sidebar preference overrides and stored
/// connection colors) without allocating.
pub(super) fn parse_hex_color(hex: &str) -> Option<Rgba> {
    let hex = hex.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    Some(gpui::rgb(rgb))
}

/// Applies an alpha level over an opaque base color.
pub(super) fn tinted(base: Rgba, alpha: f32) -> Rgba {
    let clamp = alpha.clamp(0.0, 1.0);
    gpui::Rgba {
        r: base.r,
        g: base.g,
        b: base.b,
        a: clamp,
    }
}

/// Owning connection id for a row, so every descendant renders on its
/// connection's tinted subtree background.
pub(super) fn row_connection_id(id: &NavigatorNodeId) -> Option<&str> {
    match id {
        NavigatorNodeId::Group { .. } | NavigatorNodeId::Driver { .. } | NavigatorNodeId::BookmarkSection | NavigatorNodeId::Bookmark { .. } | NavigatorNodeId::ProjectSection { .. } | NavigatorNodeId::ProjectEntry { .. } => None,
        NavigatorNodeId::Connection { connection }
        | NavigatorNodeId::Database { connection, .. }
        | NavigatorNodeId::Schema { connection, .. }
        | NavigatorNodeId::ObjectGroup { connection, .. }
        | NavigatorNodeId::Object { connection, .. }
        | NavigatorNodeId::SchemaObject { connection, .. }
        | NavigatorNodeId::Column { connection, .. }
        | NavigatorNodeId::TableFolder { connection, .. }
        | NavigatorNodeId::TableItem { connection, .. }
        | NavigatorNodeId::Provider { connection, .. } => Some(connection),
    }
}

pub(super) fn connection_brand_asset(
    kind: crate::connections::ConnectionKind,
) -> Option<&'static str> {
    match kind {
        crate::connections::ConnectionKind::Postgres => Some("icons/postgres.svg"),
        crate::connections::ConnectionKind::Sqlite => Some("icons/sqlite.svg"),
        crate::connections::ConnectionKind::Mongodb => Some("icons/mongodb.svg"),
        crate::connections::ConnectionKind::Clickhouse => Some("icons/clickhouse.svg"),
        crate::connections::ConnectionKind::Duckdb => Some("icons/duckdb.svg"),
        crate::connections::ConnectionKind::Redis => Some("icons/redis.svg"),
        // The dolphin alone: the full MySQL logo's wordmark is a smudge at icon size.
        crate::connections::ConnectionKind::Mysql => Some("icons/mysql-mark.svg"),
        crate::connections::ConnectionKind::Mariadb => Some("icons/mariadb.svg"),
        crate::connections::ConnectionKind::Mssql => Some("icons/sql-server.svg"),
        crate::connections::ConnectionKind::Oracle => Some("icons/oracle.svg"),
        crate::connections::ConnectionKind::Db2 => Some("icons/db2.svg"),
        crate::connections::ConnectionKind::Firebird => Some("icons/firebird.svg"),
        crate::connections::ConnectionKind::Trino => Some("icons/trino.svg"),
        crate::connections::ConnectionKind::Cassandra => Some("icons/cassandra.svg"),
        crate::connections::ConnectionKind::Elasticsearch => Some("icons/elasticsearch.svg"),
        crate::connections::ConnectionKind::Kafka => Some("icons/kafka.svg"),
        crate::connections::ConnectionKind::Nats => Some("icons/nats.svg"),
        crate::connections::ConnectionKind::Dynamodb => Some("icons/dynamodb.svg"),
        crate::connections::ConnectionKind::Spanner => Some("icons/cloud-spanner.svg"),
    }
}

/// The icon of a row of a Kafka cluster: the topics hold messages, the consumer groups are people reading them, the brokers are servers.
fn kafka_object_glyph(schema: &str) -> AnyElement {
    let (path, color) = match schema {
        crate::sql_table::KAFKA_GROUPS => (crate::assets::KAFKA_GROUP_ICON, theme::icon_schema()),
        crate::sql_table::KAFKA_BROKERS => (crate::assets::KAFKA_BROKER_ICON, theme::icon_bucket()),
        _ => (crate::assets::KAFKA_TOPIC_ICON, theme::icon_table()),
    };
    Icon::empty().path(path).size(px(theme::SIDEBAR_ICON_SIZE)).text_color(color).into_any_element()
}

/// (glyph element, icon color): per-kind row icon mapping.
/// Database yellow, schema sky, tables/collections green, views purple,
/// GridFS buckets cyan; groups stay amber folders.
fn row_glyph(
    row: &NavigatorRow,
    provider_kind: Option<&str>,
    provider_icon: Option<&str>,
    object_kind: Option<KindOfObject>,
) -> AnyElement {
    let icon = |glyph: SidebarGlyph, color: Rgba| {
        Icon::new(glyph)
            .size(px(theme::SIDEBAR_ICON_SIZE))
            .text_color(color)
            .into_any_element()
    };
    let component = |name: IconName, color: Rgba| {
        Icon::new(name)
            .size(px(theme::SIDEBAR_ICON_SIZE))
            .text_color(color)
            .into_any_element()
    };
    match &row.id {
        // Connections render brand art at the call site; this arm only
        // satisfies exhaustiveness for direct callers.
        NavigatorNodeId::Connection { .. } => component(IconName::Building2, theme::text_muted()),
        NavigatorNodeId::Group { .. }
        | NavigatorNodeId::Driver { .. }
        | NavigatorNodeId::ProjectSection { .. }
        | NavigatorNodeId::ProjectEntry { dir: true, .. } => {
            let name = if row.expanded {
                IconName::FolderOpen
            } else {
                IconName::FolderClosed
            };
            component(name, theme::icon_folder())
        }
        NavigatorNodeId::ProjectEntry { dir: false, .. } => component(IconName::File, theme::text_muted()),
        NavigatorNodeId::BookmarkSection | NavigatorNodeId::Bookmark { .. } => Icon::empty()
            .path("icons/bookmark.svg")
            .size(px(theme::SIDEBAR_ICON_SIZE))
            .text_color(theme::icon_folder())
            .into_any_element(),
        NavigatorNodeId::Database { .. } => icon(SidebarGlyph::Database, theme::icon_database()),
        NavigatorNodeId::Schema { .. } => component(IconName::FolderOpen, theme::icon_schema()),
        NavigatorNodeId::ObjectGroup { group, .. } | NavigatorNodeId::SchemaObject { group, .. } => {
            match group {
                ObjectGroup::Tables | ObjectGroup::SystemTables => icon(SidebarGlyph::Table, theme::icon_table()),
                ObjectGroup::Views | ObjectGroup::MaterializedViews => {
                    icon(SidebarGlyph::View, theme::icon_view())
                }
                other => {
                    let (path, color) = match other {
                        ObjectGroup::Functions => ("icons/braces.svg", theme::icon_schema()),
                        ObjectGroup::Procedures => ("icons/square-terminal.svg", theme::icon_schema()),
                        ObjectGroup::Sequences => ("icons/hash.svg", theme::icon_bucket()),
                        ObjectGroup::Triggers => ("icons/crosshair.svg", theme::icon_folder()),
                        ObjectGroup::Types | ObjectGroup::Domains => ("icons/type.svg", theme::icon_collection()),
                        ObjectGroup::Packages => ("icons/plug.svg", theme::icon_bucket()),
                        ObjectGroup::Exceptions => ("icons/crosshair.svg", theme::icon_folder()),
                        ObjectGroup::Extensions => ("icons/plug.svg", theme::icon_bucket()),
                        _ => ("icons/calendar-clock.svg", theme::icon_bucket()),
                    };
                    Icon::empty()
                        .path(path)
                        .size(px(theme::SIDEBAR_ICON_SIZE))
                        .text_color(color)
                        .into_any_element()
                }
            }
        }
        NavigatorNodeId::Object { .. } => match object_kind {
            Some(kind) if kind.is_view() => icon(SidebarGlyph::View, theme::icon_view()),
            Some(KindOfObject::Sequence) => Icon::empty()
                .path("icons/hash.svg")
                .size(px(theme::SIDEBAR_ICON_SIZE))
                .text_color(theme::icon_bucket())
                .into_any_element(),
            _ => icon(SidebarGlyph::Table, theme::icon_table()),
        },
        NavigatorNodeId::Column { .. } => component(IconName::Frame, theme::text_muted()),
        NavigatorNodeId::TableFolder { folder, .. } | NavigatorNodeId::TableItem { folder, .. } => {
            let color = if matches!(row.id, NavigatorNodeId::TableFolder { .. }) {
                theme::icon_folder()
            } else {
                theme::text_muted()
            };
            Icon::empty()
                .path(table_folder_icon(*folder))
                .size(px(theme::SIDEBAR_ICON_SIZE))
                .text_color(color)
                .into_any_element()
        }
        NavigatorNodeId::Provider { .. } => match provider_kind {
            Some("database") => icon(SidebarGlyph::Database, theme::icon_database()),
            Some("collection") => icon(SidebarGlyph::Table, theme::icon_collection()),
            Some(aggregate::saved::GROUP_KIND) => {
                component(IconName::FolderClosed, theme::icon_folder())
            }
            Some(aggregate::saved::ITEM_KIND) => Icon::empty()
                .path("icons/list-ordered.svg")
                .size(px(theme::SIDEBAR_ICON_SIZE))
                .text_color(theme::icon_schema())
                .into_any_element(),
            // A collection's Indexes folder and its rows wear the icon of a table's Indexes folder.
            Some(mongo_index_tree::FOLDER_KIND) | Some(mongo_index_tree::ITEM_KIND) => Icon::empty()
                .path(table_folder_icon(crate::navigator::TableFolder::Indexes))
                .size(px(theme::SIDEBAR_ICON_SIZE))
                .text_color(if provider_kind == Some(mongo_index_tree::FOLDER_KIND) { theme::icon_folder() } else { theme::text_muted() })
                .into_any_element(),
            Some("bucket") | Some("gridfs") => icon(SidebarGlyph::Table, theme::icon_bucket()),
            // NATS: a group is a folder; a stream, a Key-Value bucket, an Object store and the server each have their own icon.
            Some("nats_group") => {
                let name = if row.expanded { IconName::FolderOpen } else { IconName::FolderClosed };
                component(name, theme::icon_folder())
            }
            Some(kind @ ("nats_stream" | "nats_kv" | "nats_objects" | "nats_server")) => {
                let (path, color) = match kind {
                    "nats_stream" => ("icons/rows-3.svg", theme::icon_collection()),
                    "nats_kv" => ("icons/key-round.svg", theme::icon_bucket()),
                    "nats_objects" => ("icons/file.svg", theme::icon_bucket()),
                    _ => ("icons/network.svg", theme::icon_database()),
                };
                Icon::empty().path(path).size(px(theme::SIDEBAR_ICON_SIZE)).text_color(color).into_any_element()
            }
            // Redis: a key wears the color of its type, a namespace is a folder.
            Some(crate::navigator::redis_tree::KEY) => Icon::empty()
                .path("icons/key-round.svg")
                .size(px(theme::SIDEBAR_ICON_SIZE))
                .text_color(super::redis::type_color(
                    provider_icon.and_then(crate::redis::KeyType::parse),
                ))
                .into_any_element(),
            Some(crate::navigator::redis_tree::NAMESPACE) => {
                let name = if row.expanded { IconName::FolderOpen } else { IconName::FolderClosed };
                component(name, theme::icon_folder())
            }
            _ => component(IconName::File, theme::text_muted()),
        },
    }
}

/// Flex shrink of a table item's detail: far above the name's 1, so the detail narrows first.
const DETAIL_SHRINK: f32 = 1000.0;

/// What `load` answers, or `None` when `timer` ends first (the load is dropped then, whatever it waits for).
pub(super) async fn before<T>(timer: impl std::future::Future<Output = ()>, load: impl std::future::Future<Output = T>) -> Option<T> {
    smol::future::or(async { Some(load.await) }, async {
        timer.await;
        None
    })
    .await
}

/// How long a table's column load may take before the tab gives up on it (the filter builder and editing stop waiting).
const STRUCTURE_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

fn table_folder_icon(folder: crate::navigator::TableFolder) -> &'static str {
    use crate::navigator::TableFolder;
    match folder {
        TableFolder::Columns => "icons/columns-3.svg",
        TableFolder::Indexes => "icons/list-ordered.svg",
        TableFolder::Constraints => "icons/key-round.svg",
        TableFolder::ForeignKeys => "icons/link.svg",
        TableFolder::Triggers => "icons/zap.svg",
        TableFolder::Partitions => "icons/rows-3.svg",
    }
}

/// The text of a sidebar row: a table folder's title in the interface language, the model's label otherwise.
pub(super) fn row_label(row: &NavigatorRow) -> String {
    use crate::navigator::TableFolder;
    match &row.id {
        NavigatorNodeId::TableFolder { folder, .. } => match folder {
            TableFolder::Columns => t!("sidebar.folder_columns"),
            TableFolder::Indexes => t!("sidebar.folder_indexes"),
            TableFolder::Constraints => t!("sidebar.folder_constraints"),
            TableFolder::ForeignKeys => t!("sidebar.folder_foreign_keys"),
            TableFolder::Triggers => t!("sidebar.folder_triggers"),
            TableFolder::Partitions => t!("sidebar.folder_partitions"),
        }
        .into_owned(),
        NavigatorNodeId::BookmarkSection => t!("sidebar.bookmarks").into_owned(),
        NavigatorNodeId::ObjectGroup { group, .. } => {
            use crate::navigator::ObjectGroup;
            match group {
                ObjectGroup::Tables => t!("sidebar.group_tables"),
                ObjectGroup::Views => t!("sidebar.group_views"),
                ObjectGroup::MaterializedViews => t!("sidebar.group_materialized_views"),
                ObjectGroup::Functions => t!("sidebar.group_functions"),
                ObjectGroup::Procedures => t!("sidebar.group_procedures"),
                ObjectGroup::Sequences => t!("sidebar.group_sequences"),
                ObjectGroup::Triggers => t!("sidebar.group_triggers"),
                ObjectGroup::Types => t!("sidebar.group_types"),
                ObjectGroup::Events => t!("sidebar.group_events"),
                ObjectGroup::Extensions => t!("sidebar.group_extensions"),
                ObjectGroup::SystemTables => t!("sidebar.group_system_tables"),
                ObjectGroup::Packages => t!("sidebar.group_packages"),
                ObjectGroup::Domains => t!("sidebar.group_domains"),
                ObjectGroup::Exceptions => t!("sidebar.group_exceptions"),
            }
            .into_owned()
        }
        _ => row.label.clone(),
    }
}

/// Maps a GPUI `LoadRequest::Provider` into the driver ABI's
/// `NavigatorRequest` JSON shape.
pub(super) fn navigator_request_from_load(request: &LoadRequest) -> engine_driver_api::NavigatorRequest {
    match request {
        LoadRequest::Provider {
            connection: _,
            parent,
            node: _,
            payload,
            cursor,
            limit,
        } => engine_driver_api::NavigatorRequest {
            parent: parent.clone(),
            database: payload
                .as_ref()
                .and_then(|p| p.get("database"))
                .and_then(|v| v.as_str())
                .map(String::from),
            payload: payload.clone(),
            cursor: cursor.clone(),
            limit: *limit,
        },
        _ => engine_driver_api::NavigatorRequest {
            parent: None,
            database: None,
            payload: None,
            cursor: None,
            limit: 0,
        },
    }
}

/// One navigator call on a driver session. It takes no session lock (a server that
/// does not answer must not queue page adoption, release or disconnect behind it);
/// run this on a blocking thread, never the UI thread.
pub(super) fn list_driver_nav_nodes(
    session: &engine_driver_host::SharedDriverSession,
    request: &engine_driver_api::NavigatorRequest,
) -> Result<engine_driver_api::NavigatorPage, DriverQueryError> {
    let json = serde_json::to_string(request).map_err(|error| {
        engine_driver_host::LoaderError::MalformedResponse(format!(
            "invalid navigator request: {error}"
        ))
    })?;
    Ok(session.list_nav_nodes(&json)?)
}

/// What the folders of one table (Indexes, Constraints, Foreign Keys, Triggers) share: the table's
/// `describe_object` answer, asked when the first of its folders opens and cached until the table
/// (or something above it) is refreshed or its structure changes (`forget`). A second folder
/// opened while the request is in flight waits for it; nothing is asked before a folder opens.
/// Only what the folders list is kept (no columns, references or DDL).
#[derive(Default)]
pub(super) struct FolderDescribes {
    tables: HashMap<PropertiesKey, FolderDescribe>,
    /// `describe_object` requests made for folders (tests count them).
    #[cfg(test)]
    pub(super) fetches: usize,
}

enum FolderDescribe {
    /// In flight: the folder loads waiting for it. `stale`: invalidated meanwhile, so the answer
    /// is delivered to them but not cached.
    Loading { stale: bool, waiters: Vec<(LoadRequest, u64)> },
    Ready(std::rc::Rc<TableProperties>),
}

/// What opening a folder has to do.
pub(super) enum FolderJoin {
    Ready(std::rc::Rc<TableProperties>),
    /// Another folder of the table already asked.
    Waiting,
    Fetch,
}

impl FolderDescribes {
    pub(super) fn join(&mut self, key: &PropertiesKey, request: LoadRequest, generation: u64) -> FolderJoin {
        match self.tables.get_mut(key) {
            Some(FolderDescribe::Ready(properties)) => return FolderJoin::Ready(properties.clone()),
            Some(FolderDescribe::Loading { waiters, .. }) => {
                waiters.push((request, generation));
                return FolderJoin::Waiting;
            }
            None => {}
        }
        // A reconnect (new session) leaves the old session's answers behind: drop them.
        self.tables.retain(|other, entry| {
            other.connection != key.connection || other.session == key.session || matches!(entry, FolderDescribe::Loading { .. })
        });
        self.tables.insert(key.clone(), FolderDescribe::Loading { stale: false, waiters: vec![(request, generation)] });
        #[cfg(test)]
        {
            self.fetches += 1;
        }
        FolderJoin::Fetch
    }

    /// The answer arrived: caches it (unless invalidated meanwhile) and returns the waiting loads.
    pub(super) fn finish(&mut self, key: &PropertiesKey, properties: Option<std::rc::Rc<TableProperties>>) -> Vec<(LoadRequest, u64)> {
        let Some(FolderDescribe::Loading { stale, waiters }) = self.tables.remove(key) else {
            return Vec::new();
        };
        if let (false, Some(properties)) = (stale, properties) {
            self.tables.insert(key.clone(), FolderDescribe::Ready(properties));
        }
        waiters
    }

    /// Drops what is cached for the tables `covered` selects; a request in flight still answers
    /// its waiters but is not cached.
    pub(super) fn forget(&mut self, covered: impl Fn(&PropertiesKey) -> bool) {
        self.tables.retain(|key, entry| {
            if !covered(key) {
                return true;
            }
            match entry {
                FolderDescribe::Ready(_) => false,
                FolderDescribe::Loading { stale, .. } => {
                    *stale = true;
                    true
                }
            }
        });
    }
}

#[derive(Default)]
pub(super) struct NavigatorUiState {
    pub(super) pending_loads: HashMap<String, Vec<(LoadRequest, u64)>>,
    /// One timer per node whose load is out, with the generation it belongs to: when it runs out the node fails with a Retry (see
    /// `watch_load`). The load itself cannot be cancelled (the driver's navigator call has no operation id): a refresh or a retry starts
    /// a new generation and what the old one answers is dropped.
    pub(super) load_watchdogs: HashMap<NavigatorNodeId, (u64, Task<()>)>,
    /// Connections whose "Create Database" waits for the connect it started: the dialog opens when
    /// they are connected, and the wish is dropped when the connect fails or is cancelled.
    pub(super) create_database_after_connect: HashSet<String>,
    /// Connections a user action is connecting: they open their first level when they are up
    /// ("Expand on connect").
    pub(super) expand_after_connect: HashSet<String>,
    /// Bumped whenever visible navigator rows change; captured by load tasks.
    pub(super) generation: u64,
    /// Row currently hovered by a native sidebar drag for drop highlighting.
    pub(super) drop_target: Option<NavigatorNodeId>,
    /// The row whose failure popover is open (at most one).
    pub(super) problem_open: Option<NavigatorNodeId>,
    /// The tables Copy remembered for Paste (see `tree_clipboard`).
    pub(super) clipboard: Option<super::tree_clipboard::TreeClip>,
    /// The Reconnect All that is waiting for its connections to come back (see `navigator_tools`).
    pub(super) reconnect_all: Option<super::navigator_tools::ReconnectAll>,
}

impl AppRoot {
    /// The sidebar's connection-state dot color (also used by tab group chips).
    pub(super) fn connection_status_color(&self, connection: &str) -> Rgba {
        match self.sessions.status(connection) {
            ConnectionStatus::Disconnected => theme::text_faint(),
            ConnectionStatus::Connecting => theme::warning(),
            ConnectionStatus::Connected => theme::success(),
            ConnectionStatus::Failed(_) => theme::danger(),
        }
    }

    /// The drag is over `row` (`inside`: the pointer is within the row's bounds). GPUI sends a drag's move to every row
    /// that listens, wherever the pointer is, so only the row under it becomes the drop target, and the pane is
    /// notified when that changes, not on every mouse move.
    pub(super) fn drag_over_row(&mut self, row: &NavigatorNodeId, inside: bool, cx: &mut Context<Self>) {
        if inside && self.navigator_ui.drop_target.as_ref() != Some(row) {
            self.navigator_ui.drop_target = Some(row.clone());
            self.notify_chrome(cx);
        }
    }

    /// Plain single left click on a row:
    /// connection rows select and toggle expansion (connecting first when
    /// needed); table/view rows only select (their chevron still expands);
    /// everything else keeps `handle_navigator_click`. Modifier clicks and
    /// double clicks are routed elsewhere, so a double click never toggles a
    /// second time.
    pub(super) fn handle_navigator_row_click(&mut self, row: &NavigatorRow, cx: &mut Context<Self>) {
        match &row.id {
            NavigatorNodeId::Connection { .. } if !row.disabled => {
                self.navigator_ui.drop_target = None;
                if !self.navigator.select_visible(&row.id, false, false) {
                    return;
                }
                // With another double-click action a single click only selects (the arrow expands).
                if self.settings.navigation.connection_double_click
                    == crate::settings::ConnectionDoubleClick::Expand
                {
                    self.handle_navigator_disclosure(row, cx);
                }
                self.notify_chrome(cx);
            }
            NavigatorNodeId::Object { .. } | NavigatorNodeId::SchemaObject { .. } => {
                self.navigator_ui.drop_target = None;
                self.navigator.select_visible(&row.id, false, false);
                // "Single click opens" (Settings › Navigation).
                if self.settings.navigation.single_click_opens {
                    self.handle_navigator_open(row, cx);
                }
                self.notify_chrome(cx);
            }
            // A bookmark is selected by a click and opened by a double-click or Enter (or by a click, as an object is).
            NavigatorNodeId::Bookmark { .. } => {
                self.navigator_ui.drop_target = None;
                self.navigator.select_visible(&row.id, false, false);
                if self.settings.navigation.single_click_opens {
                    self.handle_navigator_open(row, cx);
                }
                self.notify_chrome(cx);
            }
            _ => self.handle_navigator_click(row, cx),
        }
    }

    /// Handles a click on a navigator row: selection always, expansion for
    /// branches. Expanding dispatches the lazy load (connecting first when
    /// the connection has no live driver session yet).
    pub(super) fn handle_navigator_click(&mut self, row: &NavigatorRow, cx: &mut Context<Self>) {
        // The connection that was selected before this click: a query of a project opens on it when it names none.
        let previous_connection = self.navigator.selected().and_then(row_connection_id).map(str::to_owned);
        self.navigator_ui.drop_target = None;
        if !self.navigator.select_visible(&row.id, false, false) {
            return;
        }

        if row.disabled {
            self.notify_chrome(cx);
            return;
        }

        // The Bookmarks section opens and closes; a bookmark opens its object (Enter, and a click that opens).
        match &row.id {
            NavigatorNodeId::BookmarkSection => {
                self.handle_navigator_disclosure(row, cx);
                self.notify_chrome(cx);
                return;
            }
            NavigatorNodeId::Bookmark { id } => {
                let id = id.clone();
                self.activate_bookmark(&id, cx);
                self.notify_chrome(cx);
                return;
            }
            // A project's header and folders open and close; a query file opens in a tab bound to it.
            NavigatorNodeId::ProjectSection { .. } | NavigatorNodeId::ProjectEntry { dir: true, .. } => {
                self.handle_navigator_disclosure(row, cx);
                self.notify_chrome(cx);
                return;
            }
            NavigatorNodeId::ProjectEntry { project, path, dir: false } => {
                let (project, path) = (project.clone(), path.clone());
                self.open_project_query(&project, &path, previous_connection, cx);
                self.notify_chrome(cx);
                return;
            }
            _ => {}
        }

        if let Some(parent) = self.navigator.load_more_parent(&row.id) {
            if let Some(request) = self.navigator.load_more(&parent) {
                self.ensure_connected_then_load(request, cx);
            }
            self.navigator_ui.generation = self.navigator.generation();
            self.notify_chrome(cx);
            return;
        }

        if let NavigatorNodeId::Connection { connection } = &row.id {
            self.open_connection_target(connection, cx);
        } else if row.expandable && !self.is_mongo_collection_row(&row.id) {
            // A collection opens on a click (its arrow lists its indexes and saved pipelines).
            self.handle_navigator_disclosure(row, cx);
        } else if self.open_redis_key_node(&row.id, cx) {
            // A Redis key opens its value tab.
        } else if self.open_nats_node(&row.id, cx) {
            // A NATS stream, bucket, store or the server opens its tab.
        } else if let NavigatorNodeId::Provider { connection, .. } = &row.id {
            let can_open = self
                .navigator
                .actions(&row.id)
                .iter()
                .any(|action| action == "open");
            if can_open {
                if let Some(provider) = self.navigator.provider_node(&row.id).cloned() {
                    if provider.kind == aggregate::saved::ITEM_KIND {
                        if let Some(id) = provider
                            .payload
                            .get("aggregate_id")
                            .and_then(serde_json::Value::as_str)
                        {
                            self.open_saved_aggregate(connection, id, cx);
                        }
                    } else if provider.kind == "bucket" {
                        // A GridFS bucket opens its file browser (the window is not at hand in a click: the open follows).
                        if let Some(target) = self.gridfs_bucket_target(&row.id) {
                            self.open_gridfs_deferred(target, super::gridfs::Start::Browse, cx);
                        }
                    } else if provider.kind == "collection" {
                        let database = provider
                            .payload
                            .get("database")
                            .and_then(serde_json::Value::as_str);
                        let collection = provider
                            .payload
                            .get("collection")
                            .and_then(serde_json::Value::as_str);
                        if let (Some(database), Some(collection)) = (database, collection) {
                            self.open_collection_target(connection, database, collection, cx);
                        }
                    }
                }
            }
        }
        self.notify_chrome(cx);
    }

    pub(super) fn handle_navigator_disclosure(
        &mut self,
        row: &NavigatorRow,
        cx: &mut Context<Self>,
    ) {
        if row.disabled || !row.expandable {
            return;
        }
        if self.navigator.action_target(&row.id).is_none() {
            return;
        }
        // A database the user may not connect to opens nothing: the panel says why.
        if self.navigator.database_denied(&row.id) {
            self.show_no_connect(&row.id, cx);
            return;
        }
        let outcome = self.navigator.toggle_expansion(&row.id);
        self.navigator_ui.generation = self.navigator.generation();
        if let Some(request) = outcome.request {
            self.ensure_connected_then_load(request, cx);
        }
    }

    /// Double-click on an object opens (or reuses) its table-data tab.
    pub(super) fn handle_navigator_open(&mut self, row: &NavigatorRow, cx: &mut Context<Self>) {
        if !self.navigator.select_visible(&row.id, false, false) {
            return;
        }
        if let NavigatorNodeId::Object {
            connection,
            database,
            schema,
            object,
        } = &row.id
        {
            self.open_sql_object_tab(&row.label, connection, database, schema, object, cx);
            // What the object opens as is a setting: its data (the default),
            // the columns view, or the ER diagram of the table.
            if let Some(tab_id) = self.workspace.active_tab().map(|tab| tab.id) {
                match self.settings.navigation.table_double_click {
                    crate::settings::TableOpenAction::Data => {}
                    crate::settings::TableOpenAction::Properties => {
                        self.show_columns_presentation(tab_id, cx);
                    }
                    crate::settings::TableOpenAction::Diagram => {
                        self.show_diagram_presentation(tab_id, cx);
                    }
                }
            }
        } else if matches!(row.id, NavigatorNodeId::TableItem { folder: crate::navigator::TableFolder::Partitions, .. }) {
            // A partition opens as the table it is (PostgreSQL) or as a query limited to it (MySQL, MariaDB).
            self.open_partition(&row.id, cx);
        } else if let NavigatorNodeId::TableItem { connection, database, schema, object, folder, .. } = &row.id {
            self.open_table_item(connection, database, schema, object, *folder, cx);
        } else if matches!(row.id, NavigatorNodeId::SchemaObject { .. }) {
            // A function, trigger, sequence, ... has no data: its source opens.
            self.open_schema_object_source(&row.id, &row.label, cx);
        } else if let NavigatorNodeId::Bookmark { id } = &row.id {
            let id = id.clone();
            self.activate_bookmark(&id, cx);
        } else if matches!(row.id, NavigatorNodeId::Provider { .. }) {
            self.open_redis_key_node(&row.id, cx);
        }
    }

    /// An index, constraint, foreign key or trigger row opens its table's Properties at the
    /// sub-tab that lists it.
    fn open_table_item(
        &mut self,
        connection: &str,
        database: &str,
        schema: &str,
        object: &str,
        folder: crate::navigator::TableFolder,
        cx: &mut Context<Self>,
    ) {
        use crate::columns_panel::PropertiesTab;
        use crate::navigator::TableFolder;
        self.open_sql_object_tab(object, connection, database, schema, object, cx);
        let Some(tab_id) = self.workspace.active_tab().map(|tab| tab.id) else {
            return;
        };
        self.show_columns_presentation(tab_id, cx);
        let tab = match folder {
            TableFolder::Columns => PropertiesTab::Columns,
            TableFolder::Indexes => PropertiesTab::Indexes,
            TableFolder::Constraints => PropertiesTab::Keys,
            TableFolder::ForeignKeys => PropertiesTab::ForeignKeys,
            TableFolder::Triggers => PropertiesTab::Triggers,
            TableFolder::Partitions => PropertiesTab::Partitions,
        };
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.columns_panel.show_tab_when_listed(tab);
        }
        self.notify_tab(tab_id, cx);
    }

    /// Opens (or reuses) the table-data tab of a loaded SQL table / view.
    /// Shared by the sidebar double-click and the command palette.
    pub(super) fn open_sql_object_tab(
        &mut self,
        label: &str,
        connection: &str,
        database: &str,
        schema: &str,
        object: &str,
        cx: &mut Context<Self>,
    ) {
        let id = NavigatorNodeId::Object {
            connection: connection.to_string(),
            database: database.to_string(),
            schema: schema.to_string(),
            object: object.to_string(),
        };
        if self.navigator.preview_sql(&id).is_none() {
            return;
        }
        self.open_sql_table_data_tab(label, connection, database, schema, object, cx);
    }

    /// Opens (or reuses) the table-data tab of a table the navigator need not list as a row of its own (a PostgreSQL partition).
    pub(super) fn open_sql_table_data_tab(
        &mut self,
        label: &str,
        connection: &str,
        database: &str,
        schema: &str,
        object: &str,
        cx: &mut Context<Self>,
    ) {
        // Table/view data opens as a table-data tab (WHERE / ORDER BY
        // bar, no SQL editor); New Query keeps the editor.
        let (_, created) = self.open_sql_table_tab(label, connection, database, schema, object);
        if self.sessions.is_connected(connection) {
            let tab_id = self
                .workspace
                .active_tab()
                .map(|tab| tab.id)
                .unwrap_or_default();
            if tab_id != 0 {
                self.load_table_structure(
                    tab_id,
                    connection,
                    database.to_string(),
                    schema.to_string(),
                    object.to_string(),
                    cx,
                );
            }
        }
        if created {
            self.run_active_tab_query(cx);
        }
        self.notify_chrome(cx);
    }

    /// Opens (or reuses) the Mongo collection tab and runs it when new.
    pub(super) fn open_collection_target(
        &mut self,
        connection: &str,
        database: &str,
        collection: &str,
        cx: &mut Context<Self>,
    ) {
        let (_, created) = self
            .workspace
            .open_or_activate_collection_tab(connection, database, collection);
        if created {
            self.run_active_tab_query(cx);
        }
        self.notify_chrome(cx);
    }

    /// Sidebar click on a connection row: opens its tab and connects.
    pub(super) fn open_connection_target(&mut self, connection: &str, cx: &mut Context<Self>) {
        let Some(saved) = self
            .saved_connections
            .iter()
            .find(|conn| conn.matches_id(connection))
            .cloned()
        else {
            self.notify_chrome(cx);
            return;
        };
        self.workspace
            .open_or_activate_connection_tab(connection.to_string(), saved.name);
        if !self.sessions.is_connected(connection) {
            self.ensure_connected(connection.to_string(), None, cx);
            self.note_connect_by_hand(connection);
        }
        self.notify_chrome(cx);
    }

    /// Loads the catalog columns of the table behind `tab_id` (types, keys,
    /// defaults: what editing and the Columns presentation read) through the
    /// route that serves `connection`.
    pub(super) fn load_table_structure(
        &mut self,
        tab_id: u64,
        connection: &str,
        database: String,
        schema: String,
        object: String,
        cx: &mut Context<Self>,
    ) {
        if self.scenario_ui.service.is_some() {
            return;
        }
        let supports_schemas = self.sql_supports_schemas(connection);
        let connection = connection.to_string();
        let Some(session) = self.driver_runtime.sessions.get(&connection).cloned() else {
            return;
        };
        let search = self
            .saved_connections
            .iter()
            .any(|saved| saved.matches_id(&connection) && saved.kind == crate::connections::ConnectionKind::Elasticsearch);
        let load = LoadRequest::Columns {
            connection: connection.clone(),
            database,
            schema,
            object,
        };
        let Some(request) = navigator::sql_driver::catalog_request(&load, supports_schemas, None)
        else {
            return;
        };
        let Some(runtime) = self.workspace.runtime_mut(tab_id) else {
            return;
        };
        runtime.structure_loading = true;
        let task = cx.spawn(async move |this, cx| {
            let load = cx.background_executor().spawn(async move {
                smol::unblock(move || {
                    navigator::sql_driver::collect_pages(request, false, |request| {
                        list_driver_nav_nodes(&session, request)
                    })
                })
                .await
            });
            // A describe that hangs must not leave the tab "loading" for good: it ends with a message, and a
            // refresh (or the next result) reads the columns again.
            let timer = cx.background_executor().timer(STRUCTURE_LOAD_TIMEOUT);
            let result = before(timer, load).await.map_or_else(
                || Err(t!("grid.structure_load_timed_out", seconds = STRUCTURE_LOAD_TIMEOUT.as_secs()).into_owned()),
                |nodes| {
                    nodes
                        .map(|nodes| navigator::sql_driver::catalog_columns(&nodes))
                        .map_err(|error| error.to_string())
                },
            );
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = &result {
                    this.report_error(Area::Navigator, Some(&connection), error);
                    this.note_navigator_connection_lost(&connection, error);
                }
                // A table without a real key is edited by the virtual one the user declared, when there is one.
                let result = result.map(|mut columns| {
                    // A document is addressed by its `_id`, which is no field of the mapping and no column of a SQL reply, but the
                    // first column of the search request a table tab runs.
                    if search {
                        columns.insert(0, crate::sql_table::search_id_column());
                    }
                    let virtual_key = this.apply_virtual_row_key(tab_id, &mut columns);
                    (columns, virtual_key)
                });
                if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                    runtime.structure_loading = false;
                    match result {
                        Ok((columns, virtual_key)) => {
                            runtime.set_structure_columns(columns);
                            runtime.structure_virtual_key = virtual_key;
                            runtime.structure_error = None;
                        }
                        Err(error) => {
                            runtime.set_structure_columns(Vec::new());
                            runtime.structure_error = Some(error);
                        }
                    }
                }
                // The "still loading" notice is answered by the load itself.
                if let Some(view) = this.tab_views.get_mut(&tab_id) {
                    if view.detail_ui.error.as_deref()
                        == Some(SqlEditError::StructureLoading.to_string().as_str())
                    {
                        view.detail_ui.error = None;
                    }
                }
                this.notify_tab(tab_id, cx);
            });
        });
        task.detach();
    }

    /// Loads the structure of a table-data tab that has none: a tab restored
    /// from the saved session never went through the sidebar, and a failed
    /// load leaves nothing behind. Editing needs the table's keys and types.
    /// A no-op while a load is in flight or when the connection is not open.
    pub(super) fn ensure_table_structure(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        // Only behind rows on screen: a failed or running query shows none.
        if self
            .workspace
            .runtime(tab_id)
            .is_none_or(|runtime| !matches!(runtime.query.status(), crate::query::QueryStatus::Ready { .. }))
        {
            return;
        }
        self.start_table_structure(tab_id, cx);
    }

    /// `ensure_table_structure` without waiting for rows: a table's first run starts the load beside it, so the
    /// filter builder has the table's columns while the first query still runs.
    pub(super) fn start_table_structure(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        if !tab.query_mode.is_table_data() || tab.connection_id.is_empty() {
            return;
        }
        if self
            .workspace
            .runtime(tab_id)
            .is_none_or(|runtime| runtime.structure_loading || !runtime.structure_columns.is_empty())
        {
            return;
        }
        self.reload_table_structure(tab_id, cx);
    }

    /// Reads the columns of a table-data tab again: a driver that was updated or a table that was
    /// altered says something else than what the tab loaded. Asked for by a refresh and by a
    /// reconnect, never by a render. A no-op while a load is in flight.
    pub(super) fn reload_table_structure(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        if !tab.query_mode.is_table_data()
            || tab.connection_id.is_empty()
            || self.workspace.runtime(tab_id).is_none_or(|runtime| runtime.structure_loading)
        {
            return;
        }
        let (connection, database, schema, object) = (
            tab.connection_id.clone(),
            tab.database.clone(),
            tab.schema.clone().unwrap_or_default(),
            tab.collection.clone(),
        );
        self.load_table_structure(tab_id, &connection, database, schema, object, cx);
    }

    /// Ensures the connection behind `request` has a live driver session,
    /// then dispatches the catalog load. The load captures the navigator
    /// generation so a reset tree rejects stale results.
    pub(super) fn ensure_connected_then_load(
        &mut self,
        request: LoadRequest,
        cx: &mut Context<Self>,
    ) {
        let connection = request.connection_id();
        self.ensure_connected(connection, Some(request), cx);
    }

    pub(super) fn drop_sidebar_drag(
        &mut self,
        drag: &SidebarDrag,
        target: &NavigatorNodeId,
        cx: &mut Context<Self>,
    ) {
        self.navigator_ui.drop_target = None;
        if let Err(error) = self.move_sidebar_drag_roots(&drag.id, drag.ids.as_deref(), target, cx)
        {
            self.report_error(Area::Navigator, None, &error);
            self.sidebar.notice = Some(error);
        }
        self.notify_chrome(cx);
    }

    /// Parent group and mixed sibling position for a drop onto a connection
    /// row: insert before the target among its group's groups+connections.
    #[cfg(test)]
    pub(super) fn sidebar_drop_sibling(
        &self,
        target_connection: &str,
        dragged: &NavigatorNodeId,
    ) -> (Option<String>, usize) {
        let preferences = self.navigator.preferences();
        let group = preferences
            .connections
            .iter()
            .find(|item| item.id == target_connection)
            .and_then(|item| item.group.clone());
        let placements: HashMap<_, _> = preferences
            .connections
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect();
        let mut siblings: Vec<(usize, NavigatorNodeId)> = preferences
            .groups
            .iter()
            .filter(|item| item.parent == group)
            .map(|item| {
                (
                    item.order,
                    NavigatorNodeId::Group {
                        id: item.id.clone(),
                    },
                )
            })
            .chain(self.navigator.connections().iter().filter_map(|saved| {
                let id = saved.id.to_string();
                let placement = placements.get(id.as_str());
                (placement.and_then(|item| item.group.as_deref()) == group.as_deref()).then(|| {
                    (
                        placement.map(|item| item.order).unwrap_or(usize::MAX),
                        NavigatorNodeId::Connection { connection: id },
                    )
                })
            }))
            .collect();
        siblings.sort_by_key(|(order, _)| *order);
        let target = NavigatorNodeId::Connection {
            connection: target_connection.into(),
        };
        let old_position = siblings.iter().position(|(_, id)| id == dragged);
        siblings.retain(|(_, id)| id != dragged);
        let position = if dragged == &target {
            old_position.unwrap_or(siblings.len())
        } else {
            siblings
                .iter()
                .position(|(_, id)| id == &target)
                .unwrap_or(siblings.len())
        };
        (group, position)
    }

    pub(super) fn open_scoped_or_generic_query(&mut self, cx: &mut Context<Self>) {
        let selected = self.navigator.selected().cloned();
        let handled = selected
            .as_ref()
            .is_some_and(|id| self.new_query_for_sidebar_node(id, cx));
        if !handled {
            self.workspace.open_query_tab("Query");
            self.notify_chrome(cx);
        }
    }

    pub(super) fn open_new_sidebar_group_dialog(
        &mut self,
        parent: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("common.group_name")));
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            let input = input.clone();
            let parent = parent.clone();
            dialog
                .title(t!("sidebar.new_group"))
                .child(Input::new(&input))
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text(t!("common.create")),
                )
                .confirm()
                .on_ok(move |_, _, cx| {
                    let name = input.read(cx).value().to_string();
                    let _ = root.update(cx, |this, cx| {
                        this.create_sidebar_group(&name, parent.as_deref(), cx)
                    });
                    true
                })
        });
    }

    pub(super) fn open_rename_sidebar_group_dialog(
        &mut self,
        id: String,
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("common.group_name")));
        input.update(cx, |state, cx| {
            state.set_value(current.as_str(), window, cx);
        });
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            let input = input.clone();
            let id = id.clone();
            dialog
                .title(t!("sidebar.rename_group"))
                .child(Input::new(&input))
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text(t!("sidebar.rename")),
                )
                .confirm()
                .on_ok(move |_, _, cx| {
                    let name = input.read(cx).value().to_string();
                    let _ = root.update(cx, |this, cx| this.rename_sidebar_group(&id, &name, cx));
                    true
                })
        });
    }

    pub(super) fn render_navigator(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let root = cx.entity().downgrade();
        self.mark_sidebar_drawn();
        let search_input = self.sidebar_search_input(window, cx);
        let search = self.navigator.search_options().clone();
        let sort = self.navigator.preferences().sort;
        let export_ids: Vec<String> = self
            .navigator
            .selection_in_visible_order()
            .iter()
            .filter_map(|id| match id {
                NavigatorNodeId::Connection { connection } => Some(connection.clone()),
                _ => None,
            })
            .collect();
        let homogeneous_selection = export_ids.len() == self.navigator.selected_ids().len();
        let export_ids = if homogeneous_selection {
            export_ids
        } else {
            Vec::new()
        };

        // New Connection / New Query / Data Transfer live
        // in the global window toolbar (see shell.rs), not in the sidebar.
        // The sidebar starts with the Import/Export row below.
        let transfer_root = root.clone();
        let transfer_export_ids = export_ids.clone();
        // Sidebar toolbar: 36px tall, 12px side padding, 1px gap, small medium muted text,
        // bottom border, muted/20 background. Collapse/group/refresh are
        // 20px; hide is 24px. The trigger shrinks with ellipsis so the row
        // survives the 180px minimum width.
        let mut toolbar_bg = theme::surface();
        toolbar_bg.a = 0.2;
        let toolbar_icon = |id: &'static str| Button::new(id).xsmall().ghost();
        let toolbar_glyph = px(12.0);
        let probe_toolbar_root = root.clone();
        let probe_btn = |button: AnyElement, key: &'static str| {
            sidebar_bounds_probe(
                button,
                "sidebar-button",
                key.into(),
                String::new,
                String::new,
                probe_toolbar_root.clone(),
            )
        };
        let normal_transfer = div()
            .h(px(36.0))
            .flex()
            .items_center()
            .gap(px(1.0))
            .px(px(12.0))
            .border_b_1()
            .border_color(theme::border())
            .bg(toolbar_bg)
            .text_size(px(12.0))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(theme::text_muted())
            // Layout: shrinkable trigger, flexible spacer, fixed action
            // buttons. The wrapper is the flex item that shrinks; the button
            // fills it so the label (already min-w-0 + ellipsis) truncates
            // instead of pushing collapse/group/refresh/hide past the pane
            // edge. No auto margins: the spacer owns the surplus exactly once.
            .child(
                div().flex_grow_0().flex_shrink_1().min_w_0().child(probe_btn(
                Button::new("sidebar-import-export")
                    .debug_selector(|| "sidebar-import-export".into())
                    .icon(Icon::new(SidebarGlyph::Transfer))
                    .label(t!("sidebar.import_export"))
                    .xsmall()
                    .compact()
                    .ghost()
                    .h(px(28.0))
                    .dropdown_caret(true)
                    .tooltip(t!("sidebar.import_or_export_connection_configurations"))
                    .dropdown_menu(move |menu, _, _| {
                        let import_root = transfer_root.clone();
                        let tablex_root = transfer_root.clone();
                        let export_root = transfer_root.clone();
                        let export_ids = transfer_export_ids.clone();
                        // Menu order, labels, icons and separators.
                        let menu = menu.min_w(px(192.0)).max_w(px(264.0));
                        // Element items carry a debug selector so tests click
                        // the real rows; they render like plain items.
                        let import_item = |selector: &'static str,
                                           label: std::borrow::Cow<'static, str>,
                                           source: ImportSource| {
                            let root = import_root.clone();
                            PopupMenuItem::element(move |_, _| {
                                div()
                                    .debug_selector(move || selector.to_string())
                                    .child(label.clone())
                            })
                            .icon(Icon::new(SidebarGlyph::Download).size(px(14.0)))
                            .on_click(move |_, window, app| {
                                let _ = root.update(app, |this, cx| {
                                    this.import_foreign_connections(source, window, cx);
                                });
                            })
                        };
                        menu
                            .item(import_item("import-menu-dbx", t!("sidebar.import_dbx"), ImportSource::Dbx))
                            .item(import_item("import-menu-navicat", t!("sidebar.import_navicat"), ImportSource::Navicat))
                            .item(import_item("import-menu-dbeaver", t!("sidebar.import_dbeaver"), ImportSource::Dbeaver))
                            .item(import_item("import-menu-datagrip", t!("sidebar.import_datagrip"), ImportSource::DataGrip))
                            .separator()
                            .item(
                                PopupMenuItem::new(t!("sidebar.export_connections"))
                                    .icon(Icon::new(SidebarGlyph::Upload).size(px(14.0)))
                                    .disabled(export_ids.is_empty())
                                    .on_click(move |_, window, app| {
                                        let _ = export_root.update(app, |this, cx| {
                                            this.export_sidebar_config_file(
                                                &export_ids,
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            )
                            .separator()
                            .item(
                                PopupMenuItem::new(t!("sidebar.import_tablex_file"))
                                    .icon(Icon::new(SidebarGlyph::Download).size(px(14.0)))
                                    .on_click(move |_, window, app| {
                                        let _ = tablex_root.update(app, |this, cx| {
                                            this.import_sidebar_config_file(window, cx);
                                        });
                                    }),
                            )
                    })
                    .into_any_element(),
                "import-export",
            )))
            // Flexible spacer: absorbs all surplus
            // so the action buttons dock right; collapses to zero first at
            // 180px, then the trigger wrapper above starts truncating.
            .child(div().flex_1())
            .child(probe_btn(
                toolbar_icon("sidebar-collapse-all")
                    .debug_selector(|| "sidebar-collapse-all".into())
                    .icon(Icon::new(SidebarGlyph::CollapseAll).size(toolbar_glyph))
                    .tooltip(t!("sidebar.collapse_all"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.collapse_navigator(cx);
                    }))
                    .into_any_element(),
                "collapse-all",
            ))
            .child(probe_btn(
                toolbar_icon("sidebar-new-group")
                    .debug_selector(|| "sidebar-new-group".into())
                    .icon(Icon::new(SidebarGlyph::NewGroup).size(toolbar_glyph))
                    .tooltip(t!("sidebar.new_group_2"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.navigator.connection_multi_mode() {
                            this.open_create_selected_group_dialog(window, cx);
                        } else {
                            this.open_new_sidebar_group_dialog(None, window, cx);
                        }
                    }))
                    .into_any_element(),
                "new-group",
            ))
            .child(probe_btn(
                toolbar_icon("sidebar-refresh")
                    .debug_selector(|| "sidebar-refresh".into())
                    .icon(Icon::new(SidebarGlyph::Refresh).size(toolbar_glyph))
                    .tooltip(t!("sidebar.refresh_connections"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_saved_connections(cx);
                    }))
                    .into_any_element(),
                "refresh",
            ))
            .child(probe_btn(
                Button::new("sidebar-hide")
                    .debug_selector(|| "sidebar-hide".into())
                    .icon(Icon::new(SidebarGlyph::Collapse))
                    .small()
                    .compact()
                    .ghost()
                    .tooltip(t!("sidebar.hide_sidebar"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.shell.sidebar_collapsed = true;
                        this.notify_chrome(cx);
                    }))
                    .into_any_element(),
                "hide",
            ));

        // Multiselect toolbar: when several connections are selected the
        // Import/Export row is replaced by a count plus group/move/delete/
        // select-all/exit actions wired to the real batch controllers.
        let multi_snapshot: Option<Vec<String>> = if self.navigator.connection_multi_mode() {
            self.selected_sidebar_connection_ids().ok()
        } else {
            None
        };
        let toolbar_transfer = if let Some(snapshot) = multi_snapshot {
            let count = snapshot.len();
            let group_ids = snapshot.clone();
            let move_menu_root = root.clone();
            let move_ids = snapshot.clone();
            let delete_ids = snapshot.clone();
            let groups: Vec<(String, String)> = self
                .navigator
                .preferences()
                .groups
                .iter()
                .map(|group| (group.id.clone(), group.name.clone()))
                .collect();
            let multi_button =
                |id: &'static str| Button::new(id).w(px(24.0)).small().compact().ghost();
            let probe_root = root.clone();
            let probe = |button: AnyElement, key: &'static str| {
                sidebar_bounds_probe(
                    button,
                    "sidebar-multi",
                    key.into(),
                    || format!("{count} selected"),
                    String::new,
                    probe_root.clone(),
                )
            };
            div()
                .h(px(30.0))
                .flex()
                .items_center()
                .gap(px(1.0))
                .px(px(4.0))
                .border_b_1()
                .border_color(theme::border())
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::text_muted())
                        .child(t!("sidebar.connections")),
                )
                .child(
                    div()
                        .ml(px(6.0))
                        .text_size(px(11.0))
                        .text_color(theme::text_faint())
                        .child(format!("{count} selected")),
                )
                .child(div().flex_1())
                .child(probe(
                    multi_button("sidebar-multi-group")
                        .debug_selector(|| "sidebar-multi-group".into())
                        .icon(Icon::new(SidebarGlyph::NewGroup).size(toolbar_glyph))
                        .tooltip(t!("sidebar.group_selected_connections"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.selected_sidebar_snapshot_matches(&group_ids) {
                                this.open_create_selected_group_dialog(window, cx);
                            }
                        }))
                        .into_any_element(),
                    "multi-group",
                ))
                .child({
                    let move_root = move_menu_root.clone();
                    probe(
                        multi_button("sidebar-multi-move")
                            .debug_selector(|| "sidebar-multi-move".into())
                            .icon(Icon::new(SidebarGlyph::MoveToGroup).size(toolbar_glyph))
                            .tooltip(t!("sidebar.move_selected_to_group"))
                            .dropdown_menu(move |menu, _, _| {
                                let ungroup_root = move_root.clone();
                                let ungroup_ids = move_ids.clone();
                                let mut built = menu.item(
                                    PopupMenuItem::new(t!("sidebar.ungrouped")).on_click(move |_, _, app| {
                                        let _ = ungroup_root.update(app, |this, cx| {
                                            if this.selected_sidebar_snapshot_matches(&ungroup_ids)
                                            {
                                                let _ = this
                                                    .move_selected_sidebar_connections(None, cx);
                                            }
                                        });
                                    }),
                                );
                                for (group_id, name) in groups.clone() {
                                    let item_root = move_root.clone();
                                    let item_ids = move_ids.clone();
                                    built = built.item(PopupMenuItem::new(name).on_click(
                                        move |_, _, app| {
                                            let _ = item_root.update(app, |this, cx| {
                                                if this.selected_sidebar_snapshot_matches(&item_ids)
                                                {
                                                    let _ = this.move_selected_sidebar_connections(
                                                        Some(&group_id),
                                                        cx,
                                                    );
                                                }
                                            });
                                        },
                                    ));
                                }
                                built
                            })
                            .into_any_element(),
                        "multi-move",
                    )
                })
                .child(probe(
                    multi_button("sidebar-multi-delete")
                        .debug_selector(|| "sidebar-multi-delete".into())
                        .icon(Icon::new(SidebarGlyph::Trash).size(toolbar_glyph))
                        .tooltip(match count {
                            1 => t!("sidebar.delete_selected_one"),
                            count => t!("sidebar.delete_selected_other", count = count),
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.selected_sidebar_snapshot_matches(&delete_ids) {
                                this.confirm_delete_selected_connections(window, cx);
                            }
                        }))
                        .into_any_element(),
                    "multi-delete",
                ))
                .child(probe(
                    multi_button("sidebar-multi-select-all")
                        .debug_selector(|| "sidebar-multi-select-all".into())
                        .icon(Icon::new(SidebarGlyph::SelectAll).size(toolbar_glyph))
                        .tooltip(t!("sidebar.select_all_visible_connections"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.navigator.select_all_connections();
                            this.notify_chrome(cx);
                        }))
                        .into_any_element(),
                    "multi-select-all",
                ))
                .child(probe(
                    multi_button("sidebar-multi-exit")
                        .debug_selector(|| "sidebar-multi-exit".into())
                        .icon(Icon::new(IconName::Close).size(toolbar_glyph))
                        .tooltip(t!("sidebar.exit_selection"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.navigator.clear_multi_selection();
                            this.notify_chrome(cx);
                        }))
                        .into_any_element(),
                    "multi-exit",
                ))
                .into_any_element()
        } else {
            normal_transfer.into_any_element()
        };

        // Search row: 24px field with a magnifier (spinner while a remote
        // search runs) prefix; inside-right: the component's cleanable x
        // (non-empty only), the
        // `.*` regex text toggle and the Local-search switch. Locate, list
        // options and connected-only are 24px bordered buttons outside. In a
        // narrow sidebar they go to a line of their own, all four together: the
        // field keeps room for its own two buttons, which would be drawn over them.
        let regex_invalid = search.regex && self.sidebar.search_error.is_some();
        let searching = self.sidebar.remote.loading;
        let local_search = self.navigator.preferences().local_search();
        // No inline error block; the invalid state is the danger colors
        // plus a one-line message in the `.*` tooltip.
        let regex_tip: gpui::SharedString = match (&self.sidebar.search_error, regex_invalid) {
            (Some(message), true) => message.clone().into(),
            _ => t!("sidebar.regex_tip").into_owned().into(),
        };
        let switch_tip = if search.regex {
            t!("sidebar.local_search_regex_tip")
        } else {
            t!("sidebar.local_search_tip")
        };
        // Official ghost Button: `.selected()` carries the armed state through
        // the theme; only the invalid-pattern text is overridden (danger).
        let regex_button = Button::new("sidebar-regex-toggle")
            .debug_selector(|| "sidebar-regex".into())
            .label(".*")
            .ghost()
            .xsmall()
            .compact()
            .font_family("Menlo")
            .text_size(px(11.0))
            // On is the coloured glyph, as in "Link with editor": a grey fill alone reads as hover.
            .text_color(if search.regex { theme::accent() } else { theme::text_muted() })
            .toggled(search.regex)
            .when(regex_invalid, |this| this.text_color(theme::danger()))
            .accessibility_label(t!("sidebar.regular_expression_search"))
            .tooltip(regex_tip)
            .on_click(cx.listener(|this, _, _, cx| {
                let mut options = this.navigator.search_options().clone();
                options.regex = !options.regex;
                this.update_sidebar_search(options, cx);
            }));
        let search_bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(4.0))
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex_1()
                    .min_w(px(130.0))
                    .debug_selector(|| "sidebar-search-field".into())
                    .when(regex_invalid, |this| {
                        this.debug_selector(|| "sidebar-search-invalid".into())
                    })
                    .child(
                        Input::new(&search_input)
                            .small()
                            .cleanable(true)
                            .h(px(24.0))
                            .text_size(px(12.0))
                            .when(regex_invalid, |input| {
                                input.focus_bordered(false).border_color(theme::danger())
                            })
                            .prefix(if searching {
                                gpui_component::spinner::Spinner::new()
                                    .with_size(Size::XSmall)
                                    .color(theme::text_muted().into())
                                    .into_any_element()
                            } else {
                                Icon::new(IconName::Search)
                                    .size(px(12.0))
                                    .text_color(theme::text_muted())
                                    .into_any_element()
                            })
                            .suffix(
                                div()
                                    .debug_selector(|| "sidebar-search-suffix".into())
                                    .flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .child(probe_btn(
                                        regex_button.into_any_element(),
                                        "regex",
                                    ))
                                    .child(
                                        div()
                                            .debug_selector(|| "sidebar-global-search".into())
                                            // The component's own disabled style is
                                            // subtle; dim the whole switch so the
                                            // unavailable state is obvious.
                                            .when(search.regex, |this| {
                                                this.opacity(0.4)
                                                    .cursor_not_allowed()
                                                    .child(
                                                        div()
                                                            .debug_selector(|| {
                                                                "sidebar-global-search-dimmed".into()
                                                            })
                                                            .size_0(),
                                                    )
                                            })
                                            .child(
                                            // The same small ghost toggle as `.*` beside it (a 28px
                                            // switch with no label took the room of the text).
                                            Button::new("sidebar-global-search")
                                                .icon(Icon::default().path("icons/zap.svg").size(px(12.0)).text_color(if local_search { theme::accent() } else { theme::text_muted() }))
                                                .ghost()
                                                .xsmall()
                                                .compact()
                                                .toggled(local_search)
                                                .disabled(search.regex)
                                                .accessibility_label(t!("sidebar.local_search"))
                                                .tooltip(switch_tip)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_sidebar_local_search(!local_search, cx);
                                                })),
                                        ),
                                    ),
                            ),
                    ),
            )
            .child(div().flex().flex_shrink_0().items_center().gap(px(4.0)).child(probe_btn(
                Button::new("sidebar-locate")
                    .debug_selector(|| "sidebar-locate".into())
                    .icon(Icon::new(SidebarGlyph::Locate))
                    .w(px(24.0))
                    .small()
                    .compact()
                    .secondary()
                    .outline()
                    .tooltip(t!("sidebar.locate_in_sidebar"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.locate_active_sidebar_tab(cx);
                    }))
                    .into_any_element(),
                "locate",
            ))
            .child({
                // "Link with editor": the tree follows the active tab. The button keeps its look; the icon says on or off.
                let linked = self.navigator.preferences().link_with_editor;
                probe_btn(
                    Button::new("sidebar-link-editor")
                        .debug_selector(|| "sidebar-link-editor".into())
                        .icon(Icon::empty().path("icons/link.svg").size(px(12.0)).text_color(if linked { theme::accent() } else { theme::text_muted() }))
                        .w(px(24.0))
                        .small()
                        .compact()
                        .secondary()
                        .outline()
                        .selected(linked)
                        .toggled(linked)
                        .accessibility_label(t!("sidebar.link_with_editor"))
                        .tooltip(t!("sidebar.link_with_editor"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_link_with_editor(!linked, cx);
                        }))
                        .into_any_element(),
                    "link-editor",
                )
            })
            .child({
                let has_scope_filter = search.scope != navigator::SearchScope::All;
                let settings_active =
                    has_scope_filter || sort != ConnectionSort::Manual || search.show_hidden;
                // Legacy per-connection actions that left the connection menu
                // act on the selected connection; snapshot here because the
                // dropdown builder is Fn and cannot borrow cx mutably.
                let settings_selected: Option<String> = match self.navigator.selected().cloned() {
                    Some(NavigatorNodeId::Connection { connection }) => Some(connection),
                    _ => None,
                };
                // Single-selection copy target for the settings menu; the
                // helper also backs the model tests.
                let settings_copy_target = self.sidebar_single_config_copy_target();
                let any_connected = !self.connected_in_scope(&navigator_tools::DisconnectScope::All).is_empty();
                let settings_root = root.clone();
                sidebar_bounds_probe(
                    Button::new("sidebar-settings")
                        .debug_selector(|| "sidebar-settings".into())
                        .icon(Icon::new(SidebarGlyph::Sliders).size(px(12.0)))
                        .w(px(24.0))
                        .small()
                        .compact()
                        .secondary()
                        .outline()
                        .selected(settings_active)
                        .tooltip(t!("sidebar.sort_connections_filter_by_type"))
                        .dropdown_menu(move |menu, _, _| {
                            let scope_root = settings_root.clone();
                            let sort_root = settings_root.clone();
                            let hidden_root = settings_root.clone();
                            let mut built = menu.label(t!("sidebar.sort_connections"));
                            for (value, label, glyph) in [
                                (ConnectionSort::Manual, t!("sidebar.sort_manual"), SidebarGlyph::SortManual),
                                (
                                    ConnectionSort::Ascending,
                                    t!("sidebar.sort_ascending"),
                                    SidebarGlyph::SortAsc,
                                ),
                                (
                                    ConnectionSort::Descending,
                                    t!("sidebar.sort_descending"),
                                    SidebarGlyph::SortDesc,
                                ),
                            ] {
                                let item_root = sort_root.clone();
                                let checked = sort == value;
                                built = built.item(
                                    PopupMenuItem::new(label)
                                        .icon(Icon::new(glyph).size(px(12.0)))
                                        .checked(checked)
                                        .on_click(move |_, _, app| {
                                            let _ = item_root.update(app, |this, cx| {
                                                if this.sort_sidebar_connections(value, cx).is_err()
                                                {
                                                    // Error surfaces on the sidebar banner.
                                                }
                                            });
                                        }),
                                );
                            }
                            built = built.separator().label(t!("sidebar.filter_by_type"));
                            for (scope, label) in [
                                (navigator::SearchScope::All, t!("sidebar.scope_all")),
                                (navigator::SearchScope::Connections, t!("sidebar.connections")),
                                (navigator::SearchScope::Databases, t!("sidebar.scope_databases")),
                                (navigator::SearchScope::Objects, t!("sidebar.scope_objects")),
                            ] {
                                let item_root = scope_root.clone();
                                let checked = search.scope == scope;
                                built = built.item(
                                    PopupMenuItem::new(label).checked(checked).on_click(
                                        move |_, _, app| {
                                            let _ = item_root.update(app, |this, cx| {
                                                let mut options =
                                                    this.navigator.search_options().clone();
                                                options.scope = scope;
                                                this.update_sidebar_search(options, cx);
                                            });
                                        },
                                    ),
                                );
                            }
                            built = built.separator().item(
                                PopupMenuItem::new(t!("sidebar.show_hidden_connections"))
                                    .checked(search.show_hidden)
                                    .on_click(move |_, _, app| {
                                        let _ = hidden_root.update(app, |this, cx| {
                                            let mut options =
                                                this.navigator.search_options().clone();
                                            options.show_hidden = !options.show_hidden;
                                            this.update_sidebar_search(options, cx);
                                        });
                                    }),
                            );
                            if has_scope_filter {
                                let item_root = scope_root.clone();
                                built = built.item(PopupMenuItem::new(t!("sidebar.clear_filter")).icon(menu_icon(SidebarGlyph::Filter)).on_click(
                                    move |_, _, app| {
                                        let _ = item_root.update(app, |this, cx| {
                                            let mut options =
                                                this.navigator.search_options().clone();
                                            options.scope = navigator::SearchScope::All;
                                            this.update_sidebar_search(options, cx);
                                        });
                                    },
                                ));
                            }
                            // Legacy per-connection actions that left the
                            // connection menu stay reachable here, acting on
                            // the selected connection.
                            let selected_id = settings_selected.clone();
                            built = built.separator().label(t!("sidebar.selected_connection"));
                            {
                                let item_root = settings_root.clone();
                                let id = selected_id.clone();
                                built = built.item(
                                    PopupMenuItem::new(t!("sidebar.toggle_pin"))
                                        .icon(menu_icon(Lucide::Pin))
                                        .disabled(id.is_none())
                                        .on_click(move |_, _, app| {
                                            let _ = item_root.update(app, |this, cx| {
                                                if let Some(id) = id.clone() {
                                                    this.toggle_connection_pin(&id, cx);
                                                }
                                            });
                                        }),
                                );
                            }
                            {
                                let item_root = settings_root.clone();
                                let id = selected_id.clone();
                                built = built.item(
                                    PopupMenuItem::new(t!("sidebar.hide_unhide"))
                                        .icon(menu_icon(Lucide::EyeOff))
                                        .disabled(id.is_none())
                                        .on_click(move |_, _, app| {
                                            let _ = item_root.update(app, |this, cx| {
                                                if let Some(id) = id.clone() {
                                                    let hidden = this
                                                        .navigator
                                                        .preferences()
                                                        .connections
                                                        .iter()
                                                        .find(|item| item.id == id)
                                                        .is_some_and(|item| item.hidden);
                                                    let _ = this.set_sidebar_connection_hidden(
                                                        &id, !hidden, cx,
                                                    );
                                                }
                                            });
                                        }),
                                );
                            }
                            {
                                let item_root = settings_root.clone();
                                let id = settings_copy_target.clone();
                                built = built.item(
                                    PopupMenuItem::new(t!("sidebar.copy_connection_config"))
                                        .icon(menu_icon(SidebarGlyph::Copy))
                                        .disabled(id.is_none())
                                        .on_click(move |_, _, app| {
                                            let _ = item_root.update(app, |this, cx| {
                                                if let Some(id) = id.clone() {
                                                    this.copy_sidebar_connection_config(&id, cx);
                                                }
                                            });
                                        }),
                                );
                            }
                            {
                                let item_root = settings_root.clone();
                                let id = selected_id.clone();
                                built = built.item(
                                    PopupMenuItem::new(t!("sidebar.export_connection_config"))
                                        .icon(menu_icon(SidebarGlyph::Upload))
                                        .disabled(id.is_none())
                                        .on_click(move |_, window, app| {
                                            let _ = item_root.update(app, |this, cx| {
                                                if let Some(id) = id.clone() {
                                                    this.export_sidebar_config_file(
                                                        &[id],
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            });
                                        }),
                                );
                            }
                            // Paste lives here (not in the Import/Export
                            // dropdown) so the menu order stays exact
                            // with no clipboard action dropped.
                            {
                                let item_root = settings_root.clone();
                                built = built.item(
                                    PopupMenuItem::new(t!("sidebar.paste_connection_config"))
                                        .icon(menu_icon(Lucide::ClipboardPaste))
                                        .on_click(move |_, window, app| {
                                            let _ = item_root.update(app, |this, cx| {
                                                this.paste_sidebar_connection_config(window, cx);
                                            });
                                        }),
                                );
                            }
                            {
                                let item_root = settings_root.clone();
                                built = built.separator().item(
                                    PopupMenuItem::element(|_, _| {
                                        div().debug_selector(|| "sidebar-menu-reconnect-all".to_string()).child(t!("sidebar.reconnect_all"))
                                    })
                                    .icon(menu_icon(SidebarGlyph::Refresh))
                                    .disabled(!any_connected)
                                    .on_click(move |_, window, app| {
                                        let _ = item_root.update(app, |this, cx| {
                                            this.request_reconnect_all(window, cx);
                                        });
                                    }),
                                );
                            }
                            {
                                let item_root = settings_root.clone();
                                built = built.item(
                                    PopupMenuItem::new(t!("sidebar.disconnect_all"))
                                        .icon(menu_icon(SidebarGlyph::Connected))
                                        .disabled(!any_connected)
                                        .on_click(move |_, window, app| {
                                            let _ = item_root.update(app, |this, cx| {
                                                this.request_disconnect_all(
                                                    navigator_tools::DisconnectScope::All,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                );
                            }
                            built
                        })
                        .into_any_element(),
                    "sidebar-button",
                    "settings".into(),
                    String::new,
                    String::new,
                    root.clone(),
                )
            })
            .child(probe_btn(
                // Active-connection filter button: 24px bordered button whose
                // centred dot is the state: green while only live connections
                // are listed, grey while every connection is.
                {
                    let pressed = search.connected_only;
                    Button::new("sidebar-connected-only")
                        .debug_selector(|| "sidebar-connected-only".into())
                        .w(px(24.0))
                        .small()
                        .compact()
                        .secondary()
                        .outline()
                        .selected(pressed)
                        .toggled(pressed)
                        .accessibility_label(t!("sidebar.show_active_connections_only"))
                        .tooltip(t!("sidebar.show_active_connections_only"))
                        .child(
                            div()
                                .debug_selector(|| "sidebar-connected-dot".into())
                                .flex_shrink_0()
                                .w(px(6.0))
                                .h(px(6.0))
                                .rounded_full()
                                .bg(if pressed { theme::success() } else { theme::text_muted() }),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            let mut options = this.navigator.search_options().clone();
                            options.connected_only = !options.connected_only;
                            this.update_sidebar_search(options, cx);
                        }))
                        .into_any_element()
                },
                "connected-only",
            )));

        let menu_root = root.clone();
        let selected_drag_ids: Option<Arc<[NavigatorNodeId]>> =
            (self.navigator.selected_ids().len() > 1).then(|| {
                Arc::from(
                    self.navigator
                        .selection_in_visible_order()
                        .into_boxed_slice(),
                )
            });
        // The selected rows a drag onto an editor carries along (only those that have a name to insert).
        let selected_object_ids: Option<Arc<[NavigatorNodeId]>> =
            (self.navigator.selected_ids().len() > 1).then(|| {
                self.navigator
                    .selection_in_visible_order()
                    .into_iter()
                    .filter(|id| self.object_drag_supported(id))
                    .collect()
            });
        // "Active connections only" with no live connection leaves nothing to list: say so, and offer the way back.
        let connected_only_empty = search.connected_only && search.query.is_empty() && self.navigator.visible_row_count() == 0;
        let list = uniform_list(
            "navigator-tree",
            self.navigator.visible_row_count(),
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                #[cfg(test)]
                {
                    LIST_PASSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    ROWS_BUILT.fetch_add(range.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
                range
                    .map(|index| {
                        // Owned per-row handle: inner `move` menu/drag closures
                        // clone from this instead of the render-scope binding.
                        let menu_root = menu_root.clone();
                        let row = this.navigator.visible_row_at(index);
                        let Some(row) = row else {
                            return div().h(px(theme::SIDEBAR_ROW_HEIGHT)).into_any_element();
                        };
                        let row_for_disclosure = row.clone();
                        let row_for_disclosure_click = row_for_disclosure.clone();
                        let row_id = row.id.clone();
                        let provider_kind = this
                            .navigator
                            .provider_node(&row.id)
                            .map(|node| node.kind.as_str());
                        let provider_icon = this
                            .navigator
                            .provider_node(&row.id)
                            .and_then(|node| node.icon.as_deref());
                        let object_kind = this.navigator.object_kind(&row.id);
                        let tint = row_connection_id(&row.id)
                            .and_then(|id| this.sidebar_color(id))
                            .and_then(parse_hex_color);
                        let selected = this.navigator.selected_ids().contains(&row.id);
                        let row_bg = if selected {
                            tint.map(|color| tinted(color, 0.22))
                                .unwrap_or_else(theme::selected)
                        } else {
                            // A band behind the whole subtree: faint, whatever the colour (a saturated green at 8% read as a highlight).
                            tint.map(|color| tinted(color, 0.05)).unwrap_or(gpui::Rgba {
                                r: 0.0,
                                g: 0.0,
                                b: 0.0,
                                a: 0.0,
                            })
                        };
                        let row_hover = tint
                            .map(|color| tinted(color, 0.16))
                            .unwrap_or_else(theme::hover);
                        let mut disclosure = div()
                            .id(("nav-disclosure", index))
                            .debug_selector(move || format!("nav-disclosure-{index}"))
                            .w(px(16.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center();
                        if row.expandable {
                            let chevron = if row.expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            };
                            disclosure = disclosure.child(
                                Icon::new(chevron)
                                    .size(px(12.0))
                                    .text_color(theme::text_muted()),
                            );
                            disclosure = disclosure.on_click(cx.listener(move |this, _, _, cx| {
                                this.handle_navigator_disclosure(&row_for_disclosure_click, cx);
                                cx.stop_propagation();
                                this.notify_chrome(cx);
                            }));
                        }
                        // A disabled connection shows no status.
                        let status = match &row.id {
                            NavigatorNodeId::Connection { connection } if !row.disabled => {
                                this.sessions.status(connection)
                            }
                            _ => ConnectionStatus::Disconnected,
                        };
                        let row_icon = match &row.id {
                            NavigatorNodeId::Connection { connection } => {
                                let kind = this
                                    .navigator
                                    .connection(connection)
                                    .map(|saved| saved.kind);
                                let icon = kind
                                    .and_then(connection_brand_asset)
                                    .map(|asset| {
                                        crate::brand_logo::brand_logo(asset, theme::SIDEBAR_ICON_SIZE)
                                            .into_any_element()
                                    })
                                    .unwrap_or_else(|| {
                                        Icon::new(IconName::Building2)
                                            .size(px(theme::SIDEBAR_ICON_SIZE))
                                            .text_color(theme::text_muted())
                                            .into_any_element()
                                    });
                                navigator_status::icon_with_status(
                                    icon,
                                    &status,
                                    navigator_status::over_sidebar(row_bg),
                                    navigator_status::over_sidebar(row_hover),
                                    index,
                                )
                            }
                            // A Kafka topic, consumer group and broker are tables to the tree, and wear what they are.
                            NavigatorNodeId::Object { connection, schema, .. }
                                if this.navigator.connection(connection).is_some_and(|saved| saved.kind == crate::connections::ConnectionKind::Kafka) =>
                            {
                                kafka_object_glyph(schema)
                            }
                            _ => row_glyph(&row, provider_kind, provider_icon, object_kind),
                        };
                        let carded = this.quick_preview_row(&row.id);
                        let hover_details = this.settings.navigation.show_hover_details;
                        let name: gpui::SharedString = if navigator::NavigatorState::is_load_more(&row.id) {
                            t!("sidebar.load_more").into_owned().into()
                        } else {
                            row_label(&row).into()
                        };
                        // With the hover card off, a row that would have one says its whole name when the row cuts it.
                        let (cut_name, name_watch) = match (carded && !hover_details).then(|| this.watch_cut_name(index, name.clone())) {
                            Some((cut, watch)) => (cut.then(|| name.clone()), Some(watch)),
                            None => (None, None),
                        };
                        let mut element = div()
                            .id(("nav-row", index))
                            .group(navigator_status::ROW_GROUP)
                            .debug_selector(move || format!("sidebar-row-{index}"))
                            .w_full()
                            .h(px(theme::SIDEBAR_ROW_HEIGHT))
                            .flex()
                            .items_center()
                            .pl(px(8.0 + row.depth as f32 * theme::SIDEBAR_INDENT))
                            .text_size(px(12.0))
                            .text_color(theme::text())
                            .bg(row_bg)
                            .child(disclosure)
                            .child(row_icon)
                            .child(div().w(px(6.0)).flex_shrink_0())
                            .child(
                                div()
                                    .debug_selector(move || format!("sidebar-label-{index}"))
                                    // Content-sized, then grown: a row too narrow for the name and a
                                    // right-edge detail shrinks the detail first (see its shrink).
                                    .flex_auto()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(name)
                                    .when_some(name_watch, |label, watch| label.relative().child(watch.absolute().top_0().left_0().size_full())),
                            );
                        // A connection with a colour wears it as a thin bar on its left edge (out of the flow: nothing moves).
                        if let (NavigatorNodeId::Connection { .. }, Some(color)) = (&row.id, tint) {
                            element = element.relative().child(
                                div()
                                    .debug_selector(move || format!("sidebar-color-bar-{index}"))
                                    .absolute()
                                    .left_0()
                                    .top(px(3.0))
                                    .bottom(px(3.0))
                                    .w(px(3.0))
                                    .rounded_r(px(2.0))
                                    .bg(tinted(color, 0.9)),
                            );
                        }
                        // A pinned row carries a small pin after its name.
                        if this.navigator.is_pinned(&row.id) {
                            element = element.child(
                                div()
                                    .debug_selector(move || format!("sidebar-pin-{index}"))
                                    .flex_shrink_0()
                                    .px(px(4.0))
                                    .child(
                                        Icon::empty()
                                            .path("icons/pin.svg")
                                            .size(px(10.0))
                                            .text_color(theme::text_faint()),
                                    ),
                            );
                        }
                        // A table, view or materialized view: the estimate of its rows and size at the right edge (when the
                        // setting is on), and the estimates and comment in its tooltip. Read lazily, one statement per namespace.
                        let stats_row = matches!(row.id, NavigatorNodeId::Object { .. }) && this.table_stats_supported(&row.id);
                        if stats_row {
                            // Only with the setting on is anything read here; the tooltip reads what the hover loaded
                            // when it opens (below), so a row costs nothing more with the setting off.
                            if this.settings.navigation.show_table_stats {
                                // Read after this frame (the read changes the app; drawing only looks at it).
                                if this.table_stats_missing(&row.id) {
                                    let (root, id) = (cx.entity(), row.id.clone());
                                    cx.defer(move |app| {
                                        root.update(app, |this, cx| this.ensure_table_stats(&id, cx));
                                    });
                                }
                                // The name has priority (as for a table item's detail): the estimate gives up its width
                                // first and draws the rows alone, or nothing, in what is left.
                                if let Some(label) = this.table_stats_of(&row.id).and_then(|stats| StatsLabel::new(&stats)) {
                                    let mut stats_box = div()
                                        .debug_selector(move || format!("sidebar-stats-{index}"))
                                        .flex()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(label);
                                    stats_box.style().flex_shrink = Some(DETAIL_SHRINK);
                                    element = element.child(stats_box);
                                }
                            }
                        }
                        // An open table: which tables of its namespace are partitioned is read once, after this frame.
                        if row.expanded && matches!(row.id, NavigatorNodeId::Object { .. }) && this.partition_set_missing(&row.id) {
                            let (root, id) = (cx.entity(), row.id.clone());
                            cx.defer(move |app| {
                                root.update(app, |this, cx| this.ensure_partition_set(&id, cx));
                            });
                        }
                        // A folder under its own filter says so, with how many of its children it shows.
                        if let Some(count) = this.navigator.folder_filter_note(&row.id) {
                            let note = match count {
                                Some(count) => t!("sidebar.folder_filtered_count", shown = count.shown, total = count.total),
                                None => t!("sidebar.folder_filtered"),
                            };
                            element = element.child(
                                div()
                                    .debug_selector(move || format!("sidebar-filter-{index}"))
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(px(3.0))
                                    .px(px(4.0))
                                    .text_size(px(10.0))
                                    .text_color(theme::text_faint())
                                    .child(Icon::empty().path("icons/filter.svg").size(px(10.0)).text_color(theme::text_faint()))
                                    .child(note.into_owned()),
                            );
                        }
                        element = element.hover(move |style| style.bg(row_hover));
                        // A table, view, materialized view, connection, MongoDB collection or Redis key: resting on it shows its card
                        // beside the tree (see `quick_preview`), the same card Space shows.
                        if carded && hover_details {
                            let hover_id = row.id.clone();
                            element = element.on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                                // The estimates of a table are asked for as the pointer arrives, to be there with the card.
                                if stats_row && *hovered {
                                    this.ensure_table_stats(&hover_id, cx);
                                }
                                this.hover_quick_preview(index, &hover_id, *hovered, window, cx);
                            }));
                        }
                        if let Some(name) = cut_name {
                            element = element.tooltip(move |window, cx| {
                                let name = name.clone();
                                Tooltip::element(move |_, _| {
                                    let selector = format!("sidebar-tooltip-name {name}");
                                    div().debug_selector(move || selector.clone()).child(name.clone())
                                })
                                .build(window, cx)
                            });
                        }
                        // The Partitions folder of a table says how the table is partitioned.
                        if matches!(row.id, NavigatorNodeId::TableFolder { folder: crate::navigator::TableFolder::Partitions, .. }) {
                            let (key_root, key_id) = (menu_root.clone(), row.id.clone());
                            element = element.tooltip(move |window, cx| {
                                let line = key_root
                                    .read_with(&*cx, |this, _| this.partition_key_text(&key_id).map(|key| t!("sidebar.partitioned_by", key = key).into_owned()))
                                    .ok()
                                    .flatten()
                                    .unwrap_or_else(|| t!("sidebar.folder_partitions").into_owned());
                                Tooltip::element(move |_, _| div().debug_selector(|| "sidebar-partitions-tooltip".to_string()).child(line.clone())).build(window, cx)
                            });
                        }
                        // A Redis key shows its type at the right edge.
                        if provider_kind == Some(crate::navigator::redis_tree::KEY) {
                            if let Some(type_name) = this
                                .navigator
                                .provider_node(&row.id)
                                .and_then(|node| node.subtitle.clone())
                            {
                                element = element.child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(8.0))
                                        .text_size(px(10.0))
                                        .text_color(theme::text_faint())
                                        .child(type_name),
                                );
                            }
                        }
                        // An index of a MongoDB collection: its keys and flags, in the place a table's index has its detail.
                        if provider_kind == Some(mongo_index_tree::ITEM_KIND) {
                            if let Some(text) = this.navigator.provider_node(&row.id).and_then(|node| node.subtitle.clone()) {
                                let mut detail = div()
                                    .debug_selector(move || format!("sidebar-detail-{index}"))
                                    .min_w_0()
                                    .max_w(px(220.0))
                                    .overflow_hidden()
                                    .child(div().px(px(8.0)).overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(10.0)).text_color(theme::text_faint()).child(text));
                                detail.style().flex_shrink = Some(DETAIL_SHRINK);
                                element = element.child(detail);
                            }
                        }
                        // An index, constraint, foreign key or trigger: its columns, type or target.
                        // The name has priority: the detail gives up its width first (shrink factor
                        // far above the label's) and can shrink to nothing; its padding sits on an
                        // inner box so the outer one has no minimum width.
                        if let Some(item) = this.navigator.table_item(&row.id) {
                            let mut detail = div()
                                .debug_selector(move || format!("sidebar-detail-{index}"))
                                .min_w_0()
                                // A partition says its bound, rows and size: more than a column list.
                                .max_w(px(if matches!(row.id, NavigatorNodeId::TableItem { folder: crate::navigator::TableFolder::Partitions, .. }) { 300.0 } else { 180.0 }))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .px(px(8.0))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(10.0))
                                        .text_color(theme::text_faint())
                                        .child(item.detail.clone()),
                                );
                            detail.style().flex_shrink = Some(DETAIL_SHRINK);
                            element = element.child(detail);
                        }
                        if this.navigator_ui.drop_target.as_ref() == Some(&row.id) {
                            element = element.border_1().border_color(theme::accent());
                        }
                        if row.disabled {
                            element = element.text_color(theme::text_faint());
                        }
                        // A project's header holds its trust and Git state: the whole text when the sidebar is too narrow for it.
                        if matches!(row.id, NavigatorNodeId::ProjectSection { .. }) {
                            let label = row.label.clone();
                            element = element.tooltip(move |window, cx| {
                                let label = label.clone();
                                Tooltip::element(move |_, _| div().debug_selector(|| "sidebar-project-tooltip".to_string()).child(label.clone())).build(window, cx)
                            });
                        }
                        // A database the user may not connect to: dimmed, and says why.
                        if let NavigatorNodeId::Database { connection, .. } = &row.id {
                            if this.navigator.database_denied(&row.id) {
                                let tip = this.no_connect_tooltip(connection);
                                element = element.opacity(0.5).tooltip(move |window, cx| {
                                    let tip = tip.clone();
                                    Tooltip::element(move |_, _| {
                                        let selector = format!("sidebar-no-connect-tooltip {tip}");
                                        div().debug_selector(move || selector.clone()).child(tip.clone())
                                    })
                                    .build(window, cx)
                                });
                            }
                        }
                        if matches!(row.load, Some(crate::navigator::NodeLoadState::Loading)) {
                            element = element.child(
                                div()
                                    .pl(px(6.0))
                                    .text_color(theme::text_muted())
                                    .child("…"),
                            );
                        }
                        if let NavigatorNodeId::Connection { connection } = &row.id {
                            if let Some(via) = this.via_ssh(connection) {
                                element = element.child(connection_policy::info_badge(
                                    this.route_badge(connection),
                                    via,
                                    format!("sidebar-ssh-badge-{index}"),
                                ));
                            }
                            if let Some(ty) = this.connection_type_of(connection) {
                                element = element.child(connection_policy::type_badge(
                                    ty,
                                    format!("sidebar-type-badge-{index}"),
                                ));
                            }
                        }
                        // The failure marker closes the row, after the badges.
                        if let Some(problem) = navigator_status::row_problem(&row, &status) {
                            element =
                                element.child(this.render_row_problem(index, &row, problem, cx));
                        }
                        let row_for_click = row.clone();
                        let base = element.on_click(cx.listener(
                            move |this, event: &gpui::ClickEvent, window, cx| {
                                let modifiers = event.modifiers();
                                if modifiers.secondary(cx) || modifiers.shift {
                                    this.navigator.select_visible(
                                        &row_for_click.id,
                                        modifiers.secondary(cx),
                                        modifiers.shift,
                                    );
                                    this.sidebar.focus.focus(window, cx);
                                    this.notify_chrome(cx);
                                    return;
                                }
                                if event.click_count() >= 2 {
                                    if !this.handle_connection_double_click(&row_for_click, window, cx) {
                                        this.handle_navigator_open(&row_for_click, cx);
                                    }
                                } else {
                                    this.handle_navigator_row_click(&row_for_click, cx);
                                }
                                this.sidebar.focus.focus(window, cx);
                            },
                        ));
                        // Measured-bounds probe: wraps the stateful row so the
                        // capture runner clicks real layout geometry. Events
                        // bubble unchanged; drag/menu chains continue below.
                        let mut base = sidebar_bounds_probe(
                            base,
                            "sidebar-row",
                            format!("row-{index}"),
                            || row.label.clone(),
                            || format!("{:?}", row.id),
                            menu_root.clone(),
                        );
                        let connected = match &row_id {
                            NavigatorNodeId::Connection { connection } => matches!(
                                this.sessions.status(connection),
                                ConnectionStatus::Connected
                            ),
                            _ => false,
                        };
                        let can_query = this.navigator.supports_action(
                            &row_id,
                            connected,
                            NavigatorAction::NewQuery,
                        );
                        let can_open = this.navigator.supports_action(
                            &row_id,
                            connected,
                            NavigatorAction::Open,
                        );

                        if matches!(
                            &row_id,
                            NavigatorNodeId::Group { .. } | NavigatorNodeId::Connection { .. }
                        ) {
                            let drag = SidebarDrag {
                                id: row_id.clone(),
                                ids: if this.navigator.selected_ids().contains(&row_id) {
                                    selected_drag_ids.clone()
                                } else {
                                    None
                                },
                            };
                            let ghost_label = t!("sidebar.drag_move", label = row.label.clone()).into_owned();
                            base = base.on_drag(drag, move |_, _, _, cx| {
                                cx.new(|_| SidebarDragGhost {
                                    label: ghost_label.clone(),
                                })
                            });
                            let drop_root = menu_root.clone();
                            let drop_target = row_id.clone();
                            let hover_target = drop_target.clone();
                            base = base
                                .on_drag_move(cx.listener(
                                    move |this, event: &gpui::DragMoveEvent<SidebarDrag>, _, cx| {
                                        this.drag_over_row(&hover_target, event.bounds.contains(&event.event.position), cx);
                                    },
                                ))
                                .on_drop(move |drag: &SidebarDrag, _, app| {
                                    let _ = drop_root.update(app, |this, cx| {
                                        this.drop_sidebar_drag(drag, &drop_target, cx);
                                    });
                                });
                        } else if this.object_drag_supported(&row_id) {
                            // A table, view, column, schema or collection drags its name onto a query editor.
                            let ids: Arc<[NavigatorNodeId]> = match &selected_object_ids {
                                Some(selected) if selected.contains(&row_id) => selected.clone(),
                                _ => Arc::from([row_id.clone()]),
                            };
                            let ghost_label = if ids.len() > 1 {
                                t!("sidebar.drag_objects", count = ids.len()).into_owned()
                            } else {
                                row.label.clone()
                            };
                            base = base.on_drag(ObjectDrag { ids }, move |_, _, _, cx| {
                                cx.new(|_| SidebarDragGhost {
                                    label: ghost_label.clone(),
                                })
                            });
                        }

                        // Tables dragged from another connection drop on a connection, database or schema: the Data Transfer
                        // opens with them (nothing moves until it is run). The frame and the drop are gpui's `drag_over` and
                        // `can_drop`: only a drag that fits the row lights it up and lands.
                        if this.object_drop_row_supported(&row_id) {
                            let (fit_root, fit_row) = (menu_root.clone(), row_id.clone());
                            let (drop_root, drop_row) = (menu_root.clone(), row_id.clone());
                            base = base
                                .drag_over::<ObjectDrag>(|style, _, _, _| style.border_1().border_color(theme::accent()))
                                .can_drop(move |value, _, cx| match value.downcast_ref::<ObjectDrag>() {
                                    Some(drag) => fit_root.read_with(&*cx, |this, _| this.dragged_tables_fit_row(&drag.ids, &fit_row)).unwrap_or(false),
                                    None => true,
                                })
                                .on_drop(move |drag: &ObjectDrag, window, app| {
                                    let _ = drop_root.update(app, |this, cx| this.drop_tables_on_row(&drag.ids, &drop_row, window, cx));
                                });
                        }

                        // Group rows: subgroup creation, rename, move, delete.
                        if let NavigatorNodeId::Group { id } = &row_id {
                            let row_group = id.clone();
                            let rename_group = id.clone();
                            let rename_label = row.label.clone();
                            let delete_group = id.clone();
                            return base
                                .context_menu(move |menu, window, cx| {
                                    let menu = crate::ui::fit_menu_to_window(menu, window);
                                    let groups: Vec<(String, String)> = menu_root
                                        .update(cx, |this, _| {
                                            this.navigator
                                                .preferences()
                                                .groups
                                                .iter()
                                                .map(|group| (group.id.clone(), group.name.clone()))
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let row_group = row_group.clone();
                                    let rename_group = rename_group.clone();
                                    let rename_label = rename_label.clone();
                                    let delete_group = delete_group.clone();
                                    let groups = groups.clone();
                                    let new_root = menu_root.clone();
                                    let select_root = menu_root.clone();
                                    let select_group = row_group.clone();
                                    let rename_root = menu_root.clone();
                                    let delete_root = menu_root.clone();
                                    let move_root = menu_root.clone();
                                    let disconnect_root = menu_root.clone();
                                    let disconnect_group = row_group.clone();
                                    let changes_root = menu_root.clone();
                                    let changes_group = row_group.clone();
                                    let group_has_connected = menu_root
                                        .update(cx, |this, _| {
                                            !this
                                                .connected_in_scope(&navigator_tools::DisconnectScope::Group(
                                                    disconnect_group.clone(),
                                                ))
                                                .is_empty()
                                        })
                                        .unwrap_or(false);
                                    let parent = row_group.clone();
                                    menu.item(PopupMenuItem::new(t!("sidebar.new_subgroup")).icon(menu_icon(SidebarGlyph::NewGroup)).on_click(
                                        move |_, window, app| {
                                            let _ = new_root.update(app, |this, cx| {
                                                this.open_new_sidebar_group_dialog(
                                                    Some(parent.clone()),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        },
                                    ))
                                    .item(PopupMenuItem::new(t!("sidebar.select_group_connections")).icon(menu_icon(SidebarGlyph::SelectAll)).on_click(
                                        move |_, _, app| {
                                            let _ = select_root.update(app, |this, cx| {
                                                if this
                                                    .navigator
                                                    .action_target(&NavigatorNodeId::Group {
                                                        id: select_group.clone(),
                                                    })
                                                    .is_some()
                                                {
                                                    let _ = this.toggle_sidebar_group_connections(
                                                        &select_group,
                                                        cx,
                                                    );
                                                }
                                            });
                                        },
                                    ))
                                    .item(PopupMenuItem::new(t!("sidebar.rename_group")).icon(menu_icon(SidebarGlyph::Edit)).on_click(
                                        move |_, window, app| {
                                            let _ = rename_root.update(app, |this, cx| {
                                                this.open_rename_sidebar_group_dialog(
                                                    rename_group.clone(),
                                                    rename_label.clone(),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        },
                                    ))
                                    .submenu_with_icon(Some(menu_icon(SidebarGlyph::MoveToGroup)), t!("sidebar.move_to_group"), window, cx, move |submenu, _, _| {
                                        let ungroup_root = move_root.clone();
                                        let moved = row_group.clone();
                                        let mut built =
                                            submenu.item(PopupMenuItem::new(t!("sidebar.ungrouped")).on_click(
                                                move |_, _, app| {
                                                    let _ = ungroup_root.update(app, |this, cx| {
                                                        let target = NavigatorNodeId::Group {
                                                            id: moved.clone(),
                                                        };
                                                        if this
                                                            .navigator
                                                            .action_target(&target)
                                                            .is_some()
                                                        {
                                                            let _ = this.move_sidebar_group(
                                                                &moved,
                                                                None,
                                                                usize::MAX,
                                                                cx,
                                                            );
                                                        }
                                                    });
                                                },
                                            ));
                                        for (group_id, name) in groups.clone() {
                                            if group_id == row_group {
                                                continue;
                                            }
                                            let item_root = move_root.clone();
                                            let moved = row_group.clone();
                                            built = built.item(PopupMenuItem::new(name).on_click(
                                                move |_, _, app| {
                                                    let _ = item_root.update(app, |this, cx| {
                                                        let target = NavigatorNodeId::Group {
                                                            id: moved.clone(),
                                                        };
                                                        if this
                                                            .navigator
                                                            .action_target(&target)
                                                            .is_some()
                                                        {
                                                            let _ = this.move_sidebar_group(
                                                                &moved,
                                                                Some(&group_id),
                                                                usize::MAX,
                                                                cx,
                                                            );
                                                        }
                                                    });
                                                },
                                            ));
                                        }
                                        built
                                    })
                                    .submenu_with_icon(Some(menu_icon(Lucide::ShieldCheck)), t!("agent_changes.folder_menu"), window, cx, move |submenu, _, cx| {
                                        let current = changes_root
                                            .update(cx, |this, _| {
                                                this.navigator
                                                    .preferences()
                                                    .groups
                                                    .iter()
                                                    .find(|group| group.id == changes_group)
                                                    .and_then(|group| group.agent_changes.clone())
                                            })
                                            .unwrap_or_default();
                                        let current = crate::agent_changes::level_of(current.as_deref());
                                        let mut built = submenu;
                                        for level in crate::agent_changes::LEVELS {
                                            let item_root = changes_root.clone();
                                            let group = changes_group.clone();
                                            built = built.item(
                                                PopupMenuItem::new(crate::agent_changes::level_label(level).into_owned())
                                                    .checked(level == current)
                                                    .on_click(move |_, _, app| {
                                                        let _ = item_root.update(app, |this, cx| {
                                                            let _ = this.set_sidebar_group_agent_changes(&group, level, cx);
                                                        });
                                                    }),
                                            );
                                        }
                                        built.item(PopupMenuItem::new(t!("agent_changes.folder_menu_note")).disabled(true))
                                    })
                                    .item(
                                        PopupMenuItem::new(t!("sidebar.disconnect_group"))
                                            .icon(menu_icon(SidebarGlyph::Connected))
                                            .disabled(!group_has_connected)
                                            .on_click(move |_, window, app| {
                                                let _ = disconnect_root.update(app, |this, cx| {
                                                    this.request_disconnect_all(
                                                        navigator_tools::DisconnectScope::Group(disconnect_group.clone()),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new(t!("sidebar.delete_group")).icon(menu_icon(SidebarGlyph::Trash)).on_click(
                                            move |_, window, app| {
                                                let _ = delete_root.update(app, |this, cx| {
                                                    this.confirm_delete_sidebar_group(
                                                        delete_group.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            },
                                        ),
                                    )
                                })
                                .into_any_element();
                        }

                        // A project's header (New Query, the Git panel, Close) and the rows of its `queries/`.
                        if let NavigatorNodeId::ProjectSection { project } = &row_id {
                            let (project_root, project) = (menu_root.clone(), project.clone());
                            return base
                                .context_menu(move |menu, _, cx| super::project::build_project_menu(menu, project_root.clone(), project.clone(), cx))
                                .into_any_element();
                        }
                        if let NavigatorNodeId::ProjectEntry { project, path, dir } = &row_id {
                            let (project_root, project, path, dir) = (menu_root.clone(), project.clone(), path.clone(), *dir);
                            return base
                                .context_menu(move |menu, _, _| super::project::build_project_entry_menu(menu, project_root.clone(), project.clone(), path.clone(), dir))
                                .into_any_element();
                        }

                        // A bookmark: Open, Rename…, Remove.
                        if let NavigatorNodeId::Bookmark { id } = &row_id {
                            let (bookmark_root, bookmark_id) = (menu_root.clone(), id.clone());
                            return base
                                .context_menu(move |menu, _, _| {
                                    super::bookmarks::build_bookmark_menu(menu, bookmark_root.clone(), bookmark_id.clone())
                                })
                                .into_any_element();
                        }

                        // An installed extension has nothing to open: its name is all it gives.
                        if let NavigatorNodeId::SchemaObject { group: ObjectGroup::Extensions, .. } = &row_id {
                            let (copy_root, copy_id) = (menu_root.clone(), row_id.clone());
                            return base
                                .context_menu(move |menu, _, _| {
                                    sidebar_names::append_copy_name_items(menu, copy_root.clone(), &copy_id, &[NameStyle::Plain])
                                })
                                .into_any_element();
                        }

                        // Functions, triggers, sequences, types, events: View Source.
                        if let NavigatorNodeId::SchemaObject { .. } = &row_id {
                            let (source_root, source_row) = (menu_root.clone(), row.clone());
                            return base
                                .context_menu(move |menu, _, cx| {
                                    let copy_root = source_root.clone();
                                    let (source_root, source_row) =
                                        (source_root.clone(), source_row.clone());
                                    let copy_id = source_row.id.clone();
                                    let menu = menu.item(PopupMenuItem::new(t!("sidebar.view_source")).icon(menu_icon(Lucide::FileCode)).on_click(
                                        move |_, _, app| {
                                            let _ = source_root.update(app, |this, cx| {
                                                this.handle_navigator_open(&source_row, cx);
                                            });
                                        },
                                    ));
                                    let menu = sidebar_names::append_copy_name_items(
                                        menu.separator(),
                                        copy_root.clone(),
                                        &copy_id,
                                        &[NameStyle::Plain, NameStyle::Qualified],
                                    );
                                    super::bookmarks::append_bookmark_item(menu, copy_root, &copy_id, cx)
                                })
                                .into_any_element();
                        }

                        // An object group: New Table (Tables), the New entry of what it lists, and its Filter.
                        if let NavigatorNodeId::ObjectGroup { .. } = &row_id {
                            let (group_root, group_id) = (menu_root.clone(), row_id.clone());
                            return base
                                .context_menu(move |menu, window, cx| {
                                    let menu = crate::ui::fit_menu_to_window(menu, window);
                                    let entries = group_root.update(cx, |this, _| this.has_object_entries(&group_id)).unwrap_or(false);
                                    let menu = append_object_items(menu, group_root.clone(), &group_id, false, window, cx);
                                    super::folder_filter::append_filter_items(menu, group_root.clone(), &group_id, entries, cx)
                                })
                                .into_any_element();
                        }

                        // A folder under a table: the New entry of what it lists.
                        if let NavigatorNodeId::TableFolder { .. } = &row_id {
                            let (folder_root, folder_id) = (menu_root.clone(), row_id.clone());
                            let has_entries = this.create_menu_kinds(&row_id);
                            if has_entries.is_empty() && !matches!(row_id, NavigatorNodeId::TableFolder { folder: crate::navigator::TableFolder::Partitions, .. }) {
                                return base.into_any_element();
                            }
                            return base
                                .context_menu(move |menu, window, cx| {
                                    let menu = crate::ui::fit_menu_to_window(menu, window);
                                    append_object_items(menu, folder_root.clone(), &folder_id, false, window, cx)
                                })
                                .into_any_element();
                        }

                        // An index, constraint, foreign key or trigger: Open, its name and its definition.
                        if let NavigatorNodeId::TableItem { .. } = &row_id {
                            let definition = this
                                .navigator
                                .table_item(&row_id)
                                .and_then(|item| item.definition.clone())
                                .filter(|definition| !definition.is_empty());
                            let (item_root, item_row) = (menu_root.clone(), row.clone());
                            return base
                                .context_menu(move |menu, window, cx| {
                                    let (open_root, open_row) = (item_root.clone(), item_row.clone());
                                    let menu = menu.item(PopupMenuItem::new(t!("sidebar.open")).icon(menu_icon(Lucide::FolderOpen)).on_click(move |_, _, app| {
                                        let _ = open_root.update(app, |this, cx| this.handle_navigator_open(&open_row, cx));
                                    }));
                                    let menu = sidebar_names::append_copy_name_items(
                                        menu.separator(),
                                        item_root.clone(),
                                        &item_row.id,
                                        &[NameStyle::Plain],
                                    );
                                    let menu = match definition.clone() {
                                        Some(definition) => menu.item(
                                            PopupMenuItem::element(move |_, _| {
                                                div().debug_selector(|| "sidebar-menu-copy-definition".to_string()).child(t!("sidebar.copy_definition"))
                                            })
                                            .icon(menu_icon(SidebarGlyph::Copy))
                                            .on_click(move |_, _, app| {
                                                app.write_to_clipboard(gpui::ClipboardItem::new_string(definition.clone()));
                                            }),
                                        ),
                                        None => menu,
                                    };
                                    // A partition: Detach, Attach, Create, Drop, ... (what its dialect offers).
                                    append_object_items(menu, item_root.clone(), &item_row.id, true, window, cx)
                                })
                                .into_any_element();
                        }

                        // A column: its name.
                        if let NavigatorNodeId::Column { .. } = &row_id {
                            let (copy_root, copy_id) = (menu_root.clone(), row_id.clone());
                            return base
                                .context_menu(move |menu, window, cx| {
                                    let menu = crate::ui::fit_menu_to_window(menu, window);
                                    let menu = sidebar_names::append_copy_name_items(
                                        menu,
                                        copy_root.clone(),
                                        &copy_id,
                                        &[NameStyle::Plain, NameStyle::Qualified],
                                    );
                                    // Rename and Drop of a column of a table.
                                    append_object_items(menu, copy_root.clone(), &copy_id, true, window, cx)
                                })
                                .into_any_element();
                        }

                        if !matches!(
                            row_id,
                            NavigatorNodeId::Connection { .. }
                                | NavigatorNodeId::Object { .. }
                                | NavigatorNodeId::Database { .. }
                                | NavigatorNodeId::Schema { .. }
                                | NavigatorNodeId::Provider { .. }
                        ) {
                            return base.into_any_element();
                        }

                        if !matches!(row_id, NavigatorNodeId::Connection { .. }) {
                            let query_id = row_id.clone();
                            let query_root = menu_root.clone();
                            // 'static builder: clone owned captures per call.
                            let new_query_item = move || {
                                let query_root = query_root.clone();
                                let query_id = query_id.clone();
                                PopupMenuItem::new(t!("titlebar.new_query"))
                                    .icon(menu_icon(Lucide::SquareTerminal))
                                    .disabled(!can_query)
                                    .on_click(move |_, _, app| {
                                        let _ = query_root.update(app, |this, cx| {
                                            let id = query_id.clone();
                                            if this.navigator.action_target(&id).is_some()
                                                && this
                                                    .navigator
                                                    .available_actions(&id, false)
                                                    .contains(&NavigatorAction::NewQuery)
                                            {
                                                this.new_query_for_sidebar_node(&id, cx);
                                            }
                                        });
                                    })
                            };
                            if let NavigatorNodeId::Object { .. } = &row_id {
                                let row_for_open = row.clone();
                                let row_for_copy = row.clone();
                                let (ask_root, ask_id) = (menu_root.clone(), row_id.clone());
                                // A materialized view or a sequence also has a definition to read.
                                let view_source = matches!(
                                    object_kind,
                                    Some(KindOfObject::MaterializedView | KindOfObject::Sequence)
                                )
                                    .then(|| (menu_root.clone(), row.clone()));
                                return base
                                    .on_action(cx.listener(
                                        move |this, _: &OpenNavigatorNode, _, cx| {
                                            this.handle_navigator_open(&row_for_open, cx);
                                        },
                                    ))
                                    .on_action(cx.listener(
                                        move |this, _: &CopyNavigatorSql, _, cx| {
                                            this.copy_navigator_sql(&row_for_copy, cx);
                                        },
                                    ))
                                    .context_menu(move |menu, window, cx| {
                                        let menu = crate::ui::fit_menu_to_window(menu, window);
                                        let (ask_root, ask_id) = (ask_root.clone(), ask_id.clone());
                                        let menu = super::sidebar_pins::pin_menu_head(
                                            menu, &ask_root, &ask_id, cx,
                                        );
                                        let menu = menu
                                            .menu_with_icon(t!("sidebar.open"), menu_icon(Lucide::FolderOpen), Box::new(OpenNavigatorNode))
                                            .menu_with_icon(t!("sidebar.copy_sql"), menu_icon(SidebarGlyph::Copy), Box::new(CopyNavigatorSql));
                                        let menu = match view_source.clone() {
                                            Some((source_root, source_row)) => menu.item(
                                                PopupMenuItem::new(t!("sidebar.view_source")).icon(menu_icon(Lucide::FileCode)).on_click(
                                                    move |_, _, app| {
                                                        let _ = source_root.update(app, |this, cx| {
                                                            this.open_schema_object_source(
                                                                &source_row.id,
                                                                &source_row.label,
                                                                cx,
                                                            );
                                                        });
                                                    },
                                                ),
                                            ),
                                            None => menu,
                                        };
                                        let menu = menu
                                            .separator()
                                            .item(new_query_item())
                                            .item(
                                                PopupMenuItem::new(
                                                    t!("sidebar.ask_assistant_about_table"),
                                                )
                                                .icon(menu_icon(Lucide::Sparkles))
                                                .on_click({
                                                    let (ask_root, ask_id) = (ask_root.clone(), ask_id.clone());
                                                    move |_, window, app| {
                                                        let _ = ask_root.update(app, |this, cx| {
                                                            this.assistant_table_ask(
                                                                &ask_id, window, cx,
                                                            )
                                                        });
                                                    }
                                                }),
                                            );
                                        let menu = sidebar_names::append_copy_name_items(
                                            menu.separator(),
                                            ask_root.clone(),
                                            &ask_id,
                                            &[NameStyle::Plain, NameStyle::Qualified],
                                        );
                                        append_object_items(menu, ask_root, &ask_id, true, window, cx)
                                    })
                                    .into_any_element();
                            }
                            if let NavigatorNodeId::Provider { .. } = &row_id {
                                // Redis database / namespace / key rows.
                                if let Some(target) = this.redis_node_target(&row_id) {
                                    let target_root = menu_root.clone();
                                    let pin_id = row_id.clone();
                                    return base
                                        .context_menu(move |menu, _, cx| {
                                            let menu = super::sidebar_pins::pin_menu_head(
                                                menu, &target_root, &pin_id, cx,
                                            );
                                            super::redis::build_redis_node_menu(
                                                menu,
                                                target_root.clone(),
                                                target.clone(),
                                            )
                                        })
                                        .into_any_element();
                                }
                                // NATS groups, streams, buckets, stores and the server.
                                if let Some(node) = this.nats_node(&row_id) {
                                    let target_root = menu_root.clone();
                                    let pin_id = row_id.clone();
                                    return base
                                        .context_menu(move |menu, _, cx| {
                                            let menu = super::sidebar_pins::pin_menu_head(menu, &target_root, &pin_id, cx);
                                            super::nats::build_nats_node_menu(menu, target_root.clone(), node.clone())
                                        })
                                        .into_any_element();
                                }
                                // MongoDB database / collection rows: context menu
                                // with admin actions gated on driver capabilities.
                                if let Some((connection, database, aggregate_id)) =
                                    this.saved_aggregation_target(&row_id)
                                {
                                    let menu_root = menu_root.clone();
                                    return base
                                        .context_menu(move |menu, _, _| {
                                            super::aggregate::saved::build_saved_aggregate_menu(
                                                menu,
                                                menu_root.clone(),
                                                connection.clone(),
                                                database.clone(),
                                                aggregate_id.clone(),
                                            )
                                        })
                                        .into_any_element();
                                }
                                // An index of a collection, or the folder that lists them.
                                if let Some(target) = this.mongo_index_target(&row_id) {
                                    let target_root = menu_root.clone();
                                    return base
                                        .context_menu(move |menu, _, _| {
                                            super::mongo_index_tree::build_mongo_index_menu(menu, target_root.clone(), target.clone())
                                        })
                                        .into_any_element();
                                }
                                if provider_kind == Some(mongo_index_tree::FOLDER_KIND) {
                                    if let Some(node) = this.navigator.provider_node(&row_id) {
                                        let text = |key: &str| node.payload.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
                                        let (connection, database, collection) = (row_connection_id(&row_id).unwrap_or_default().to_owned(), text("database"), text("collection"));
                                        let folder_root = menu_root.clone();
                                        return base
                                            .context_menu(move |menu, _, _| {
                                                super::mongo_index_tree::build_mongo_index_folder_menu(menu, folder_root.clone(), connection.clone(), database.clone(), collection.clone())
                                            })
                                            .into_any_element();
                                    }
                                }
                                // A GridFS bucket: Open, Upload…, Refresh, Copy Name.
                                if let Some(target) = this.gridfs_bucket_target(&row_id) {
                                    let target_root = menu_root.clone();
                                    let pin_id = row_id.clone();
                                    return base
                                        .context_menu(move |menu, _, cx| {
                                            let menu = super::sidebar_pins::pin_menu_head(
                                                menu, &target_root, &pin_id, cx,
                                            );
                                            super::gridfs::build_bucket_menu(menu, target_root.clone(), target.clone())
                                        })
                                        .into_any_element();
                                }
                                if let Some(target) = this.mongo_node_target(&row_id) {
                                    let target_root = menu_root.clone();
                                    let pin_id = row_id.clone();
                                    return base
                                        .context_menu(move |menu, _, cx| {
                                            let menu = super::sidebar_pins::pin_menu_head(
                                                menu, &target_root, &pin_id, cx,
                                            );
                                            let menu = super::mongo_admin_view::build_mongo_node_menu(
                                                menu,
                                                target_root.clone(),
                                                target.clone(),
                                                cx,
                                            );
                                            // "Copy Name" is the menu's own entry.
                                            let menu = sidebar_names::append_copy_name_items(
                                                menu,
                                                target_root.clone(),
                                                &target.id,
                                                &[NameStyle::Qualified],
                                            );
                                            super::bookmarks::append_bookmark_item(menu, target_root.clone(), &target.id, cx)
                                        })
                                        .into_any_element();
                                }
                                if !can_open && !can_query {
                                    return base.into_any_element();
                                }
                                let open_id = row_id.clone();
                                let open_root = menu_root.clone();
                                return base
                                    .context_menu(move |menu, _, cx| {
                                        let open_id = open_id.clone();
                                        let open_root = open_root.clone();
                                        let mut built =
                                            super::sidebar_pins::pin_menu_head(menu, &open_root, &open_id, cx);
                                        if can_open {
                                            built =
                                                built.item(PopupMenuItem::new(t!("sidebar.open")).icon(menu_icon(Lucide::FolderOpen)).on_click(
                                                    move |_, _, app| {
                                                        let _ =
                                                            open_root.update(app, |this, cx| {
                                                                let id = open_id.clone();
                                                                if let Some(index) = this
                                                                    .navigator
                                                                    .visible_index(&id)
                                                                {
                                                                    if let Some(live) = this
                                                                        .navigator
                                                                        .visible_row_at(index)
                                                                    {
                                                                        this.handle_navigator_click(
                                                                        &live, cx,
                                                                    );
                                                                    }
                                                                }
                                                            });
                                                    },
                                                ));
                                        }
                                        built.item(new_query_item())
                                    })
                                    .into_any_element();
                            }
                            let diagram_id = this.diagram_node_supported(&row_id).then(|| row_id.clone());
                            let diagram_root = menu_root.clone();
                            let object_id = row_id.clone();
                            // A database of a server with several: a connection of another user to it.
                            let another_user = match &row_id {
                                NavigatorNodeId::Database { connection, database }
                                    if this.navigator.connection(connection).is_some_and(|saved| {
                                        !saved.disabled
                                            && crate::settings::connection::supports_database_scope(saved.kind)
                                    }) =>
                                {
                                    Some((menu_root.clone(), connection.clone(), database.clone()))
                                }
                                _ => None,
                            };
                            return base
                                .context_menu(move |menu, window, cx| {
                                    let menu = crate::ui::fit_menu_to_window(menu, window);
                                    let menu = super::sidebar_pins::pin_menu_head(
                                        menu, &diagram_root, &object_id, cx,
                                    );
                                    let menu = menu.item(new_query_item());
                                    let menu = match diagram_id.clone() {
                                        Some(id) => {
                                            let root = diagram_root.clone();
                                            menu.item(PopupMenuItem::new(t!("sidebar.view_diagram")).icon(menu_icon(Lucide::Network)).on_click(move |_, _, app| {
                                                let _ = root.update(app, |this, cx| {
                                                    this.open_diagram_for_node(&id, cx);
                                                });
                                            }))
                                        }
                                        None => menu,
                                    };
                                    let menu = match diagram_id.clone() {
                                        Some(id) => {
                                            let root = diagram_root.clone();
                                            menu.item(PopupMenuItem::new(t!("diagram.menu_new")).icon(menu_icon(Lucide::CirclePlus)).on_click(move |_, window, app| {
                                                let _ = root.update(app, |this, cx| {
                                                    this.open_new_diagram_for_node(&id, window, cx);
                                                });
                                            }))
                                        }
                                        None => menu,
                                    };
                                    let menu = match another_user.clone() {
                                        Some((root, connection, database)) => {
                                            menu.item(super::mongo_admin_view::entry_item(
                                                super::mongo_admin_view::Entry {
                                                    selector: "database-menu-another-user",
                                                    label: t!("sidebar.connect_as_another_user"),
                                                    icon: Icon::empty().path("icons/key-round.svg").size(px(12.0)),
                                                    disabled: None,
                                                    destructive: false,
                                                },
                                                move |window, app| {
                                                    let _ = root.update(app, |this, cx| {
                                                        this.connect_as_another_user(&connection, &database, window, cx);
                                                    });
                                                },
                                            ))
                                        }
                                        None => menu,
                                    };
                                    let menu = sidebar_names::append_copy_name_items(
                                        menu.separator(),
                                        diagram_root.clone(),
                                        &object_id,
                                        &[NameStyle::Plain, NameStyle::Qualified],
                                    );
                                    let menu = append_object_items(menu, diagram_root.clone(), &object_id, true, window, cx);
                                    super::folder_filter::append_filter_items(menu, diagram_root.clone(), &object_id, true, cx)
                                })
                                .into_any_element();
                        }
                        let NavigatorNodeId::Connection { connection } = &row_id else {
                            return base.into_any_element();
                        };
                        let connection_id = connection.clone();
                        // Pin/hide/copy-config/export-config left this menu for the
                        // sidebar Import/Export toolbar and settings menu; the
                        // approved connection menu owns the rest (see
                        // connection_menu_view::build_connection_menu).
                        let can_connect = this.navigator.supports_action(
                            &row_id,
                            connected,
                            NavigatorAction::Connect,
                        );
                        let can_refresh = this.navigator.supports_action(
                            &row_id,
                            connected,
                            NavigatorAction::Refresh,
                        );
                        let row_for_refresh = row_for_disclosure.clone();
                        let row_for_connect = row_for_disclosure.clone();
                        let connection_for_disconnect = connection_id.clone();
                        let connection_for_pin = connection_id.clone();
                        let connection_for_copy = connection_id.clone();
                        let connection_for_edit = connection_id.clone();
                        let connection_for_delete = connection_id.clone();
                        let base = base
                            .on_action(cx.listener(move |this, _: &ConnectConnection, _, cx| {
                                let NavigatorNodeId::Connection { connection } =
                                    &row_for_connect.id
                                else {
                                    return;
                                };
                                if this.navigator.supports_action(
                                    &row_for_connect.id,
                                    matches!(
                                        this.sessions.status(connection),
                                        ConnectionStatus::Connected
                                    ),
                                    NavigatorAction::Connect,
                                ) {
                                    if let Some(row) = this
                                        .navigator
                                        .visible_index(&row_for_connect.id)
                                        .and_then(|index| this.navigator.visible_row_at(index))
                                    {
                                        this.handle_navigator_click(&row, cx);
                                    }
                                }
                            }))
                            .on_action(cx.listener(move |this, _: &DisconnectConnection, window, cx| {
                                let id = NavigatorNodeId::Connection {
                                    connection: connection_for_disconnect.clone(),
                                };
                                if this.navigator.supports_action(
                                    &id,
                                    matches!(
                                        this.sessions.status(&connection_for_disconnect),
                                        ConnectionStatus::Connected
                                    ),
                                    NavigatorAction::Disconnect,
                                ) {
                                    this.request_disconnect(&connection_for_disconnect, window, cx);
                                }
                            }))
                            .on_action(cx.listener(move |this, _: &RefreshConnection, _, cx| {
                                let NavigatorNodeId::Connection { connection } =
                                    &row_for_refresh.id
                                else {
                                    return;
                                };
                                if this.navigator.supports_action(
                                    &row_for_refresh.id,
                                    matches!(
                                        this.sessions.status(connection),
                                        ConnectionStatus::Connected
                                    ),
                                    NavigatorAction::Refresh,
                                ) {
                                    if let Some(row) = this
                                        .navigator
                                        .visible_index(&row_for_refresh.id)
                                        .and_then(|index| this.navigator.visible_row_at(index))
                                    {
                                        this.refresh_connection(&row, cx);
                                    }
                                }
                            }))
                            .on_action(cx.listener(move |this, _: &TogglePinConnection, _, cx| {
                                this.toggle_connection_pin(&connection_for_pin, cx);
                            }))
                            .on_action(cx.listener(move |this, _: &CopyConnectionString, _, cx| {
                                this.copy_connection_string(&connection_for_copy, cx);
                            }))
                            .on_action(cx.listener(move |this, _: &EditConnection, window, cx| {
                                let saved = this
                                    .saved_connections
                                    .iter()
                                    .find(|connection| connection.matches_id(&connection_for_edit))
                                    .cloned();
                                this.open_connection_dialog(saved, window, cx);
                            }))
                            .on_action(cx.listener(
                                move |this, _: &DeleteConnection, window, cx| {
                                    let id = NavigatorNodeId::Connection {
                                        connection: connection_for_delete.clone(),
                                    };
                                    if this.navigator.action_target(&id).is_none() {
                                        return;
                                    }
                                    if this.navigator.connection_multi_mode()
                                        && this.navigator.selected_ids().contains(&id)
                                    {
                                        this.confirm_delete_selected_connections(window, cx);
                                    } else {
                                        this.delete_connection_with_confirmation(
                                            connection_for_delete.clone(),
                                            window,
                                            cx,
                                        );
                                    }
                                },
                            ));
                        base.context_menu(move |menu, window, cx| {
                            let menu = crate::ui::fit_menu_to_window(menu, window);
                            let batch = menu_root
                                .update(cx, |this, _| {
                                    let id = NavigatorNodeId::Connection {
                                        connection: connection_id.clone(),
                                    };
                                    if this.navigator.selected_ids().contains(&id) {
                                        this.selected_sidebar_connection_ids().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or_default();
                            if let Some(ids) = batch {
                                return sidebar_batch_ui::append_selected_connection_menu(
                                    menu,
                                    menu_root.clone(),
                                    ids,
                                    window,
                                    cx,
                                );
                            }
                            // Approved connection menu (see connection_menu_view):
                            // extra legacy actions stay in the Import/Export
                            // toolbar and settings menu, never in this menu.
                            let live = menu_root
                                .update(cx, |this, _| {
                                    let id = NavigatorNodeId::Connection {
                                        connection: connection_id.clone(),
                                    };
                                    let status = this.sessions.status(&connection_id);
                                    (
                                        matches!(status, ConnectionStatus::Connected),
                                        matches!(status, ConnectionStatus::Connecting),
                                        this.navigator.supports_action(
                                            &id,
                                            connected,
                                            NavigatorAction::Connect,
                                        ),
                                        this.navigator.supports_action(
                                            &id,
                                            connected,
                                            NavigatorAction::Disconnect,
                                        ),
                                        this.navigator.supports_action(
                                            &id,
                                            connected,
                                            NavigatorAction::Refresh,
                                        ),
                                        this.navigator.supports_action(
                                            &id,
                                            connected,
                                            NavigatorAction::NewQuery,
                                        ) && (!matches!(status, ConnectionStatus::Connected)
                                            || this.saved_connections.iter().find(|saved| saved.matches_id(&connection_id))
                                                .is_none_or(|saved| saved.kind != ConnectionKind::Mongodb)
                                            || this.mongo_supports_script(&connection_id)),
                                    )
                                })
                                .unwrap_or((
                                    connected,
                                    false,
                                    can_connect,
                                    false,
                                    can_refresh,
                                    can_query,
                                ));
                            connection_menu_view::build_connection_menu(
                                menu,
                                menu_root.clone(),
                                connection_id.clone(),
                                live.0,
                                live.1,
                                live.2,
                                live.3,
                                live.4,
                                live.5,
                                window,
                                cx,
                            )
                        })
                        .into_any_element()
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .min_h_0()
        .track_scroll(&self.sidebar.scroll);

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::sidebar())
            .track_focus(&self.sidebar.focus)
            // A `.sql` file dragged in from the OS runs on the row it is dropped on (the container listens, not the rows).
            .on_drag_move(cx.listener(|this, event: &gpui::DragMoveEvent<gpui::ExternalPaths>, _, cx| this.file_drag_over_navigator(event, cx)))
            .on_file_drop_exit(cx.listener(|this, _, _, cx| this.file_drag_left(cx)))
            .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, window, cx| this.drop_files_on_navigator(paths, window, cx)))
            // Scopes the sidebar Cmd-C/Cmd-E/F5 bindings: editor and grid
            // inputs never match this context, so text-input Cmd-C is safe.
            .key_context("sidebar")
            // Selection-aware keyboard paths for the connection menu
            // shortcuts. The exact-handle focus gate keeps text inputs inside
            // the sidebar (search, dialogs) from being hijacked; menu clicks
            // use captured ids instead, so right-clicking a non-selected row
            // still acts on that row.
            .on_action(cx.listener(|this, _: &CopyConnectionName, window, cx| {
                if !this.sidebar.focus.is_focused(window) {
                    return;
                }
                // Tables and views of a SQL connection are remembered for a Paste (their qualified names go to the clipboard too).
                let rows = this.tree_copy_selection();
                if this.copy_tree_objects(&rows, cx) {
                    return;
                }
                let selection = this.navigator.selection_in_visible_order();
                if selection.len() > 1 {
                    // One name per line.
                    this.copy_navigator_names(&selection, NameStyle::Plain, cx);
                    return;
                }
                match this.navigator.selected().cloned() {
                    Some(NavigatorNodeId::Connection { connection }) => {
                        this.copy_connection_name(&connection, cx);
                    }
                    // Any other row (MongoDB, Redis, tables, columns, ...) copies its own name.
                    Some(id) => {
                        this.copy_navigator_names(&[id], NameStyle::Plain, cx);
                    }
                    None => {}
                }
            }))
            .on_action(cx.listener(|this, _: &CopyNavigatorQualifiedName, window, cx| {
                if !this.sidebar.focus.is_focused(window) {
                    cx.propagate();
                    return;
                }
                let mut selection = this.navigator.selection_in_visible_order();
                if selection.is_empty() {
                    selection.extend(this.navigator.selected().cloned());
                }
                this.copy_navigator_names(&selection, NameStyle::Qualified, cx);
            }))
            .on_action(cx.listener(|this, _: &PasteNavigatorSelection, window, cx| {
                if !this.sidebar.focus.is_focused(window) {
                    cx.propagate();
                    return;
                }
                if let Some(id) = this.navigator.selected().cloned() {
                    this.paste_tree_objects(&id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RenameNavigatorSelection, window, cx| {
                if !this.sidebar.focus.is_focused(window) {
                    cx.propagate();
                    return;
                }
                this.rename_selected_sidebar_node(window, cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteNavigatorSelection, window, cx| {
                if !this.sidebar.focus.is_focused(window) {
                    cx.propagate();
                    return;
                }
                this.delete_selected_sidebar_node(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NavigatorBackspace, window, cx| {
                if !this.sidebar.focus.is_focused(window) {
                    cx.propagate();
                    return;
                }
                if !this.typeahead_backspace(cx) {
                    this.delete_selected_sidebar_node(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenNavigatorSelection, window, cx| {
                if !this.sidebar.focus.is_focused(window) {
                    cx.propagate();
                    return;
                }
                this.open_selected_sidebar_node(cx);
            }))
            .on_action(cx.listener(|this, _: &EditConnection, window, cx| {
                if !this.sidebar.focus.is_focused(window) {
                    return;
                }
                if let Some(NavigatorNodeId::Connection { connection }) =
                    this.navigator.selected().cloned()
                {
                    let saved = this
                        .saved_connections
                        .iter()
                        .find(|saved| saved.matches_id(&connection))
                        .cloned();
                    this.open_connection_dialog(saved, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RefreshConnection, window, cx| {
                if !this.sidebar.focus.is_focused(window) {
                    return;
                }
                let Some(NavigatorNodeId::Connection { connection }) =
                    this.navigator.selected().cloned()
                else {
                    return;
                };
                let id = NavigatorNodeId::Connection {
                    connection: connection.clone(),
                };
                if !this.navigator.supports_action(
                    &id,
                    matches!(
                        this.sessions.status(&connection),
                        ConnectionStatus::Connected
                    ),
                    NavigatorAction::Refresh,
                ) {
                    return;
                }
                if let Some(row) = this
                    .navigator
                    .visible_index(&id)
                    .and_then(|index| this.navigator.visible_row_at(index))
                {
                    this.refresh_connection(&row, cx);
                }
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if this.handle_sidebar_key(event, window, cx) {
                    cx.stop_propagation();
                }
            }))
            // A press on the tree (a click, a right click, the start of a drag) drops the pointer's card, shown or to come.
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.close_hover_preview(cx)))
            .on_mouse_move(cx.listener(|this, _, _, cx| this.move_over_quick_preview_rows(cx)))
            .child(toolbar_transfer)
            .child(search_bar)
            .children(
                self.sidebar
                    .error
                    .iter()
                    .map(|error| (error, theme::danger()))
                    .chain(
                        self.sidebar
                            .locate_error
                            .iter()
                            .filter(|_| !self.sidebar.locate_quiet)
                            .map(|error| (error, theme::danger())),
                    )
                    .chain(
                        self.sidebar
                            .notice
                            .iter()
                            .map(|notice| (notice, theme::text_muted())),
                    )
                    .chain(
                        self.remote_truncated_notice()
                            .iter()
                            .map(|notice| (notice, theme::text_muted())),
                    )
                    .chain(
                        self.remote_unsearched_notice()
                            .iter()
                            .map(|notice| (notice, theme::text_muted())),
                    )
                    .map(|(text, color)| {
                        div()
                            .debug_selector(|| format!("sidebar-line-{text}"))
                            .px(px(10.0))
                            .py(px(4.0))
                            .text_size(px(11.0))
                            .text_color(color)
                            .child(text.clone())
                    }),
            )
            .child(if connected_only_empty {
                div()
                    .debug_selector(|| "sidebar-no-active".into())
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(24.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::text_muted())
                            .child(t!("sidebar.no_active_connections")),
                    )
                    .child(
                        Button::new("sidebar-show-all-connections")
                            .debug_selector(|| "sidebar-show-all-connections".into())
                            .small()
                            .label(t!("sidebar.show_all_connections"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let mut options = this.navigator.search_options().clone();
                                options.connected_only = false;
                                this.update_sidebar_search(options, cx);
                            })),
                    )
                    .into_any_element()
            } else {
                list.into_any_element()
            })
            .into_any_element()
    }

    pub(super) fn apply_navigator_load(
        &mut self,
        request: &LoadRequest,
        generation: u64,
        children: Result<Vec<navigator::LoadedChild>, String>,
        cx: &mut Context<Self>,
    ) {
        self.unwatch_load(request, generation);
        let children = children.map_err(|error| crate::sessions::redact_secrets(&error));
        if let Err(error) = &children {
            // A listing that lost its session reconnects and loads again, once: the node keeps loading.
            if self.retry_load_after_loss(request, error, cx) {
                return;
            }
            self.report_error(Area::Navigator, Some(&request.connection_id()), error);
            self.note_navigator_connection_lost(&request.connection_id(), error);
        } else {
            self.load_succeeded(request);
        }
        self.navigator.apply_load(request, generation, children);
        self.navigator_ui.generation = self.navigator.generation();
        self.continue_sidebar_locate(cx);
        self.pump_remote_search(cx);
        self.refresh_goto_object(cx);
        self.continue_tree_restore(&request.connection_id(), cx);
        self.continue_schema_diagrams(cx);
        self.completion_node_loaded(&request.parent_id(), cx);
        self.assistant_mention_loaded(true, cx);
    }

    /// Starts the timer of the load of `request`: past [`LOAD_TIMEOUT`] its node fails with a message, and a Retry on its row.
    pub(super) fn watch_load(&mut self, request: &LoadRequest, generation: u64, cx: &mut Context<Self>) {
        let waiting = request.clone();
        let task = super::stuck::watchdog(cx, super::stuck::LOAD_TIMEOUT, move |this: &mut Self, cx| this.load_timed_out(&waiting, generation, cx));
        self.navigator_ui.load_watchdogs.insert(request.parent_id(), (generation, task));
    }

    /// The load landed (or failed): its timer goes. A late answer of an older generation leaves the newer one's timer alone.
    fn unwatch_load(&mut self, request: &LoadRequest, generation: u64) {
        let parent = request.parent_id();
        if self.navigator_ui.load_watchdogs.get(&parent).is_some_and(|(watched, _)| *watched == generation) {
            self.navigator_ui.load_watchdogs.remove(&parent);
        }
    }

    fn load_timed_out(&mut self, request: &LoadRequest, generation: u64, cx: &mut Context<Self>) {
        self.unwatch_load(request, generation);
        let parent = request.parent_id();
        // Only the load this timer was started for, and only while it is out (a refresh or a retry made a newer one).
        if self.navigator.node_load_generation(&parent) != Some(generation) || self.navigator.load_state(&parent) != Some(&crate::navigator::NodeLoadState::Loading) {
            return;
        }
        let message = t!("sidebar.load_timed_out", seconds = super::stuck::LOAD_TIMEOUT.as_secs()).into_owned();
        self.report_error(Area::Navigator, Some(&request.connection_id()), &message);
        if matches!(request, LoadRequest::Provider { .. }) {
            self.navigator.apply_provider_page(request, generation, Err(message));
            self.navigator_ui.generation = self.navigator.generation();
            self.pump_remote_search(cx);
            self.assistant_mention_loaded(false, cx);
            cx.notify();
        } else {
            self.apply_navigator_load(request, generation, Err(message), cx);
            cx.notify();
        }
    }

    /// Loads one level of a driver session's catalog: the typed SQL tree for
    /// SQL kinds, provider nodes for the rest (MongoDB).
    pub(super) fn dispatch_provider_load(&mut self, request: LoadRequest, cx: &mut Context<Self>) {
        if self.scenario_ui.service.is_some() {
            return;
        }
        if !matches!(request, LoadRequest::Provider { .. }) {
            self.dispatch_sql_driver_load(request, cx);
            return;
        }
        let connection = request.connection_id();
        let generation = match self.navigator.load_generation(&request) {
            Some(generation) => generation,
            None => return,
        };
        // Collections list their saved aggregations from local storage, and their Indexes folder.
        if let Some(page) = self.local_aggregation_page(&request) {
            self.navigator.apply_provider_page(&request, generation, Ok(page));
            self.navigator_ui.generation = self.navigator.generation();
            cx.notify();
            return;
        }
        // An Indexes folder lists the collection's indexes from the server.
        if self.load_mongo_index_folder(&request, generation, cx) {
            return;
        }
        let Some(session) = self.driver_runtime.sessions.get(&connection).cloned() else {
            self.report_error(Area::Navigator, Some(&connection), "driver session is not connected");
            self.navigator.apply_provider_page(
                &request,
                generation,
                Err("driver session is not connected".into()),
            );
            self.navigator_ui.generation = self.navigator.generation();
            self.pump_remote_search(cx);
            cx.notify();
            return;
        };
        let driver_request = navigator_request_from_load(&request);
        self.watch_load(&request, generation, cx);
        let task = cx.background_executor().spawn(async move {
            smol::unblock(move || list_driver_nav_nodes(&session, &driver_request)).await
        });
        let task = cx.spawn(async move |this, cx| {
            let result = task.await.map_err(|error| error.to_string());
            let _ = this.update(cx, |this, cx| {
                this.unwatch_load(&request, generation);
                let loaded = result.is_ok();
                if let Err(error) = &result {
                    if this.retry_load_after_loss(&request, error, cx) {
                        return;
                    }
                    this.report_error(Area::Navigator, Some(&request.connection_id()), error);
                    this.note_navigator_connection_lost(&request.connection_id(), error);
                } else {
                    this.load_succeeded(&request);
                }
                this.navigator.apply_provider_page(
                    &request,
                    generation,
                    result.map_err(|error| crate::sessions::redact_secrets(&error)),
                );
                this.navigator_ui.generation = this.navigator.generation();
                if loaded {
                    this.after_provider_collections_loaded(&request, cx);
                }
                this.continue_sidebar_locate(cx);
                this.completion_node_loaded(&request.parent_id(), cx);
                this.assistant_mention_loaded(loaded, cx);
                // A remote search waits on these loads too.
                this.pump_remote_search(cx);
                this.refresh_goto_object(cx);
                this.continue_tree_restore(&request.connection_id(), cx);
                cx.notify();
            });
        });
        task.detach();
    }

    /// Loads one level of a SQL driver's catalog into the typed SQL tree. The session lock is taken per driver call on
    /// a blocking thread (never the UI thread), and the driver answers from its
    /// own metadata connection, so a running query does not delay it.
    fn dispatch_sql_driver_load(&mut self, request: LoadRequest, cx: &mut Context<Self>) {
        let connection = request.connection_id();
        let Some(generation) = self.navigator.load_generation(&request) else {
            return;
        };
        // The extensions of a PostgreSQL schema are read from its catalog (the driver has no kind for them), and so are the
        // partitions of a table.
        if self.dispatch_extensions_load(&request, generation, cx) || self.dispatch_partitions_load(&request, generation, cx) {
            return;
        }
        if let LoadRequest::TableFolder { database, schema, object, .. } = &request {
            // Indexes, constraints, foreign keys and triggers: what the Properties view describes,
            // once per table for all of its folders (`FolderDescribes`).
            if !self.driver_describes_tables(&connection) {
                self.apply_navigator_load(&request, generation, Ok(Vec::new()), cx);
                cx.notify();
                return;
            }
            let key = PropertiesKey {
                connection: connection.clone(),
                database: database.clone(),
                schema: schema.clone(),
                object: object.clone(),
                session: self.driver_runtime.connection_ids.get(&connection).copied().unwrap_or(0),
            };
            match self.table_folder_describes.join(&key, request.clone(), generation) {
                FolderJoin::Ready(properties) => {
                    let children = navigator::sql_driver::table_folder_children(&request.parent_id(), &properties);
                    self.apply_navigator_load(&request, generation, Ok(children), cx);
                    cx.notify();
                }
                FolderJoin::Waiting => {}
                FolderJoin::Fetch => {
                    let described = key.clone();
                    self.describe_table(key, cx, move |this, result, cx| {
                        // The folders list indexes, keys, foreign keys and triggers only.
                        let shared = result.map(|properties| {
                            let TableProperties { keys, foreign_keys, indexes, triggers, .. } = properties;
                            std::rc::Rc::new(TableProperties { keys, foreign_keys, indexes, triggers, ..Default::default() })
                        });
                        for (waiting, generation) in this.table_folder_describes.finish(&described, shared.as_ref().ok().cloned()) {
                            let children = shared
                                .as_ref()
                                .map(|properties| navigator::sql_driver::table_folder_children(&waiting.parent_id(), properties))
                                .map_err(Clone::clone);
                            this.apply_navigator_load(&waiting, generation, children, cx);
                        }
                        cx.notify();
                    });
                }
            }
            return;
        }
        if matches!(request, LoadRequest::Columns { .. }) {
            if self.serve_columns_from_schema(&request, generation, cx) {
                return;
            }
            #[cfg(test)]
            {
                self.schema_columns.per_table_calls += 1;
            }
        }
        let Some(session) = self.driver_runtime.sessions.get(&connection).cloned() else {
            self.apply_navigator_load(
                &request,
                generation,
                Err("driver session is not connected".into()),
                cx,
            );
            cx.notify();
            return;
        };
        let filter = match request {
            LoadRequest::Objects { .. } => self.group_filter_for(&request),
            _ => None,
        };
        let supports_schemas = self.sql_supports_schemas(&connection);
        let Some(mut driver_request) =
            navigator::sql_driver::catalog_request(&request, supports_schemas, filter.as_deref())
        else {
            // A driver without a schema level: its one schema is the database.
            let children = match &request {
                LoadRequest::Schemas {
                    connection,
                    database,
                } => vec![navigator::sql_driver::implicit_schema(connection, database, self.schema_is_database_of(connection))],
                _ => Vec::new(),
            };
            self.apply_navigator_load(&request, generation, Ok(children), cx);
            cx.notify();
            return;
        };
        // PostgreSQL: the partitions of a partitioned table are listed under it, not among the tables.
        if matches!(request, LoadRequest::Objects { .. })
            && self.settings.navigation.partitions_under_table
            && self.saved_connections.iter().any(|saved| {
                saved.matches_id(&connection)
                    && saved.kind == crate::connections::ConnectionKind::Postgres
                    && !saved.has_quirk(engine_connect::preset::Quirk::NoPartitions)
            })
        {
            navigator::sql_driver::exclude_partitions(&mut driver_request);
        }
        let single_page = filter.is_some();
        self.watch_load(&request, generation, cx);
        let task = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                navigator::sql_driver::collect_pages(driver_request, single_page, |request| {
                    list_driver_nav_nodes(&session, request)
                })
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let children = result
                    .map(|nodes| navigator::sql_driver::catalog_children(&request, &nodes))
                    .map_err(|error| error.to_string());
                this.apply_navigator_load(&request, generation, children, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether the one schema of a driver without a schema level is named like its database (MySQL, MariaDB, ClickHouse, SQLite: a table
    /// is written under it). Firebird's tables are named alone: its schema has no name.
    pub(super) fn schema_is_database_of(&self, connection: &str) -> bool {
        self.saved_connections
            .iter()
            .find(|saved| saved.matches_id(connection))
            .is_none_or(|saved| saved.kind != crate::connections::ConnectionKind::Firebird)
    }

    /// Whether the SQL driver behind `connection` has a schema level
    /// (its advertised dialect; PostgreSQL's when it advertises none).
    pub(super) fn sql_supports_schemas(&self, connection: &str) -> bool {
        let Some(kind) = self
            .saved_connections
            .iter()
            .find(|saved| saved.matches_id(connection))
            .map(|saved| saved.kind)
        else {
            return false;
        };
        self.driver_capabilities(connection, kind.driver_id())
            .and_then(|capabilities| capabilities.sql_dialect.as_ref())
            .map_or(kind == crate::connections::ConnectionKind::Postgres, |dialect| {
                dialect.supports_schemas
            })
    }

    /// A navigator call said the driver session is gone (`*.not_connected`):
    /// the connection flips to its reconnect state, like a failed query does.
    /// The dead session is released by the next connect attempt.
    pub(super) fn note_navigator_connection_lost(&mut self, connection: &str, error: &str) {
        if !(crate::sessions::is_connection_lost_error(error)
            || self.tunnel_failure(connection).is_some())
            || !self.driver_runtime.sessions.contains_key(connection)
        {
            return;
        }
        if self.mark_connection_lost(connection) {
            self.sync_connected_ids();
        }
    }

    pub(super) fn refresh_connection(&mut self, row: &NavigatorRow, cx: &mut Context<Self>) {
        if self.scenario_ui.service.is_some() || self.navigator.action_target(&row.id).is_none() {
            return;
        }
        self.navigator.reset_node(&row.id);
        self.invalidate_table_properties(&row.id);
        self.handle_navigator_disclosure(row, cx);
    }

    pub(super) fn collapse_navigator(&mut self, cx: &mut Context<Self>) {
        self.navigator.collapse_all();
        self.notify_chrome(cx);
    }

    /// [`NavigatorState::preview_sql`] in the dialect of the row's database, which the tree does not know for Spanner.
    pub(super) fn preview_sql_of(&self, id: &NavigatorNodeId) -> Option<String> {
        if let NavigatorNodeId::Object { connection, schema, object, .. } = id {
            if self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == crate::connections::ConnectionKind::Spanner) {
                let table = crate::sql_table::qualified_table(self.sql_dialect_for_connection(connection)?, Some(schema), object).ok()?;
                return Some(format!("SELECT *\nFROM {table}\nLIMIT 200;"));
            }
        }
        self.navigator.preview_sql(id)
    }

    pub(super) fn copy_navigator_sql(&self, row: &NavigatorRow, cx: &mut Context<Self>) {
        let Some(sql) = self.preview_sql_of(&row.id) else {
            return;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(sql));
    }
}
