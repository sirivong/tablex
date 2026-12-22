//! Dashboards: a grid of widgets, each a saved read query with a view (number, line, bar, area, pie, table), shared filters,
//! auto refresh and export. "Dashboards" in the View menu and the command palette lists them (new, open, rename, duplicate,
//! delete) and each opens in a tab of its own. Not the Server Dashboard (`app::dashboard`: one live tab of a server's own counters).
//!
//! * `engine_connect::dashboard`: the file (one TOML per dashboard, `format = 1`, in a project folder or the app's data folder);
//! * `crate::user_dashboard`: the grid, the filter binding, the run schedule, the export (no window);
//! * `run`: the read guard, the sessions of a dashboard, the blocking read of one widget;
//! * `view`: the tab: runs, clock, drawing, moving and resizing, export;
//! * `editor`: the widget editor (with a preview) and the filters editor.
//!
//! **Reads only**, on every kind of connection (see `run`). **Never splices text into a query**: filters are typed values written
//! in as literals (see `crate::user_dashboard::bind`).

mod editor;
pub(in crate::app) mod run;
pub(in crate::app) mod view;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use engine_connect::dashboard::{Dashboard, Entry, Store, Widget};
use gpui::{Entity, SharedString, Subscription, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::select::{Select, SelectState};
use gpui_component::IndexPath;

use super::*;
use crate::connections::ConnectionKind;
pub(in crate::app) use view::UserDashboardView;

/// The views of the user dashboards' tabs.
#[derive(Default)]
pub(in crate::app) struct UserDashboardsUi {
    pub(in crate::app) views: HashMap<u64, Entity<UserDashboardView>>,
    /// Counts the detached tabs the widget editors' completion reads.
    next_detached: u64,
    /// What reads a widget in the tests.
    #[cfg(test)]
    pub(in crate::app) runner: Option<run::Runner>,
}

/// Where a dashboard lives.
#[derive(Clone)]
pub(in crate::app) struct Place {
    /// "General" or the project's name.
    pub(in crate::app) label: String,
    pub(in crate::app) store: Store,
    pub(in crate::app) project: Option<PathBuf>,
}

/// What a widget needs to run, resolved on the UI thread.
pub(in crate::app) struct WidgetContext {
    pub(in crate::app) connection: String,
    pub(in crate::app) kind: ConnectionKind,
    pub(in crate::app) language: run::Language,
    pub(in crate::app) spec: Result<super::structure_edit::apply::SessionSpec, String>,
    pub(in crate::app) read_only: bool,
}

impl UserDashboardsUi {
    /// The reader the tests put in place of the driver's.
    fn runner_override(&self) -> Option<run::Runner> {
        #[cfg(test)]
        return self.runner.clone();
        #[cfg(not(test))]
        None
    }
}

impl AppRoot {
    /// The folders dashboards are kept in: the app's own data, then each open project.
    pub(in crate::app) fn user_dashboard_places(&self) -> Vec<Place> {
        let mut places = Vec::new();
        if let Some(data) = crate::platform::app_data_dir() {
            places.push(Place { label: t!("user_dashboard.general").into_owned(), store: Store::general(&data), project: None });
        }
        for open in &self.projects.open {
            if open.project.is_ok() {
                places.push(Place { label: open.name(), store: Store::of_project(&open.root), project: Some(open.root.clone()) });
            }
        }
        places
    }

    /// The saved connection a widget's `connection` names: its id, or in a project the slug of one of its connections.
    fn user_dashboard_connection(&self, name: &str, project: Option<&Path>) -> Option<&crate::connections::SavedConnection> {
        if let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(name)) {
            return Some(saved);
        }
        let open = self.projects.open.iter().find(|open| Some(open.root.as_path()) == project)?;
        let record = &open.connections.iter().find(|connection| connection.slug == name)?.record;
        self.saved_connections.iter().find(|saved| saved.matches_id(&record.id))
    }

    /// The connection's session is going (Disconnect, a lost or replaced session): the dashboards drop their sessions of it.
    pub(in crate::app) fn user_dashboard_connection_released(&mut self, connection: &str, cx: &mut Context<Self>) {
        for view in self.user_dashboards.views.values() {
            view.read(cx).connection_released(connection);
        }
    }

    /// The id of the saved connection a widget file names.
    pub(in crate::app) fn user_dashboard_connection_id(&self, name: &str, project: Option<&Path>) -> Option<String> {
        self.user_dashboard_connection(name, project).map(|saved| saved.id.to_string())
    }

    /// What a widget file keeps as its connection: the slug in a project when the connection is one of the project's, else the id.
    pub(in crate::app) fn user_dashboard_connection_key(&self, connection: &str, project: Option<&Path>) -> String {
        let Some(open) = self.projects.open.iter().find(|open| Some(open.root.as_path()) == project) else { return connection.to_owned() };
        open.connections
            .iter()
            .find(|candidate| uuid::Uuid::parse_str(&candidate.record.id).is_ok_and(|id| self.saved_connections.iter().any(|saved| saved.id == id && saved.matches_id(connection))))
            .map_or_else(|| connection.to_owned(), |candidate| candidate.slug.clone())
    }

    /// Everything a run of `widget` needs from the app.
    pub(in crate::app) fn user_dashboard_context(&self, widget: &Widget, project: Option<&Path>) -> Result<WidgetContext, String> {
        let saved = self.user_dashboard_connection(&widget.connection, project).ok_or_else(|| t!("user_dashboard.connection_missing").into_owned())?;
        let id = saved.id.to_string();
        if saved.disabled {
            return Err(t!("user_dashboard.connection_missing").into_owned());
        }
        // NATS has no query language a widget could run.
        if saved.kind == ConnectionKind::Nats {
            return Err(t!("user_dashboard.no_nats").into_owned());
        }
        if !self.driver_runtime.sessions.contains_key(&id) && self.scenario_ui.service.is_none() {
            return Err(t!("user_dashboard.connection_closed").into_owned());
        }
        let capabilities = self.driver_capabilities(&id, saved.kind.driver_id());
        let (capability, why) = match saved.kind {
            ConnectionKind::Redis => (engine_driver_api::Capability::QueryRedisCommand, t!("user_dashboard.driver_too_old").into_owned()),
            ConnectionKind::Mongodb => (engine_driver_api::Capability::QueryMongoScript, t!("user_dashboard.driver_too_old").into_owned()),
            _ => (engine_driver_api::Capability::QuerySql, t!("user_dashboard.driver_too_old").into_owned()),
        };
        let read_only = capabilities.is_some_and(|capabilities| capabilities.has(engine_driver_api::Capability::QueryReadOnly));
        let dialect = super::explain::explain_dialect(saved.kind);
        let info = capabilities.and_then(|capabilities| capabilities.sql_dialect.as_ref());
        let lex = dialect.map_or_else(engine_driver_kit::sql::SqlLexOptions::postgres, |dialect| super::explain::lex_options(dialect, info, self.driver_runtime.server_versions.get(&id).copied()));
        Ok(WidgetContext {
            connection: id.clone(),
            kind: saved.kind,
            language: run::Language::of(saved.kind, lex),
            spec: self.secondary_session_spec_needing(saved, &id, capability, &why),
            read_only,
        })
    }

    /// Whether the dashboard's tab is the one its pane shows.
    pub(in crate::app) fn user_dashboard_shown(&self, tab_id: u64) -> bool {
        self.workspace.pane_of(tab_id).and_then(|pane| self.workspace.pane_active_tab(pane)).is_some_and(|tab| tab.id == tab_id)
    }

    /// The tab of the dashboard in `store`, when it is open.
    fn user_dashboard_tab(&self, store: &Store, slug: &str, cx: &gpui::App) -> Option<u64> {
        self.user_dashboards.views.iter().find(|(_, view)| view.read(cx).is_file(store, slug)).map(|(tab_id, _)| *tab_id)
    }

    /// Opens the dashboard `slug` of `place` in a tab (the one already open is shown).
    pub(in crate::app) fn open_user_dashboard(&mut self, place: &Place, slug: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.user_dashboard_tab(&place.store, slug, cx) {
            return self.activate_tab_ui(tab_id, cx);
        }
        let loaded = place.store.load(slug);
        let title = loaded.as_ref().map_or_else(|_| slug.to_owned(), |dashboard| if dashboard.name.trim().is_empty() { slug.to_owned() } else { dashboard.name.clone() });
        let tab_id = self.workspace.open_user_dashboard_tab(&title);
        let root = cx.entity().downgrade();
        let pool = Arc::new(run::Pool::default());
        let runner = self.user_dashboards.runner_override().unwrap_or_else(|| {
            let pool = Arc::clone(&pool);
            Arc::new(move |job| run::run_on_driver(&pool, job))
        });
        let (store, project, slug) = (place.store.clone(), place.project.clone(), slug.to_owned());
        let view = cx.new(|cx| UserDashboardView::new(root, tab_id, store, slug, project, loaded, runner, pool, window, cx));
        self.user_dashboards.views.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        // The first runs ask the app for connections: not while the app is being updated.
        cx.spawn(async move |_, cx| {
            view.update(cx, |view, cx| {
                view.refresh_all(cx);
                view.ensure_clock(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Makes a dashboard called `name` in `place` and opens it.
    pub(in crate::app) fn create_user_dashboard(&mut self, place: &Place, name: &str, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        let slug = place.store.create(&Dashboard::new(name)).map_err(|error| error.to_string())?;
        self.open_user_dashboard(place, &slug, window, cx);
        Ok(())
    }

    /// The dashboards of every place, for the list.
    fn user_dashboard_rows(&self) -> Vec<ListRow> {
        self.user_dashboard_places()
            .into_iter()
            .flat_map(|place| {
                place.store.list().into_iter().map(move |entry| ListRow {
                    name: entry.name().to_owned(),
                    slug: entry.slug().to_owned(),
                    widgets: match &entry {
                        Entry::Ok { dashboard, .. } => Some(dashboard.widgets.len()),
                        Entry::Broken { .. } => None,
                    },
                    problem: match &entry {
                        Entry::Ok { dashboard, .. } if dashboard.read_only() => Some(t!("user_dashboard.newer_format").into_owned()),
                        Entry::Ok { .. } => None,
                        Entry::Broken { error, .. } => Some(error.to_string()),
                    },
                    place: place.clone(),
                })
            })
            .collect()
    }

    /// The tab of a dashboard that was deleted closes with it.
    fn user_dashboard_deleted(&mut self, store: &Store, slug: &str, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.user_dashboard_tab(store, slug, cx) {
            self.close_tab_unremembered(tab_id, cx);
        }
    }

    /// "Dashboards": the list of dashboards, with New.
    pub(in crate::app) fn open_dashboards_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
        let places = self.user_dashboard_places();
        let rows = self.user_dashboard_rows();
        let root = cx.entity().downgrade();
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(t!("user_dashboard.new_placeholder")));
        let labels: Vec<SharedString> = places.iter().map(|place| SharedString::from(place.label.clone())).collect();
        let place_select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(0)), window, cx));
        let list = cx.new(|_| DashboardList { root, rows, places, name: name.clone(), place_select, error: None, _subscriptions: Vec::new() });
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title(t!("user_dashboard.menu"))
                .w(px(640.0))
                .child(list.clone())
                .footer(DialogFooter::new().child(Button::new("udash-list-close").label(t!("common.close")).compact().ghost().debug_selector(|| "udash-list-close".into()).on_click(|_, window, cx| window.close_dialog(cx))))
        });
        name.update(cx, |input, cx| input.focus(window, cx));
    }
}

/// One line of the list.
#[derive(Clone)]
struct ListRow {
    name: String,
    slug: String,
    widgets: Option<usize>,
    problem: Option<String>,
    place: Place,
}

/// The body of the Dashboards dialog.
struct DashboardList {
    root: WeakEntity<AppRoot>,
    rows: Vec<ListRow>,
    places: Vec<Place>,
    name: Entity<InputState>,
    place_select: Entity<SelectState<Vec<SharedString>>>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl DashboardList {
    fn reload(&mut self, cx: &mut Context<Self>) {
        if let Ok(rows) = self.root.read_with(cx, |root, _| root.user_dashboard_rows()) {
            self.rows = rows;
        }
        cx.notify();
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.error = Some(t!("user_dashboard.name_needed").into_owned());
            return cx.notify();
        }
        let at = self.place_select.read(cx).selected_index(cx).map_or(0, |index| index.row);
        let Some(place) = self.places.get(at).or_else(|| self.places.first()).cloned() else {
            self.error = Some(t!("user_dashboard.no_place").into_owned());
            return cx.notify();
        };
        let result = self.root.update(cx, |root, cx| root.create_user_dashboard(&place, &name, window, cx));
        match result {
            Ok(Ok(())) => window.close_dialog(cx),
            Ok(Err(error)) => {
                self.error = Some(error);
                cx.notify();
            }
            Err(_) => window.close_dialog(cx),
        }
    }

    fn open(&mut self, row: &ListRow, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.root.update(cx, |root, cx| root.open_user_dashboard(&row.place, &row.slug, window, cx));
        window.close_dialog(cx);
    }

    fn duplicate(&mut self, row: &ListRow, cx: &mut Context<Self>) {
        let name = t!("user_dashboard.copy_name", name = row.name.clone()).into_owned();
        self.error = row.place.store.duplicate(&row.slug, &name).err().map(|error| error.to_string());
        self.reload(cx);
    }

    fn rename(&mut self, row: &ListRow, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(row.name.clone()));
        let (row, this) = (row.clone(), cx.entity().downgrade());
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (input, row, this) = (input.clone(), row.clone(), this.clone());
            dialog
                .title(t!("user_dashboard.rename_title"))
                .child(Input::new(&input))
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("user_dashboard.save")))
                .confirm()
                .on_ok(move |_, _, cx| {
                    let name = input.read(cx).value().trim().to_owned();
                    if name.is_empty() {
                        return false;
                    }
                    let result = row.place.store.load(&row.slug).and_then(|mut dashboard| {
                        dashboard.name = name.clone();
                        row.place.store.save(&row.slug, &dashboard)
                    });
                    let _ = this.update(cx, |this, cx| {
                        this.error = result.err().map(|error| error.to_string());
                        this.reload(cx);
                    });
                    true
                })
        });
    }

    fn delete(&mut self, row: &ListRow, window: &mut Window, cx: &mut Context<Self>) {
        let (row, this) = (row.clone(), cx.entity().downgrade());
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (row, this) = (row.clone(), this.clone());
            dialog
                .title(t!("user_dashboard.delete_title"))
                .child(t!("user_dashboard.delete_confirm", name = row.name.clone()))
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("user_dashboard.delete")))
                .confirm()
                .on_ok(move |_, _, cx| {
                    let result = row.place.store.delete(&row.slug);
                    let _ = this.update(cx, |this, cx| {
                        this.error = result.err().map(|error| error.to_string());
                        let (root, store, slug) = (this.root.clone(), row.place.store.clone(), row.slug.clone());
                        let _ = root.update(cx, |root, cx| root.user_dashboard_deleted(&store, &slug, cx));
                        this.reload(cx);
                    });
                    true
                })
        });
    }
}

impl Render for DashboardList {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<gpui::AnyElement> = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let button = |id: &'static str, label: String| Button::new((id, index)).label(label).compact().ghost().debug_selector(move || format!("{id}-{index}"));
                let (open, duplicate, rename, delete) = (row.clone(), row.clone(), row.clone(), row.clone());
                let detail = match (&row.problem, row.widgets) {
                    (Some(problem), _) => problem.clone(),
                    (None, Some(count)) => format!("{} · {}", row.place.label, t!("user_dashboard.widgets_count", count = count)),
                    (None, None) => row.place.label.clone(),
                };
                div()
                    .debug_selector(move || format!("udash-row-{index}"))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .py(px(4.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().truncate().text_size(px(13.0)).child(row.name.clone()))
                            .child(div().truncate().text_size(px(11.0)).text_color(if row.problem.is_some() { theme::danger() } else { theme::text_muted() }).child(detail)),
                    )
                    .child(button("udash-open", t!("user_dashboard.open").into_owned()).on_click(cx.listener(move |this, _, window, cx| this.open(&open, window, cx))))
                    .child(button("udash-rename", t!("user_dashboard.rename").into_owned()).on_click(cx.listener(move |this, _, window, cx| this.rename(&rename, window, cx))))
                    .child(button("udash-duplicate", t!("user_dashboard.duplicate").into_owned()).on_click(cx.listener(move |this, _, _, cx| this.duplicate(&duplicate, cx))))
                    .child(button("udash-delete", t!("user_dashboard.delete").into_owned()).on_click(cx.listener(move |this, _, window, cx| this.delete(&delete, window, cx))))
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().debug_selector(|| "udash-new-name".into()).flex_1().child(Input::new(&self.name)))
                    .child(div().debug_selector(|| "udash-new-place".into()).w(px(150.0)).child(Select::new(&self.place_select).small().w_full()))
                    .child(Button::new("udash-new").label(t!("user_dashboard.new")).compact().primary().debug_selector(|| "udash-new".into()).on_click(cx.listener(|this, _, window, cx| this.create(window, cx)))),
            )
            .children(self.error.clone().map(|error| div().debug_selector(|| "udash-list-error".into()).text_size(px(11.5)).text_color(theme::danger()).child(error)))
            .child(
                div()
                    .id("udash-list")
                    .debug_selector(|| "udash-list".into())
                    .max_h(px(360.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .when(self.rows.is_empty(), |list| list.child(div().py(px(12.0)).text_size(px(12.0)).text_color(theme::text_muted()).child(t!("user_dashboard.none_yet"))))
                    .children(rows),
            )
    }
}
