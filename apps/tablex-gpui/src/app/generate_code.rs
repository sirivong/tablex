//! "Generate Code…" on a table or view row: the object written as a type of a programming language (see `crate::codegen`), in a dialog
//! with the language and the style of the field names, the text to read, Copy and Save, and the template behind it to edit.
//!
//! The object is described first (the same `describe_object` the Properties view reads, off the UI thread); the text is made from
//! what the driver says of the columns, so it works for every SQL driver that describes tables. The templates the user edits are
//! kept in the app data dir (`codegen::store`, with a format version); nothing is written to the server or to a file but by Save.

use std::path::PathBuf;

use gpui::{ClipboardItem, Entity, SharedString, Subscription};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::IndexPath;

use super::*;
use crate::codegen::{self, store::Templates, Column, Language, Naming, Table};
use crate::properties_model::PropertiesKey;

#[cfg(test)]
thread_local! {
    static LAST_DIALOG: std::cell::RefCell<Option<gpui::WeakEntity<GenerateCodeDialog>>> = const { std::cell::RefCell::new(None) };
}

/// The dialog opened last (tests read it and drive it).
#[cfg(test)]
pub(in crate::app) fn last_dialog() -> Option<Entity<GenerateCodeDialog>> {
    LAST_DIALOG.with(|last| last.borrow().as_ref().and_then(gpui::WeakEntity::upgrade))
}

fn naming_label(naming: Naming) -> String {
    match naming {
        Naming::Language => t!("codegen.naming_language"),
        Naming::AsIs => t!("codegen.naming_as_is"),
        Naming::Snake => t!("codegen.naming_snake"),
        Naming::Camel => t!("codegen.naming_camel"),
        Naming::Pascal => t!("codegen.naming_pascal"),
    }
    .into_owned()
}

type SelectEntity = Entity<SelectState<Vec<SharedString>>>;

pub(in crate::app) struct GenerateCodeDialog {
    table: Table,
    server: ConnectionKind,
    language: Language,
    naming: Naming,
    language_select: SelectEntity,
    naming_select: SelectEntity,
    /// The text made from the template (or why it could not be made).
    output: Result<String, String>,
    /// What the preview shows (read-only).
    preview: Entity<EditorState>,
    /// The template being edited, when the editor is open.
    template: Entity<EditorState>,
    editing: bool,
    templates: Templates,
    /// A line under the preview: what Copy, Save or a template save did.
    notice: Option<(String, bool)>,
    _subscriptions: Vec<Subscription>,
}

impl GenerateCodeDialog {
    fn new(table: Table, server: ConnectionKind, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let templates = Templates::load(crate::platform::app_data_dir().as_deref());
        let language = Language::Rust;
        let selected = |row: usize| Some(IndexPath::default().row(row));
        let language_select = cx.new(|cx| SelectState::new(Language::ALL.iter().map(|language| SharedString::from(language.label())).collect::<Vec<_>>(), selected(0), window, cx));
        let naming_select = cx.new(|cx| SelectState::new(Naming::ALL.iter().map(|naming| SharedString::from(naming_label(*naming))).collect::<Vec<_>>(), selected(0), window, cx));
        let preview = cx.new(|cx| EditorState::new(window, cx).language("plaintext").line_number(true).soft_wrap(false));
        // A template is full of `{{`: the editor must not close the brace it is typed.
        let template = cx.new(|cx| EditorState::new(window, cx).language("plaintext").line_number(true).soft_wrap(false).auto_close(false));
        let subscriptions = vec![
            cx.subscribe_in(&language_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    if let Some(language) = Language::ALL.get(row) {
                        this.choose_language(*language, window, cx);
                    }
                }
            }),
            cx.subscribe_in(&naming_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    if let Some(naming) = Naming::ALL.get(row) {
                        this.naming = *naming;
                        this.notice = None;
                        this.refresh(window, cx);
                    }
                }
            }),
            cx.subscribe_in(&template, window, |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) && this.editing {
                    this.notice = None;
                    this.refresh(window, cx);
                }
            }),
        ];
        let mut dialog = Self { table, server, language, naming: Naming::Language, language_select, naming_select, output: Ok(String::new()), preview, template, editing: false, templates, notice: None, _subscriptions: subscriptions };
        dialog.load_template(window, cx);
        dialog.refresh(window, cx);
        dialog
    }

    /// The template the language uses now: the user's, else the one tablex ships.
    fn stored_template(&self) -> &str {
        self.templates.get(self.language).unwrap_or_else(|| codegen::template_for(self.language))
    }

    fn load_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.stored_template().to_owned();
        self.template.update(cx, |editor, cx| editor.set_value(text, window, cx));
    }

    pub(in crate::app) fn choose_language(&mut self, language: Language, window: &mut Window, cx: &mut Context<Self>) {
        self.language = language;
        self.notice = None;
        // The select shows the language the text is of, whoever chose it (the select itself, or a caller).
        if let Some(row) = Language::ALL.iter().position(|each| *each == language) {
            self.language_select.update(cx, |select, cx| select.set_selected_index(Some(IndexPath::default().row(row)), window, cx));
        }
        self.load_template(window, cx);
        self.refresh(window, cx);
    }

    /// Makes the text again from the template (the edited one while the editor is open) and shows it.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = if self.editing { self.template.read(cx).value().to_string() } else { self.stored_template().to_owned() };
        self.output = codegen::render(&self.table, self.server, self.language, self.naming, &source).map_err(|error| error.to_string());
        if let Ok(text) = &self.output {
            let text = text.clone();
            let current = self.preview.read(cx).value();
            if &*current != text.as_str() {
                self.preview.update(cx, |editor, cx| editor.set_value(text, window, cx));
            }
        }
        cx.notify();
    }

    pub(in crate::app) fn toggle_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = !self.editing;
        self.notice = None;
        self.load_template(window, cx);
        self.refresh(window, cx);
    }

    fn text(&self) -> Option<&str> {
        self.output.as_ref().ok().map(String::as_str)
    }

    fn copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.text().map(str::to_owned) else { return };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        window.push_notification(t!("codegen.copied"), cx);
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.text().map(str::to_owned) else { return };
        let suggested = format!("{}.{}", crate::codegen::type_name_of(self.language, &self.table.name), self.language.extension());
        let prompt = crate::platform::prompt_for_new_path(cx, &crate::platform::save_dialog_dir(), &suggested);
        cx.spawn_in(window, async move |this, cx| {
            let path: PathBuf = match prompt.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return,
                _ => {
                    let _ = this.update(cx, |this, cx| {
                        this.notice = Some((t!("codegen.no_save_dialog").into_owned(), true));
                        cx.notify();
                    });
                    return;
                }
            };
            let result = smol::unblock({
                let path = path.clone();
                move || std::fs::write(path, text)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match result {
                    Ok(()) => (t!("codegen.saved_to", path = path.display()).into_owned(), false),
                    Err(error) => (t!("codegen.save_failed", error = error).into_owned(), true),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Keeps the edited template as the language's own (a template equal to the shipped one is not kept: the language follows it again).
    fn save_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.template.read(cx).value().to_string();
        if let Err(error) = codegen::Template::parse(&source) {
            self.notice = Some((t!("codegen.template_invalid", error = error).into_owned(), true));
            return cx.notify();
        }
        let shipped = codegen::template_for(self.language) == source;
        self.notice = Some(match self.templates.set(self.language, (!shipped).then_some(source)) {
            Ok(()) => (t!("codegen.template_saved").into_owned(), false),
            Err(error) => (error, true),
        });
        self.refresh(window, cx);
    }

    fn reset_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.notice = Some(match self.templates.set(self.language, None) {
            Ok(()) => (t!("codegen.template_reset").into_owned(), false),
            Err(error) => (error, true),
        });
        self.load_template(window, cx);
        self.refresh(window, cx);
    }

    /// The names a template may use, as the editor's hint shows them.
    fn names_hint() -> String {
        t!("codegen.names_hint").into_owned()
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self, cx: &gpui::App) -> Snapshot {
        Snapshot { language: self.language, language_shown: self.language_select.read(cx).selected_index(cx).and_then(|index| Language::ALL.get(index.row).copied()), naming: self.naming, output: self.output.clone(), preview: self.preview.read(cx).value().to_string(), editing: self.editing, customized: self.templates.get(self.language).is_some(), notice: self.notice.clone() }
    }

    #[cfg(test)]
    pub(in crate::app) fn set_template_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = text.to_owned();
        self.template.update(cx, |editor, cx| editor.set_value(text, window, cx));
        self.refresh(window, cx);
    }
}

/// What a test reads of the dialog.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) language: Language,
    /// The language the Select shows.
    pub(in crate::app) language_shown: Option<Language>,
    pub(in crate::app) naming: Naming,
    pub(in crate::app) output: Result<String, String>,
    pub(in crate::app) preview: String,
    pub(in crate::app) editing: bool,
    pub(in crate::app) customized: bool,
    pub(in crate::app) notice: Option<(String, bool)>,
}

impl Render for GenerateCodeDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let small = |id: &'static str, label: String| Button::new(id).label(label).compact().small().debug_selector(move || id.into());
        let controls = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(div().text_size(px(12.0)).text_color(theme::text_muted()).child(t!("codegen.language")))
            .child(div().debug_selector(|| "gencode-language".into()).w(px(190.0)).child(Select::new(&self.language_select).small().w_full().menu_max_h(px(280.0))))
            .child(div().text_size(px(12.0)).text_color(theme::text_muted()).child(t!("codegen.field_names")))
            .child(div().debug_selector(|| "gencode-naming".into()).w(px(210.0)).child(Select::new(&self.naming_select).small().w_full().menu_max_h(px(220.0))))
            .child(div().flex_1())
            .child(small("gencode-edit", if self.editing { t!("codegen.hide_template").into_owned() } else { t!("codegen.edit_template").into_owned() }).ghost().on_click(cx.listener(|this, _, window, cx| this.toggle_editing(window, cx))));
        let editor_box = |id: &'static str, state: &Entity<EditorState>, height: f32, readonly: bool| {
            div().debug_selector(move || id.into()).h(px(height)).w_full().border_1().border_color(theme::border()).rounded(px(4.0)).font_family("Menlo").text_size(px(12.0)).child(Editor::new(state).readonly(readonly).appearance(false).bordered(false).h_full())
        };
        let template_panel = self.editing.then(|| {
            let customized = self.templates.get(self.language).is_some();
            let locked = self.templates.locked().is_some();
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(editor_box("gencode-template", &self.template, 170.0, false))
                .child(div().debug_selector(|| "gencode-hint".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(Self::names_hint()))
                .child(
                    div()
                        .flex()
                        .gap(px(6.0))
                        .child(small("gencode-save-template", t!("codegen.save_template").into_owned()).outline().disabled(locked).on_click(cx.listener(|this, _, window, cx| this.save_template(window, cx))))
                        .child(small("gencode-reset", t!("codegen.reset_template").into_owned()).ghost().disabled(!customized || locked).on_click(cx.listener(|this, _, window, cx| this.reset_template(window, cx))))
                        .when_some(self.templates.locked().map(str::to_owned), |this, reason| this.child(div().debug_selector(|| "gencode-locked".into()).text_size(px(11.0)).text_color(theme::warning()).child(reason))),
                )
        });
        let preview: gpui::AnyElement = match &self.output {
            Ok(_) => editor_box("gencode-preview", &self.preview, if self.editing { 240.0 } else { 400.0 }, true).into_any_element(),
            Err(error) => div().debug_selector(|| "gencode-error".into()).p(px(8.0)).text_size(px(12.0)).text_color(theme::danger()).child(t!("codegen.template_invalid", error = error).into_owned()).into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .child(controls)
            .children(template_panel)
            .child(preview)
            .when_some(self.notice.clone(), |this, (text, error)| this.child(div().debug_selector(|| "gencode-notice".into()).text_size(px(11.0)).text_color(if error { theme::danger() } else { theme::text_muted() }).child(text)))
    }
}

impl AppRoot {
    /// "Generate Code…" on the table or view row `id`: describes it, then opens the dialog.
    pub(in crate::app) fn open_generate_code(&mut self, id: &NavigatorNodeId, cx: &mut Context<Self>) {
        let NavigatorNodeId::Object { connection, database, schema, object } = id else { return };
        let Some(server) = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(|saved| saved.kind) else { return };
        let key = PropertiesKey {
            connection: connection.clone(),
            database: database.clone(),
            schema: schema.clone(),
            object: object.clone(),
            session: self.driver_runtime.connection_ids.get(connection).copied().unwrap_or(0),
        };
        let comment = self.table_stats_of(id).and_then(|stats| stats.comment.clone());
        let namespace = if schema.is_empty() { database.clone() } else { schema.clone() };
        let (connection, object) = (connection.clone(), object.clone());
        self.describe_table(key, cx, move |this, described, cx| match described {
            Ok(properties) => {
                let columns = properties
                    .columns
                    .into_iter()
                    .map(|column| Column { name: column.name, data_type: column.data_type, nullable: column.nullable, primary_key: column.primary_key, comment: column.comment })
                    .collect();
                let table = Table { schema: namespace, name: object, comment, columns };
                if !this.with_ui_window(cx, move |window, cx| show_dialog(table, server, window, cx)) {
                    this.sidebar.notice = Some(t!("codegen.no_window").into_owned());
                    cx.notify();
                }
            }
            Err(error) => {
                let message = t!("codegen.describe_failed", error = error).into_owned();
                this.report_error(Area::Navigator, Some(&connection), message.clone());
                this.sidebar.notice = Some(message);
                cx.notify();
            }
        });
    }
}

fn show_dialog(table: Table, server: ConnectionKind, window: &mut Window, cx: &mut gpui::App) {
    let title = t!("codegen.title", name = table.name).into_owned();
    let view = cx.new(|cx| GenerateCodeDialog::new(table, server, window, cx));
    #[cfg(test)]
    LAST_DIALOG.with(|last| *last.borrow_mut() = Some(view.downgrade()));
    window.open_dialog(cx, move |dialog, _, _| {
        let (copy_view, save_view) = (view.clone(), view.clone());
        dialog
            .title(title.clone())
            .w(px(780.0))
            .child(view.clone())
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("gencode-copy")
                            .label(t!("codegen.copy"))
                            .compact()
                            .primary()
                            .debug_selector(|| "gencode-copy".into())
                            .on_click(move |_, window, cx| copy_view.update(cx, |this, cx| this.copy(window, cx))),
                    )
                    .child(
                        Button::new("gencode-save")
                            .label(t!("codegen.save"))
                            .compact()
                            .outline()
                            .debug_selector(|| "gencode-save".into())
                            .on_click(move |_, window, cx| save_view.update(cx, |this, cx| this.save(window, cx))),
                    )
                    .child(Button::new("gencode-close").label(t!("common.close")).compact().ghost().debug_selector(|| "gencode-close".into()).on_click(|_, window, cx| window.close_dialog(cx))),
            )
    });
}
