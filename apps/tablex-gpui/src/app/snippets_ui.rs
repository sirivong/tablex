//! User snippets in the app: the store (the user's file and the snippet sources), what completion
//! offers, the Snippets page of Settings (list, add, edit, delete) and the dialog that edits one.
//! The format, the file and the sources are in `crate::snippets`.

use super::*;
use crate::snippets::{self, Origin, Problem, Snippet, SnippetSource};
use gpui::{SharedString, Subscription, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;

/// The snippets of the editor.
pub(super) struct SnippetsUi {
    /// The user's file; `None` in unit tests and where there is no data dir (nothing is kept then).
    pub(super) path: Option<std::path::PathBuf>,
    /// What completion offers: the user's snippets, then those of the sources.
    pub(super) all: Vec<Snippet>,
    pub(super) user: Vec<Snippet>,
    sources: Vec<(Arc<dyn SnippetSource>, Vec<Snippet>)>,
    /// Why the file could not be read. While it is set nothing is written: a file this build does not
    /// understand is left as it is.
    pub(super) error: Option<String>,
}

impl SnippetsUi {
    pub(super) fn new(path: Option<std::path::PathBuf>) -> Self {
        let mut ui = Self { path, all: Vec::new(), user: Vec::new(), sources: Vec::new(), error: None };
        ui.reload();
        ui
    }

    /// Reads the user's file again.
    pub(super) fn reload(&mut self) {
        self.error = None;
        self.user = match self.path.as_deref().map(snippets::load) {
            Some(Ok(snippets)) => snippets,
            Some(Err(error)) => {
                self.error = Some(error.to_string());
                Vec::new()
            }
            None => std::mem::take(&mut self.user),
        };
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.all = self.user.iter().cloned().chain(self.sources.iter().flat_map(|(_, found)| found.iter().cloned())).collect();
    }

    pub(super) fn source_snippets(&self) -> impl Iterator<Item = &Snippet> {
        self.sources.iter().flat_map(|(_, found)| found.iter())
    }
}

/// Why a snippet is refused, in words.
fn problem_text(problem: Problem) -> String {
    match problem {
        Problem::EmptyPrefix => t!("snippets.problem_prefix_empty"),
        Problem::BadPrefix => t!("snippets.problem_prefix_word"),
        Problem::EmptyBody => t!("snippets.problem_body_empty"),
        Problem::BodyTooLong => t!("snippets.problem_body_long"),
    }
    .into_owned()
}

impl AppRoot {
    /// Adds a source of snippets (a project's folder, later): its snippets are read now and offered in the
    /// completion and listed, read only, in the Snippets page.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn add_snippet_source(&mut self, source: Arc<dyn SnippetSource>, cx: &mut Context<Self>) {
        let found = source.read();
        self.snippets.sources.retain(|(known, _)| known.name() != source.name());
        self.snippets.sources.push((source, found));
        self.snippets.rebuild();
        cx.notify();
    }

    /// Makes the sources the `snippets/` folders of the open projects, read again: called after a project
    /// opens, closes or is scanned. A few small files, so they are read here.
    pub(super) fn sync_project_snippets(&mut self, cx: &mut Context<Self>) {
        let sources: Vec<Arc<dyn SnippetSource>> = self
            .projects
            .open
            .iter()
            .map(|open| Arc::new(snippets::FolderSource { root: open.root.clone(), label: open.name() }) as Arc<dyn SnippetSource>)
            .collect();
        let had = !self.snippets.sources.is_empty();
        self.snippets.sources = sources
            .into_iter()
            .map(|source| {
                let found = source.read();
                (source, found)
            })
            .collect();
        if had || !self.snippets.sources.is_empty() {
            self.snippets.rebuild();
            cx.notify();
        }
    }

    /// Reads the sources again (after a project's files changed).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn reload_snippet_sources(&mut self, cx: &mut Context<Self>) {
        for (source, found) in &mut self.snippets.sources {
            *found = source.read();
        }
        self.snippets.rebuild();
        cx.notify();
    }

    /// Saves `snippet` (a new one, or the one of that id replaced). Nothing changes when it is refused
    /// or the file cannot be written.
    pub(super) fn save_user_snippet(&mut self, snippet: Snippet, cx: &mut Context<Self>) -> Result<(), String> {
        if let Some(problem) = snippet.problem() {
            return Err(problem_text(problem));
        }
        self.change_user_snippets(cx, |user| match user.iter_mut().find(|known| known.id == snippet.id) {
            Some(known) => *known = snippet,
            None => user.push(snippet),
        })
    }

    pub(super) fn delete_user_snippet(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.change_user_snippets(cx, |user| user.retain(|snippet| snippet.id != id))
    }

    fn change_user_snippets(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Vec<Snippet>)) -> Result<(), String> {
        if let Some(error) = &self.snippets.error {
            return Err(t!("snippets.file_unreadable", error = error.clone()).into_owned());
        }
        let mut next = self.snippets.user.clone();
        change(&mut next);
        if let Some(path) = self.snippets.path.clone() {
            snippets::save(&path, &next).map_err(|error| t!("snippets.save_failed", error = error.to_string()).into_owned())?;
        }
        self.snippets.user = next;
        self.snippets.rebuild();
        cx.notify();
        Ok(())
    }

    // ---- the Settings page ---------------------------------------------------------------------

    pub(super) fn render_snippets_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let ui = &self.snippets;
        let mut page = div()
            .debug_selector(|| "settings-snippets".into())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(12.0)).text_color(theme::text_muted()).child(t!("snippets.description")))
            .child(
                div().flex().py(px(4.0)).child(
                    Button::new("snippet-add")
                        .debug_selector(|| "snippet-add".into())
                        .label(t!("snippets.add"))
                        .compact()
                        .primary()
                        .disabled(ui.error.is_some())
                        .on_click(cx.listener(|this, _, window, cx| this.open_snippet_dialog(None, String::new(), window, cx))),
                ),
            );
        if let Some(error) = &ui.error {
            page = page.child(
                div()
                    .debug_selector(|| "snippets-error".into())
                    .px(px(12.0))
                    .text_size(px(12.0))
                    .text_color(theme::danger())
                    .child(t!("snippets.file_unreadable", error = error.clone()).into_owned()),
            );
        }
        if ui.user.is_empty() && ui.source_snippets().next().is_none() && ui.error.is_none() {
            page = page.child(
                div()
                    .debug_selector(|| "snippets-empty".into())
                    .py(px(8.0))
                    .text_size(px(13.0))
                    .text_color(theme::text_muted())
                    .child(t!("snippets.empty")),
            );
        }
        let mut card = Vec::new();
        let rows = ui.user.iter().chain(ui.source_snippets()).map(|snippet| self.render_snippet_row(snippet, cx)).collect();
        super::settings_view::push_card(&mut card, rows);
        page.child(div().flex().flex_col().children(card)).into_any_element()
    }

    fn render_snippet_row(&self, snippet: &Snippet, cx: &mut Context<Self>) -> AnyElement {
        let key = if snippet.is_user() { snippet.id.clone() } else { format!("{}-{}", snippet.prefix, snippet.name) };
        let preview = snippet.body.lines().next().unwrap_or_default().to_owned();
        let origin = match &snippet.origin {
            Origin::User => None,
            Origin::Source(label) => Some(label.clone()),
        };
        let (edit_id, delete_id) = (snippet.id.clone(), snippet.id.clone());
        let button = |name: &'static str, label: std::borrow::Cow<'static, str>| {
            let selector = format!("snippet-{name}-{key}");
            Button::new(SharedString::from(selector.clone())).debug_selector(move || selector.clone()).label(label).compact().outline()
        };
        div()
            .debug_selector({
                let selector = format!("snippet-row-{key}");
                move || selector.clone()
            })
            .flex()
            .items_center()
            .gap(px(12.0))
            .px(px(12.0))
            .py(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme::text())
                            .child(format!("{}  \u{00b7}  {}", snippet.name, snippet.prefix)),
                    )
                    .child(div().text_size(px(12.0)).text_color(theme::text_muted()).overflow_hidden().text_ellipsis().child(preview))
                    .when_some(origin, |column, label| {
                        column.child(
                            div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("snippets.from_project", name = label).into_owned()),
                        )
                    }),
            )
            .when(snippet.is_user(), |row| {
                row.child(
                    button("edit", t!("snippets.edit"))
                        .on_click(cx.listener(move |this, _, window, cx| this.edit_snippet(&edit_id, window, cx))),
                )
                .child(
                    button("delete", t!("snippets.delete")).on_click(cx.listener(move |this, _, window, cx| {
                        if let Err(error) = this.delete_user_snippet(&delete_id, cx) {
                            window.push_notification(error, cx);
                        }
                    })),
                )
            })
            .into_any_element()
    }

    fn edit_snippet(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(snippet) = self.snippets.user.iter().find(|snippet| snippet.id == id).cloned() {
            self.open_snippet_dialog(Some(snippet), String::new(), window, cx);
        }
    }

    /// The dialog of one snippet: `existing` is edited; a new one starts with `body`.
    pub(super) fn open_snippet_dialog(&mut self, existing: Option<Snippet>, body: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(error) = &self.snippets.error {
            window.push_notification(t!("snippets.file_unreadable", error = error.clone()).into_owned(), cx);
            return;
        }
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
        let (title, snippet) = match existing {
            Some(snippet) => (t!("snippets.edit_title"), snippet),
            None => (t!("snippets.add_title"), Snippet { body, ..Snippet::new("", "", "") }),
        };
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(t!("snippets.name_placeholder")).default_value(snippet.name.clone()));
        let prefix = cx.new(|cx| InputState::new(window, cx).placeholder(t!("snippets.prefix_placeholder")).default_value(snippet.prefix.clone()));
        let body = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(4, 12).placeholder(t!("snippets.body_placeholder")).default_value(snippet.body.clone())
        });
        let focus = name.clone();
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| {
            let subscriptions = [&name, &prefix]
                .map(|input| {
                    cx.subscribe(input, |this: &mut SnippetDialog, _, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            this.error = None;
                            cx.notify();
                        }
                    })
                })
                .into();
            SnippetDialog { root, id: snippet.id.clone(), name, prefix, body, error: None, _subscriptions: subscriptions }
        });
        window.open_dialog(cx, move |dialog, _, _| {
            let submit = view.clone();
            let enter = view.clone();
            dialog
                .title(title.clone())
                .w(px(520.0))
                .child(view.clone())
                .on_ok(move |_, window, cx| {
                    enter.update(cx, |this, cx| this.submit(window, cx));
                    false
                })
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("snippet-cancel")
                                .label(t!("common.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "snippet-cancel".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("snippet-save")
                                .label(t!("snippets.save"))
                                .compact()
                                .primary()
                                .debug_selector(|| "snippet-save".into())
                                .on_click(move |_, window, cx| {
                                    submit.update(cx, |this, cx| this.submit(window, cx));
                                }),
                        ),
                )
        });
        focus.update(cx, |state, cx| state.focus(window, cx));
    }
}

/// The inputs of the snippet dialog.
struct SnippetDialog {
    root: WeakEntity<AppRoot>,
    /// Empty for a new snippet.
    id: String,
    name: gpui::Entity<InputState>,
    prefix: gpui::Entity<InputState>,
    body: gpui::Entity<TextareaState>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl SnippetDialog {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.root.upgrade() else { return };
        let mut snippet = Snippet::new(&self.name.read(cx).value(), &self.prefix.read(cx).value(), &self.body.read(cx).value());
        if !self.id.is_empty() {
            snippet.id = self.id.clone();
        }
        if snippet.name.is_empty() {
            snippet.name = snippet.prefix.clone();
        }
        match root.update(cx, |root, cx| root.save_user_snippet(snippet, cx)) {
            Ok(()) => window.close_dialog(cx),
            Err(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }
}

impl Render for SnippetDialog {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let labelled = |label: std::borrow::Cow<'static, str>, input: AnyElement| {
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(div().text_size(px(12.0)).text_color(theme::text_muted()).child(label))
                .child(input)
        };
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(labelled(t!("snippets.name"), div().debug_selector(|| "snippet-name".into()).child(Input::new(&self.name)).into_any_element()))
            .child(labelled(t!("snippets.prefix"), div().debug_selector(|| "snippet-prefix".into()).child(Input::new(&self.prefix)).into_any_element()))
            .child(labelled(t!("snippets.body"), div().debug_selector(|| "snippet-body".into()).child(Textarea::new(&self.body)).into_any_element()))
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("snippets.body_help")))
            .when_some(self.error.clone(), |this, error| {
                this.child(div().debug_selector(|| "snippet-error".into()).text_size(px(12.0)).text_color(theme::danger()).child(error))
            })
    }
}
