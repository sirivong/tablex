//! The two editors of a dashboard: one widget (connection, database, query in the SQL editor with its completion, view and its
//! columns, row limit, own refresh, and a preview that runs the query as the widget would) and the filters.

use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use engine_connect::dashboard::{Every, Filter, FilterKind, View, Widget, MAX_FILTERS, MAX_LIMIT};
use gpui::{Entity, SharedString, Subscription, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::EditorState;
use gpui_component::select::{Select, SelectState};
use gpui_component::IndexPath;

use super::run::{Job, Runner, Shown, WidgetData};
use super::view::{every_label, UserDashboardView};
use super::super::completion::{EditorCompletion, Role, TabCompletion};
use super::super::results::chart::{chart_body, ChartScene};
use super::super::*;
use crate::query_mode::QueryMode;
use crate::user_dashboard::spec;

type Choice = Entity<SelectState<Vec<SharedString>>>;

fn choice(items: Vec<SharedString>, at: usize, window: &mut Window, cx: &mut Context<WidgetEditor>) -> Choice {
    cx.new(|cx| SelectState::new(items, Some(IndexPath::default().row(at)), window, cx))
}

fn labels(items: impl IntoIterator<Item = String>) -> Vec<SharedString> {
    items.into_iter().map(SharedString::from).collect()
}

fn row_of(select: &Choice, cx: &gpui::App) -> usize {
    select.read(cx).selected_index(cx).map_or(0, |index| index.row)
}

/// What the preview shows.
enum Preview {
    Running,
    Failed(String),
    Ready { data: Arc<WidgetData>, scene: Option<Rc<ChartScene>> },
}

struct WidgetEditor {
    view: WeakEntity<UserDashboardView>,
    root: WeakEntity<AppRoot>,
    /// The widget as it was (its id, its place and the keys this version does not know stay).
    original: Widget,
    project: Option<std::path::PathBuf>,
    title: Entity<InputState>,
    connection: Choice,
    /// The saved connections the Select lists: id and kind, in order.
    connections: Vec<(String, ConnectionKind)>,
    database: Entity<InputState>,
    query: Entity<EditorState>,
    view_kind: Choice,
    x: Entity<InputState>,
    y: Entity<InputState>,
    group: Entity<InputState>,
    value: Entity<InputState>,
    aggregate: Choice,
    limit: Entity<InputState>,
    refresh: Choice,
    /// The detached tab the query editor's completion reads (connection and database).
    detached: u64,
    preview: Option<Preview>,
    /// Bumped by every preview: an older answer is dropped.
    generation: u64,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}


impl UserDashboardView {
    /// The editor of widget `id`, or of a new one.
    pub(in crate::app) fn open_widget_editor(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only() {
            return;
        }
        let widget = id.and_then(|id| self.dashboard().widgets.iter().find(|widget| widget.id == id).cloned()).unwrap_or_else(|| Widget::new(&t!("user_dashboard.new_widget")));
        let project = self.project().map(std::path::Path::to_path_buf);
        let (view, root) = (cx.entity().downgrade(), self.root_handle());
        let connections: Vec<(String, ConnectionKind, String)> = root
            .read_with(cx, |root, _| root.saved_connections.iter().filter(|saved| !saved.disabled && saved.kind != ConnectionKind::Nats).map(|saved| (saved.id.to_string(), saved.kind, saved.name.clone())).collect())
            .unwrap_or_default();
        let chosen = root.read_with(cx, |root, _| root.user_dashboard_connection_id(&widget.connection, project.as_deref())).ok().flatten();
        let editor = cx.new(|cx| WidgetEditor::new(view, root.clone(), widget, project, connections, chosen, window, cx));
        let on_ok = editor.clone();
        let for_save = editor.clone();
        let body = editor.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let (save, ok, body) = (for_save.clone(), on_ok.clone(), body.clone());
            dialog
                .title(t!("user_dashboard.widget_title"))
                .w(px(760.0))
                .child(body)
                .on_ok(move |_, window, cx| {
                    ok.update(cx, |this, cx| this.save(window, cx));
                    false
                })
                .footer(
                    DialogFooter::new()
                        .child(Button::new("udash-editor-cancel").label(t!("common.cancel")).compact().ghost().debug_selector(|| "udash-editor-cancel".into()).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("udash-editor-save").label(t!("user_dashboard.save")).compact().primary().debug_selector(|| "udash-editor-save".into()).on_click(move |_, window, cx| {
                            save.update(cx, |this, cx| this.save(window, cx));
                        })),
                )
        });
    }

    /// The Filters dialog: one row per filter.
    pub(in crate::app) fn open_filters_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only() {
            return;
        }
        let filters = self.dashboard().filters.clone();
        let view = cx.entity().downgrade();
        let editor = cx.new(|cx| FiltersEditor::new(view, filters, window, cx));
        let (save, ok, body) = (editor.clone(), editor.clone(), editor.clone());
        window.open_dialog(cx, move |dialog, _, _| {
            let (save, ok, body) = (save.clone(), ok.clone(), body.clone());
            dialog
                .title(t!("user_dashboard.filters_title"))
                .w(px(760.0))
                .child(body)
                .on_ok(move |_, window, cx| {
                    ok.update(cx, |this, cx| this.save(window, cx));
                    false
                })
                .footer(
                    DialogFooter::new()
                        .child(Button::new("udash-filters-cancel").label(t!("common.cancel")).compact().ghost().debug_selector(|| "udash-filters-cancel".into()).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("udash-filters-save").label(t!("user_dashboard.save")).compact().primary().debug_selector(|| "udash-filters-save".into()).on_click(move |_, window, cx| {
                            save.update(cx, |this, cx| this.save(window, cx));
                        })),
                )
        });
    }

    /// A run of `widget` as the preview makes it: the same binding, guard and runner as the widget's own.
    fn preview_job(&mut self, widget: &Widget, cx: &mut Context<Self>) -> Result<(Job, Runner), String> {
        let job = self.job_for(widget, Arc::new(AtomicBool::new(false)), Arc::default(), cx)?;
        Ok((job, self.runner()))
    }
}

impl WidgetEditor {
    #[allow(clippy::too_many_arguments)] // what one widget is made of
    fn new(
        view: WeakEntity<UserDashboardView>,
        root: WeakEntity<AppRoot>,
        widget: Widget,
        project: Option<std::path::PathBuf>,
        connections: Vec<(String, ConnectionKind, String)>,
        chosen: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let text = |placeholder: &'static str, value: String, window: &mut Window, cx: &mut Context<Self>| cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value));
        let title = text("", widget.title.clone(), window, cx);
        let at = chosen.and_then(|id| connections.iter().position(|(candidate, ..)| *candidate == id)).unwrap_or(0);
        let connection = choice(labels(connections.iter().map(|(_, _, name)| name.clone())), at, window, cx);
        let kinds: Vec<(String, ConnectionKind)> = connections.iter().map(|(id, kind, _)| (id.clone(), *kind)).collect();
        let database = text("", widget.database.clone(), window, cx);
        let kind = kinds.get(at).map_or(ConnectionKind::Postgres, |(_, kind)| *kind);
        // The editor completes from a detached tab that holds the widget's connection and database.
        let detached = root
            .update(cx, |root, _| {
                root.user_dashboards.next_detached += 1;
                let id = u64::MAX - root.user_dashboards.next_detached;
                root.completion_tabs.insert(id, crate::workspace::Tab::detached(id, kinds.get(at).map_or("", |(id, _)| id.as_str()), &widget.database, query_mode(kind)));
                id
            })
            .unwrap_or(u64::MAX);
        let language = match kind {
            ConnectionKind::Mongodb => "javascript",
            ConnectionKind::Redis => "plaintext",
            _ => "sql",
        };
        let completion = TabCompletion::for_root(root.clone(), detached, Role::Query);
        let query = cx.new(|cx| EditorState::new(window, cx).language(language).line_number(true).soft_wrap(true).default_value(widget.query.clone()).completion(completion, window, cx));
        let at_view = View::ALL.iter().position(|candidate| *candidate == widget.view_kind()).unwrap_or(0);
        let view_kind = choice(labels(View::ALL.iter().map(|view| view_label(*view))), at_view, window, cx);
        let (x, y, group, value) = (text("", widget.columns.x.clone(), window, cx), text("", widget.columns.y.join(", "), window, cx), text("", widget.columns.group.clone(), window, cx), text("", widget.columns.value.clone(), window, cx));
        let at_aggregate = crate::chart_data::Aggregation::ALL.iter().position(|aggregation| spec::aggregation_name(*aggregation) == widget.columns.aggregate).unwrap_or(0);
        let aggregate = choice(labels(crate::chart_data::Aggregation::ALL.iter().map(|aggregation| aggregation.label().to_owned())), at_aggregate, window, cx);
        let limit = text("", widget.limit.to_string(), window, cx);
        let at_refresh = widget.own_refresh().map_or(0, |every| 1 + Every::ALL.iter().position(|candidate| *candidate == every).unwrap_or(0));
        let refresh = choice(refresh_labels(), at_refresh, window, cx);
        // The editor's database and connection feed the completion: keep the detached tab in step.
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe(&connection, |this: &mut Self, _, _: &gpui_component::select::SelectEvent<Vec<SharedString>>, cx| this.sync_detached(cx)));
        subscriptions.push(cx.subscribe(&database, |this: &mut Self, _, event: &gpui_component::input::InputEvent, cx| {
            if matches!(event, gpui_component::input::InputEvent::Change) {
                this.sync_detached(cx);
            }
        }));
        // The detached tab goes with the editor.
        let release_root = root.clone();
        cx.on_release(move |_, app| {
            let _ = release_root.update(app, |root, _| root.completion_tabs.remove(&detached));
        })
        .detach();
        Self { view, root, original: widget, project, title, connection, connections: kinds, database, query, view_kind, x, y, group, value, aggregate, limit, refresh, detached, preview: None, generation: 0, error: None, _subscriptions: subscriptions }
    }

    fn sync_detached(&mut self, cx: &mut Context<Self>) {
        let at = row_of(&self.connection, cx);
        let (id, kind) = self.connections.get(at).cloned().unwrap_or((String::new(), ConnectionKind::Postgres));
        let database = self.database.read(cx).value().to_string();
        let detached = self.detached;
        let _ = self.root.update(cx, |root, _| {
            root.completion_tabs.insert(detached, crate::workspace::Tab::detached(detached, &id, &database, query_mode(kind)));
        });
    }

    /// The widget the controls describe, or why it cannot be.
    fn draft(&self, cx: &gpui::App) -> Result<Widget, String> {
        let mut widget = self.original.clone();
        widget.title = self.title.read(cx).value().trim().to_owned();
        if widget.title.is_empty() {
            return Err(t!("user_dashboard.title_needed").into_owned());
        }
        let Some((id, _)) = self.connections.get(row_of(&self.connection, cx)) else { return Err(t!("user_dashboard.pick_connection").into_owned()) };
        widget.connection = self.root.read_with(cx, |root, _| root.user_dashboard_connection_key(id, self.project.as_deref())).unwrap_or_else(|_| id.clone());
        widget.database = self.database.read(cx).value().trim().to_owned();
        widget.query = self.query.read(cx).value().to_string();
        widget.view = View::ALL[row_of(&self.view_kind, cx).min(View::ALL.len() - 1)].as_str().to_owned();
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        widget.columns.x = read(&self.x);
        widget.columns.y = read(&self.y).split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect();
        widget.columns.group = read(&self.group);
        widget.columns.value = read(&self.value);
        let aggregate = spec::aggregation_name(crate::chart_data::Aggregation::ALL[row_of(&self.aggregate, cx).min(crate::chart_data::Aggregation::ALL.len() - 1)]);
        widget.columns.aggregate = if aggregate == "none" && self.original.columns.aggregate.is_empty() { String::new() } else { aggregate.to_owned() };
        widget.limit = read(&self.limit).parse::<u32>().ok().filter(|limit| (1..=MAX_LIMIT).contains(limit)).ok_or_else(|| t!("user_dashboard.limit_invalid", max = MAX_LIMIT).into_owned())?;
        let at = row_of(&self.refresh, cx);
        widget.refresh = if at == 0 { String::new() } else { Every::ALL[(at - 1).min(Every::ALL.len() - 1)].as_str().to_owned() };
        Ok(widget)
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.draft(cx) {
            Ok(widget) => {
                let _ = self.view.update(cx, |view, cx| view.apply_widget(widget, cx));
                window.close_dialog(cx);
            }
            Err(why) => {
                self.error = Some(why);
                cx.notify();
            }
        }
    }

    /// Runs the query as the widget would, and shows what it makes.
    fn run_preview(&mut self, cx: &mut Context<Self>) {
        let widget = match self.draft(cx) {
            Ok(widget) => widget,
            Err(why) => {
                self.error = Some(why);
                return cx.notify();
            }
        };
        self.error = None;
        self.generation += 1;
        let generation = self.generation;
        let prepared = self.view.update(cx, |view, cx| view.preview_job(&widget, cx));
        let (job, runner) = match prepared {
            Ok(Ok(pair)) => pair,
            Ok(Err(why)) => {
                self.preview = Some(Preview::Failed(why));
                return cx.notify();
            }
            Err(_) => return,
        };
        self.preview = Some(Preview::Running);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { smol::unblock(move || runner(job)).await }).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.preview = Some(match result {
                    Ok(data) => {
                        let scene = match &data.shown {
                            Shown::Chart(Ok(model)) => Some(Rc::new(ChartScene::new(Arc::clone(model)))),
                            _ => None,
                        };
                        Preview::Ready { data: Arc::new(data), scene }
                    }
                    Err(why) => Preview::Failed(why),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn preview_body(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let text = |text: String, error: bool| div().text_size(px(12.0)).text_color(if error { theme::danger() } else { theme::text_muted() }).child(text).into_any_element();
        match &self.preview {
            None => text(t!("user_dashboard.preview_hint").into_owned(), false),
            Some(Preview::Running) => text(t!("user_dashboard.loading").into_owned(), false),
            Some(Preview::Failed(why)) => div().debug_selector(|| "udash-preview-error".into()).child(text(why.clone(), true)).into_any_element(),
            Some(Preview::Ready { data, scene }) => {
                let summary = t!("user_dashboard.preview_rows", rows = data.rows, ms = data.millis).into_owned();
                let body = match (&data.shown, scene) {
                    (Shown::Chart(Ok(_)), Some(scene)) => div().h(px(220.0)).child(chart_body(scene, gpui::ElementId::from("udash-preview-plot"), cx)).into_any_element(),
                    (Shown::Chart(Err(issue)), _) => text(issue.to_string(), false),
                    (Shown::Number(value), _) => div().text_size(px(28.0)).child(value.clone().unwrap_or_else(|| "\u{2014}".to_owned())).into_any_element(),
                    _ => {
                        let names: Vec<String> = data.source.columns().iter().map(|column| column.name.clone()).collect();
                        let rows = spec::table_cells(&data.batches, 6);
                        div()
                            .flex()
                            .flex_col()
                            .text_size(px(11.5))
                            .child(div().flex().gap(px(8.0)).text_color(theme::text_muted()).children(names.into_iter().map(|name| div().flex_1().min_w_0().truncate().child(name))))
                            .children(rows.into_iter().map(|row| div().flex().gap(px(8.0)).children(row.into_iter().map(|cell| div().flex_1().min_w_0().truncate().child(cell)))))
                            .into_any_element()
                    }
                };
                div().debug_selector(|| "udash-preview-ready".into()).flex().flex_col().gap(px(6.0)).child(div().text_size(px(11.0)).text_color(theme::text_faint()).child(summary)).child(body).into_any_element()
            }
        }
    }
}

fn query_mode(kind: ConnectionKind) -> Option<QueryMode> {
    match kind {
        ConnectionKind::Mongodb => Some(QueryMode::MongoScript),
        ConnectionKind::Redis => Some(QueryMode::RedisCommand),
        _ => None,
    }
}

fn refresh_labels() -> Vec<SharedString> {
    std::iter::once(t!("user_dashboard.follow_dashboard").into_owned()).chain(Every::ALL.iter().map(|every| every_label(*every))).map(SharedString::from).collect()
}

fn view_label(view: View) -> String {
    match view {
        View::Number => t!("user_dashboard.view_number"),
        View::Line => t!("chart.kind_line"),
        View::Bar => t!("chart.kind_bar"),
        View::Area => t!("chart.kind_area"),
        View::Pie => t!("chart.kind_pie"),
        View::Table => t!("user_dashboard.view_table"),
    }
    .into_owned()
}

impl Render for WidgetEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let field = |label: String, control: gpui::AnyElement, selector: &'static str| {
            div().flex().flex_col().gap(px(3.0)).flex_1().min_w_0().child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label)).child(div().debug_selector(move || selector.into()).child(control))
        };
        let view = View::ALL[row_of(&self.view_kind, cx).min(View::ALL.len() - 1)];
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .max_h(px(560.0))
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .gap(px(10.0))
                    .child(field(t!("user_dashboard.field_title").into_owned(), Input::new(&self.title).small().into_any_element(), "udash-field-title"))
                    .child(field(t!("user_dashboard.field_connection").into_owned(), Select::new(&self.connection).small().w_full().menu_width(px(260.0)).into_any_element(), "udash-field-connection"))
                    .child(field(t!("user_dashboard.field_database").into_owned(), Input::new(&self.database).small().into_any_element(), "udash-field-database")),
            )
            .child(field(t!("user_dashboard.field_query").into_owned(), div().h(px(150.0)).border_1().border_color(theme::border()).rounded(px(4.0)).child(gpui_component::input::Editor::new(&self.query).h_full().appearance(false)).into_any_element(), "udash-field-query"))
            .child(
                div()
                    .flex()
                    .gap(px(10.0))
                    .child(field(t!("user_dashboard.field_view").into_owned(), Select::new(&self.view_kind).small().w_full().into_any_element(), "udash-field-view"))
                    .when(matches!(view, View::Line | View::Bar | View::Area | View::Pie), |row| {
                        row.child(field(t!("chart.field_x").into_owned(), Input::new(&self.x).small().into_any_element(), "udash-field-x"))
                            .child(field(t!("chart.field_values").into_owned(), Input::new(&self.y).small().into_any_element(), "udash-field-y"))
                            .child(field(t!("chart.field_series_by").into_owned(), Input::new(&self.group).small().into_any_element(), "udash-field-group"))
                            .child(field(t!("chart.field_aggregate").into_owned(), Select::new(&self.aggregate).small().w_full().into_any_element(), "udash-field-aggregate"))
                    })
                    .when(view == View::Number, |row| row.child(field(t!("user_dashboard.field_value").into_owned(), Input::new(&self.value).small().into_any_element(), "udash-field-value"))),
            )
            .child(
                div()
                    .flex()
                    .gap(px(10.0))
                    .child(field(t!("user_dashboard.field_limit").into_owned(), Input::new(&self.limit).small().into_any_element(), "udash-field-limit"))
                    .child(field(t!("user_dashboard.field_refresh").into_owned(), Select::new(&self.refresh).small().w_full().into_any_element(), "udash-field-refresh"))
                    .child(div().flex().items_end().child(Button::new("udash-preview").label(t!("user_dashboard.preview")).compact().debug_selector(|| "udash-preview".into()).on_click(cx.listener(|this, _, _, cx| this.run_preview(cx))))),
            )
            .children(self.error.clone().map(|error| div().debug_selector(|| "udash-editor-error".into()).text_size(px(11.5)).text_color(theme::danger()).child(error)))
            .child(div().min_h(px(60.0)).border_1().border_color(theme::border()).rounded(px(4.0)).p(px(8.0)).child(self.preview_body(cx)))
    }
}

// ---- filters ------------------------------------------------------------------------------------------------------

struct FilterRow {
    original: Filter,
    name: Entity<InputState>,
    kind: Entity<SelectState<Vec<SharedString>>>,
    default: Entity<InputState>,
    choices: Entity<InputState>,
}

struct FiltersEditor {
    view: WeakEntity<UserDashboardView>,
    rows: Vec<FilterRow>,
    error: Option<String>,
}

fn kind_label(kind: FilterKind) -> String {
    match kind {
        FilterKind::Text => t!("user_dashboard.kind_text"),
        FilterKind::Number => t!("user_dashboard.kind_number"),
        FilterKind::Date => t!("user_dashboard.kind_date"),
        FilterKind::DateRange => t!("user_dashboard.kind_date_range"),
        FilterKind::Choice => t!("user_dashboard.kind_choice"),
    }
    .into_owned()
}

impl FiltersEditor {
    fn new(view: WeakEntity<UserDashboardView>, filters: Vec<Filter>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut editor = Self { view, rows: Vec::new(), error: None };
        for filter in filters {
            editor.push(filter, window, cx);
        }
        editor
    }

    fn push(&mut self, filter: Filter, window: &mut Window, cx: &mut Context<Self>) {
        let at = FilterKind::ALL.iter().position(|kind| *kind == filter.filter_kind()).unwrap_or(0);
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(t!("user_dashboard.filter_name")).default_value(filter.name.clone()));
        let kind = cx.new(|cx| SelectState::new(labels(FilterKind::ALL.iter().map(|kind| kind_label(*kind))), Some(IndexPath::default().row(at)), window, cx));
        let default = cx.new(|cx| InputState::new(window, cx).placeholder(t!("user_dashboard.filter_default")).default_value(filter.default.clone()));
        let choices = cx.new(|cx| InputState::new(window, cx).placeholder(t!("user_dashboard.filter_choices")).default_value(filter.choices.join(", ")));
        self.rows.push(FilterRow { original: filter, name, kind, default, choices });
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut filters = Vec::new();
        for row in &self.rows {
            let name = row.name.read(cx).value().trim().to_owned();
            if !crate::user_dashboard::bind::is_valid_name(&name) || filters.iter().any(|filter: &Filter| filter.name == name) {
                self.error = Some(t!("user_dashboard.filter_name_invalid", name = name).into_owned());
                return cx.notify();
            }
            let mut filter = row.original.clone();
            filter.name = name;
            filter.kind = FilterKind::ALL[row_of(&row.kind, cx).min(FilterKind::ALL.len() - 1)].as_str().to_owned();
            filter.default = row.default.read(cx).value().trim().to_owned();
            filter.choices = row.choices.read(cx).value().split(',').map(str::trim).filter(|choice| !choice.is_empty()).map(str::to_owned).collect();
            filters.push(filter);
        }
        let _ = self.view.update(cx, |view, cx| view.set_filters(filters, window, cx));
        window.close_dialog(cx);
    }
}

impl Render for FiltersEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<gpui::AnyElement> = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                div()
                    .debug_selector(move || format!("udash-filter-row-{index}"))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().w(px(140.0)).child(Input::new(&row.name)))
                    .child(div().w(px(130.0)).child(Select::new(&row.kind).small().w_full()))
                    .child(div().flex_1().min_w_0().child(Input::new(&row.default)))
                    .child(div().flex_1().min_w_0().child(Input::new(&row.choices)))
                    .child(Button::new(("udash-filter-remove", index)).icon(Icon::empty().path("icons/trash.svg").size(px(12.0))).compact().ghost().on_click(cx.listener(move |this, _, _, cx| {
                        this.rows.remove(index);
                        cx.notify();
                    })))
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(t!("user_dashboard.filters_hint")))
            .children(rows)
            .children(self.error.clone().map(|error| div().debug_selector(|| "udash-filters-error".into()).text_size(px(11.5)).text_color(theme::danger()).child(error)))
            .child(
                Button::new("udash-filter-add")
                    .label(t!("user_dashboard.add_filter"))
                    .compact()
                    .debug_selector(|| "udash-filter-add".into())
                    .disabled(self.rows.len() >= MAX_FILTERS)
                    .on_click(cx.listener(|this, _, window, cx| this.push(Filter::new("", FilterKind::Text), window, cx))),
            )
    }
}
