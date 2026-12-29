//! The Settings tab: left navigation, a search box over every setting, and the
//! rows of the chosen page. Edits go to a *draft*; Apply copies the draft into
//! the app (`apply_settings`), Apply and Close does that and closes the tab,
//! and closing with pending changes asks first. Every row is drawn from its
//! `SettingDescriptor`, with the official controls (Switch, Select, Input,
//! NumberInput, Button).

use super::*;
use crate::agent_access::{agent_select, AgentChoice};
use crate::settings::connection::{self, AgentLevel, ConnectionType, PresetFlag};
use crate::settings::registry::{self, Kind, Section, SettingDescriptor, Value};
use crate::settings::Settings;
use gpui::{Entity, SharedString, Subscription};
use gpui_component::input::{InputEvent, NumberInput};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_component::{IndexPath, InteractiveElementExt as _};

const NAV_WIDTH: f32 = 208.0;
const CONTROL_WIDTH: f32 = 220.0;
const NUMBER_WIDTH: f32 = 150.0;
/// The widest the page's rows get: on a wide window a control stays within sight of its text.
const CONTENT_MAX: f32 = 820.0;
/// A description over this many characters takes four lines or more beside a wide control.
const LONG_TEXT: usize = 200;
/// The height of a row's title line, with or without its undo button.
const TITLE_LINE: f32 = 22.0;
/// The least width a setting's text keeps beside its control; below it the control drops under the text.
pub(super) const SETTING_TEXT_MIN: f32 = 260.0;
/// The same for a shortcut's title and category beside its keys.
const SHORTCUT_TEXT_MIN: f32 = 200.0;
/// The label of the empty font family (the inherited / platform font), in the interface language.
fn default_font_label() -> SharedString {
    SharedString::from(t!("settings.default_font").into_owned())
}

/// A page of the Settings tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Page {
    Section(Section),
    Shortcuts,
    /// Where the key of the saved passwords lives; only where that is a choice.
    Security,
    Drivers,
    /// Reusable SSH tunnels ([`super::ssh_profiles`]).
    SshProfiles,
    /// The editor's user snippets ([`super::snippets_ui`]).
    Snippets,
    About,
}

impl Page {
    const ALL: [Self; 12] = [
        Self::Section(Section::Appearance),
        Self::Section(Section::Editor),
        Self::Section(Section::Results),
        Self::Section(Section::Query),
        Self::Section(Section::Navigation),
        Self::Section(Section::Ai),
        Self::Shortcuts,
        Self::Security,
        Self::Drivers,
        Self::SshProfiles,
        Self::Snippets,
        Self::About,
    ];

    fn title(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Section(section) => section.title_text(),
            Self::Shortcuts => t!("settings.nav.shortcuts"),
            Self::Security => t!("settings.nav.security"),
            Self::Drivers => t!("settings.nav.drivers"),
            Self::SshProfiles => t!("ssh_profiles.nav"),
            Self::Snippets => t!("snippets.nav"),
            Self::About => t!("settings.nav.about"),
        }
    }

    fn icon(self) -> Lucide {
        match self {
            Self::Section(Section::Appearance) => Lucide::Palette,
            Self::Section(Section::Editor) => Lucide::Code,
            Self::Section(Section::Results) => Lucide::Table,
            Self::Section(Section::Query) => Lucide::Database,
            Self::Section(Section::Navigation) => Lucide::Compass,
            Self::Section(Section::Ai) => Lucide::WandSparkles,
            Self::Shortcuts => Lucide::Keyboard,
            Self::Security => Lucide::Shield,
            Self::Drivers => Lucide::Plug,
            Self::SshProfiles => Lucide::SquareTerminal,
            Self::Snippets => Lucide::Braces,
            Self::About => Lucide::Info,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Section(section) => section.key(),
            Self::Shortcuts => "shortcuts",
            Self::Security => "security",
            Self::Drivers => "drivers",
            Self::SshProfiles => "ssh-profiles",
            Self::Snippets => "snippets",
            Self::About => "about",
        }
    }
}

/// The name of a group of rows, above its card.
pub(super) fn group_heading(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .pt(px(20.0))
        .pb(px(8.0))
        .text_size(px(13.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::text())
        .child(text.into())
}

/// Adds `rows` as one framed card with a line between them. Each row stays a child of the page of its own,
/// so that the scroll handle can still go to one.
pub(super) fn push_card(content: &mut Vec<AnyElement>, rows: Vec<AnyElement>) {
    let last = rows.len().saturating_sub(1);
    content.extend(rows.into_iter().enumerate().map(|(index, row)| {
        div()
            .border_x_1()
            .border_b_1()
            .when(index == 0, |this| this.border_t_1().rounded_t(px(8.0)))
            .when(index == last, |this| this.rounded_b(px(8.0)))
            .border_color(theme::border())
            .overflow_hidden()
            .child(row)
            .into_any_element()
    }));
}

// `SearchableVec`, not `Vec`: a plain `Vec` delegate never filters the search box.
type ChoiceSelect = Entity<SelectState<SearchableVec<SharedString>>>;

/// The name and color inputs of the connection type being edited. They are
/// rebuilt when another type is picked, which drops their subscriptions.
struct TypeEditor {
    id: String,
    name: Entity<InputState>,
    color: Entity<InputState>,
    /// The type's default agent access (never above Read).
    agent: Entity<SelectState<Vec<AgentChoice>>>,
    /// The type's "Ask before agent changes" level (`Never` is disabled for Production).
    changes: Entity<SelectState<Vec<crate::agent_changes::ChangesChoice>>>,
    _subscriptions: Vec<Subscription>,
}

/// What a capture scenario opens the Settings tab with.
pub(super) struct ScenarioSeed {
    pub(super) draft: Settings,
    page: Page,
    shortcut_errors: Vec<(&'static str, String)>,
}

/// A shortcut being recorded: the next keystroke becomes its chord. The
/// interceptor swallows keys (so a bound chord does not run its action)
/// until the chord is taken, Escape cancels, or the tab is left.
struct Recording {
    id: &'static str,
    /// The chord slot to replace; `None` adds one.
    slot: Option<usize>,
    _intercept: Subscription,
}

/// The draft and the control entities of an open Settings tab.
pub(super) struct SettingsPage {
    pub(super) draft: Settings,
    page: Page,
    search: Entity<InputState>,
    query: String,
    /// Number and text inputs by setting id.
    inputs: HashMap<&'static str, Entity<InputState>>,
    /// Choice and font selects by setting id.
    selects: HashMap<&'static str, ChoiceSelect>,
    /// Invalid typed values by setting id; the draft keeps the last valid one.
    errors: HashMap<&'static str, String>,
    /// Controls whose text must be rewritten from the draft (after a reset).
    resync: HashSet<&'static str>,
    /// The row a search result jumped to.
    highlight: Option<&'static str>,
    /// The row the next paint scrolls to: its place among the rows is known only once they are built.
    /// Kept while the Editor page waits for its formatter scan, whose row grows above other rows.
    reveal: Option<&'static str>,
    /// Id of the connection type shown in the editor (Query page).
    selected_type: String,
    type_editor: Option<TypeEditor>,
    recording: Option<Recording>,
    /// Why the last change to a shortcut was refused, by action id.
    shortcut_errors: HashMap<&'static str, String>,
    scroll: ScrollHandle,
    pub(super) focus: FocusHandle,
    /// The AI page's key input and picker state (see `settings_ai`).
    pub(super) ai: super::settings_ai::AiPage,
    fonts: Vec<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsPage {
    fn new(saved: &Settings, window: &mut Window, cx: &mut Context<AppRoot>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("settings.search_placeholder")));
        let subscription = cx.subscribe_in(
            &search,
            window,
            |this: &mut AppRoot,
             input: &Entity<InputState>,
             event: &InputEvent,
             window: &mut Window,
             cx: &mut Context<AppRoot>| match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    this.settings_search_changed(text, cx);
                }
                InputEvent::PressEnter { .. } => this.settings_jump_to_first_result(window, cx),
                _ => {}
            },
        );
        let mut fonts: Vec<SharedString> = vec![default_font_label()];
        fonts.extend(
            cx.text_system()
                .all_font_names()
                .into_iter()
                .map(SharedString::from),
        );
        Self {
            draft: saved.clone(),
            page: Page::Section(Section::Appearance),
            search,
            query: String::new(),
            inputs: HashMap::new(),
            selects: HashMap::new(),
            errors: HashMap::new(),
            resync: HashSet::new(),
            highlight: None,
            reveal: None,
            selected_type: String::new(),
            type_editor: None,
            recording: None,
            shortcut_errors: HashMap::new(),
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            ai: Default::default(),
            fonts,
            _subscriptions: vec![subscription],
        }
    }

    /// The text the Select of setting `id` shows (tests read what the page draws).
    #[cfg(test)]
    pub(super) fn select_text(&self, id: &str, cx: &gpui::App) -> Option<String> {
        let select = self.selects.get(id)?;
        select.read(cx).selected_value().map(|value| value.to_string())
    }

    /// The control of setting `id` is rewritten from the draft on its next paint.
    pub(super) fn request_resync(&mut self, id: &'static str) {
        self.errors.remove(id);
        self.resync.insert(id);
    }

    /// Edits the draft hold, the saved settings differ from.
    pub(super) fn is_dirty(&self, saved: &Settings) -> bool {
        self.draft != *saved
    }

    pub(super) fn has_errors(&self) -> bool {
        !self.errors.is_empty()
            || !registry::cross_field_errors(&self.draft).is_empty()
            || !connection::type_errors(&self.draft.connection_types).is_empty()
    }

    /// The type the editor shows: the picked one, else the first.
    fn selected_connection_type(&self) -> Option<&ConnectionType> {
        let types = &self.draft.connection_types;
        types
            .iter()
            .find(|ty| ty.id == self.selected_type)
            .or_else(|| types.first())
    }

    /// The saved settings moved from `old` to `new` behind the page's back
    /// (a sidebar toggle): untouched draft values follow, edited ones stay.
    pub(super) fn rebase(&mut self, old: &Settings, new: &Settings) {
        for id in registry::changed_ids(old, new) {
            let Some(descriptor) = registry::find(id) else {
                continue;
            };
            if descriptor.get(&self.draft) == descriptor.get(old) {
                let _ = descriptor.set(&mut self.draft, descriptor.get(new));
                self.errors.remove(id);
                self.resync.insert(id);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn is_on_section(&self, section: Section) -> bool {
        self.page == Page::Section(section)
    }

    #[cfg(test)]
    pub(super) fn highlighted(&self) -> Option<&'static str> {
        self.highlight
    }

    #[cfg(test)]
    pub(super) fn search_text(&self, cx: &gpui::App) -> String {
        self.search.read(cx).value().to_string()
    }

    #[cfg(test)]
    pub(super) fn shortcut_error(&self, id: &str) -> Option<String> {
        self.shortcut_errors.get(id).cloned()
    }

    #[cfg(test)]
    pub(super) fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    /// The level the open connection type's "Ask before agent changes" select shows (tests).
    #[cfg(test)]
    pub(super) fn type_changes_for_test(&self, cx: &gpui::App) -> Option<crate::agent_changes::Level> {
        self.type_editor.as_ref()?.changes.read(cx).selected_value().copied()
    }

    /// The level the open connection type's Agent access select shows (tests).
    #[cfg(test)]
    pub(super) fn type_agent_for_test(&self, cx: &gpui::App) -> Option<AgentLevel> {
        self.type_editor
            .as_ref()?
            .agent
            .read(cx)
            .selected_value()
            .copied()
    }

    #[cfg(test)]
    pub(super) fn select_for_test(&self, id: &str) -> ChoiceSelect {
        self.selects
            .get(id)
            .expect("a select for the setting")
            .clone()
    }

    /// What the text box of setting `id` shows (tests).
    #[cfg(test)]
    pub(super) fn input_text_for_test(&self, id: &str, cx: &gpui::App) -> String {
        self.inputs
            .get(id)
            .expect("an input for the setting")
            .read(cx)
            .value()
            .to_string()
    }

    fn rows(&self) -> Vec<&'static SettingDescriptor> {
        if !self.query.trim().is_empty() {
            return registry::search(&self.query);
        }
        match self.page {
            Page::Section(section) => registry::visible(section).collect(),
            Page::Shortcuts | Page::Security | Page::Drivers | Page::SshProfiles | Page::Snippets | Page::About => Vec::new(),
        }
    }
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        let text = format!("{value:.3}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

impl AppRoot {
    // ---- opening and closing --------------------------------------------------

    /// Title-bar gear, `secondary-,` and the palette.
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace.open_settings_tab();
        self.ensure_settings_page(window, cx);
        self.settings_skills_stale();
        if let Some(page) = self.settings_ui.page.as_ref() {
            window.focus(&page.focus, cx);
        }
        cx.notify();
    }

    /// "Open Settings -> AI": the assistant's missing-key and rejected-key states link here.
    pub(super) fn open_ai_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(window, cx);
        self.settings_go_to_page(Page::Section(Section::Ai), cx);
    }

    /// Creates the draft and controls of the page on first use.
    fn ensure_settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_ui.page.is_some() {
            return;
        }
        let mut page = SettingsPage::new(&self.settings, window, cx);
        // Back from the editor a skill was opened in: its file may say something else now.
        page._subscriptions
            .push(cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.settings_skills_stale();
                    this.notify_pane_views(cx);
                }
            }));
        if let Some(seed) = self.settings_ui.scenario_seed.take() {
            page.draft = seed.draft;
            page.page = seed.page;
            page.shortcut_errors.extend(seed.shortcut_errors);
        }
        self.settings_ui.page = Some(page);
    }

    /// The Query & Connections page on the Development type with `level` as its default agent
    /// access (offscreen captures).
    #[cfg(all(test, feature = "bench"))]
    pub(super) fn show_connection_types_for_capture(
        &mut self,
        level: AgentLevel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings(window, cx);
        if let Some(page) = self.settings_ui.page.as_mut() {
            page.page = Page::Section(Section::Query);
            page.selected_type = connection::DEVELOPMENT.into();
            if let Some(ty) = page
                .draft
                .connection_types
                .iter_mut()
                .find(|ty| ty.id == connection::DEVELOPMENT)
            {
                ty.agent_access = level;
            }
            page.type_editor = None;
        }
        cx.notify();
    }

    /// The open type's Agent access select, once rendered (offscreen captures open its dropdown).
    #[cfg(all(test, feature = "bench"))]
    pub(super) fn type_agent_select_for_capture(
        &self,
    ) -> Option<Entity<SelectState<Vec<AgentChoice>>>> {
        self.settings_ui
            .page
            .as_ref()?
            .type_editor
            .as_ref()
            .map(|editor| editor.agent.clone())
    }

    /// The Query & Connections page on the Production type (offscreen captures): its "Ask before agent
    /// changes" select, where Never is disabled.
    #[cfg(all(test, feature = "bench"))]
    pub(super) fn show_production_type_changes_for_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_connection_types_for_capture(AgentLevel::Off, window, cx);
        if let Some(page) = self.settings_ui.page.as_mut() {
            page.selected_type = connection::PRODUCTION.into();
            page.type_editor = None;
        }
        cx.notify();
    }

    /// The open type's "Ask before agent changes" select, once rendered (offscreen captures open its dropdown).
    #[cfg(all(test, feature = "bench"))]
    pub(super) fn type_changes_select_for_capture(
        &self,
    ) -> Option<Entity<SelectState<Vec<crate::agent_changes::ChangesChoice>>>> {
        self.settings_ui.page.as_ref()?.type_editor.as_ref().map(|editor| editor.changes.clone())
    }

    /// Types `text` in the search box (offscreen captures: the matching rows stand at the top).
    #[cfg(all(test, feature = "bench"))]
    pub(super) fn settings_search_for_capture(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_ui.page.as_ref() {
            page.search.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
        }
        self.settings_search_changed(text.to_owned(), cx);
    }

    /// `--ui-scenario settings`: the Editor page with unapplied edits.
    pub(super) fn seed_settings_scenario(&mut self) {
        self.workspace.open_settings_tab();
        let mut draft = (**self.settings).clone();
        draft.editor.soft_wrap = true;
        draft.editor.tab_size = 4;
        draft.editor.run_scope = crate::settings::RunScope::Current;
        self.settings_ui.scenario_seed = Some(ScenarioSeed {
            draft,
            page: Page::Section(Section::Editor),
            shortcut_errors: Vec::new(),
        });
    }

    /// `--ui-scenario settings-ai`: the AI Assistant page with a saved key and unapplied edits.
    #[cfg(any(test, feature = "ui-scenarios"))]
    pub(super) fn seed_settings_ai_scenario(&mut self) {
        self.workspace.open_settings_tab();
        let mut draft = (**self.settings).clone();
        draft.ai.selected_mut().model = "claude-sonnet-5-5".into();
        draft.ai.effort = engine_ai::Effort::High;
        // The in-memory key store of a scenario; the page then shows "Saved".
        let _ = self.assistant.keys.save("sk-ant-scenario-key");
        self.assistant.set_key_state(
            crate::settings::AiProvider::Anthropic,
            super::assistant::KeyState::Set,
        );
        // Conversations on disk (a temporary folder): the delete button is on.
        self.seed_conversation_store();
        self.settings_ui.scenario_seed = Some(ScenarioSeed {
            draft,
            page: Page::Section(Section::Ai),
            shortcut_errors: Vec::new(),
        });
    }

    /// `--ui-scenario settings-ai-skills`: the AI Assistant page scrolled to its Skills section,
    /// with skills (one switched off) and a file that cannot be used; `-empty`: with none yet.
    #[cfg(any(test, feature = "ui-scenarios"))]
    pub(super) fn seed_settings_ai_skills_scenario(&mut self, skills: bool) {
        self.seed_settings_ai_scenario();
        if let Some(seed) = self.settings_ui.scenario_seed.as_mut() {
            seed.draft.ai.skills_off.insert("slow-query-checklist".into());
        }
        self.seed_skills_for_scenario(skills);
        self.assistant.scenario_scroll_skills = true;
    }

    /// `--ui-scenario settings-ai-ollama`: the AI Assistant page with Ollama selected, a model
    /// chosen and no key (it is optional there).
    #[cfg(any(test, feature = "ui-scenarios"))]
    pub(super) fn seed_settings_ai_ollama_scenario(&mut self) {
        self.workspace.open_settings_tab();
        let mut draft = (**self.settings).clone();
        draft.ai.provider = crate::settings::AiProvider::Ollama;
        draft.ai.selected_mut().model = "qwen3:8b".into();
        // The in-memory key store of a scenario holds nothing for Ollama: "Not set (optional)".
        self.assistant.set_key_state(
            crate::settings::AiProvider::Ollama,
            super::assistant::KeyState::NotSet,
        );
        self.seed_conversation_store();
        self.settings_ui.scenario_seed = Some(ScenarioSeed {
            draft,
            page: Page::Section(Section::Ai),
            shortcut_errors: Vec::new(),
        });
    }

    /// `--ui-scenario settings-shortcuts`: the Shortcuts page with unapplied
    /// edits and a refused recording.
    pub(super) fn seed_settings_shortcuts_scenario(&mut self) {
        self.workspace.open_settings_tab();
        let mut draft = (**self.settings).clone();
        draft
            .shortcuts
            .insert("workspace.toggle_error_log".into(), Vec::new());
        draft.shortcuts.insert(
            "workspace.open_settings".into(),
            vec!["secondary-shift-o".into()],
        );
        draft.shortcuts.insert(
            "workspace.open_command_palette".into(),
            vec!["secondary-k".into(), "secondary-shift-p".into()],
        );
        self.settings_ui.scenario_seed = Some(ScenarioSeed {
            draft,
            page: Page::Shortcuts,
            shortcut_errors: vec![(
                "app.quit",
                t!("settings.shortcuts.conflict", title = t!("shortcut.title_workspace_close_tab")).into_owned(),
            )],
        });
    }

    fn settings_tab_id(&self) -> Option<u64> {
        self.workspace
            .tabs()
            .iter()
            .find(|tab| tab.kind == TabKind::Settings)
            .map(|tab| tab.id)
    }

    /// Pending (unapplied) edits exist.
    pub(super) fn settings_dirty(&self) -> bool {
        self.settings_ui
            .page
            .as_ref()
            .is_some_and(|page| page.is_dirty(&self.settings))
    }

    /// Close button, Escape and the tab's ✕: asks first when edits are pending.
    pub(super) fn request_close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.settings_tab_id() else {
            return;
        };
        self.confirm_close_tab(tab_id, window, cx);
    }

    /// "Discard changes?" with Discard / Cancel.
    pub(super) fn open_discard_settings_dialog(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            dialog
                .width(px(440.0))
                .title(t!("settings.discard.title"))
                .child(
                    div()
                        .debug_selector(|| "settings-discard-body".into())
                        .child(t!("settings.discard.body")),
                )
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text(t!("settings.discard.confirm")),
                )
                .confirm()
                .footer(
                    gpui_component::dialog::DialogFooter::new()
                        .child(
                            div()
                                .debug_selector(|| "settings-discard-cancel".into())
                                .child(
                                    gpui_component::dialog::DialogClose::new()
                                        .trigger(|button| button.label(t!("common.cancel"))),
                                ),
                        )
                        .child(
                            div()
                                .debug_selector(|| "settings-discard-confirm".into())
                                .child(gpui_component::dialog::DialogAction::new().child(
                                    Button::new("settings-discard")
                                        .label(t!("settings.discard.confirm"))
                                        .danger(),
                                )),
                        ),
                )
                .on_ok(move |_, _, cx| {
                    let _ = root.update(cx, |this, cx| {
                        this.close_tab(tab_id, cx);
                        cx.notify();
                    });
                    true
                })
        });
    }

    /// The interface language changed: what the open page's controls hold in the old language (the
    /// selects' option labels, the "Default" font, the placeholders) is made again.
    pub(super) fn settings_language_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The placeholders of inputs made earlier (sidebar search, open-tabs search) are in the old language.
        if let Some(input) = self.search_field.clone() {
            input.update(cx, |state, cx| state.set_placeholder(t!("sidebar.search"), window, cx));
        }
        if let Some(input) = self.shell.tab_bar.picker.input.clone() {
            input.update(cx, |state, cx| state.set_placeholder(t!("tab_bar.search_tabs"), window, cx));
        }
        if let Some(panel) = self.assistant.dock.panel.clone() {
            panel.update(cx, |panel, cx| panel.language_changed(window, cx));
        }
        self.assistant_sync(cx);
        if let Some(input) = self.driver_ui.search.clone() {
            input.update(cx, |state, cx| state.set_placeholder(t!("driver_manager.search_placeholder"), window, cx));
        }
        let Some(page) = self.settings_page_mut() else {
            return;
        };
        page.selects.clear();
        page.fonts[0] = default_font_label();
        let search = page.search.clone();
        let model_id = page.inputs.get("ai.model").cloned();
        let key_input = page.ai.key_input.clone();
        search.update(cx, |state, cx| {
            state.set_placeholder(t!("settings.search_placeholder"), window, cx)
        });
        if let Some(input) = key_input {
            input.update(cx, |state, cx| state.set_placeholder(t!("settings.ai.key_placeholder"), window, cx));
        }
        if let Some(input) = model_id {
            input.update(cx, |state, cx| {
                state.set_placeholder(t!("settings.model.id_placeholder"), window, cx)
            });
        }
    }

    // ---- draft edits ----------------------------------------------------------

    fn settings_page_mut(&mut self) -> Option<&mut SettingsPage> {
        self.settings_ui.page.as_mut()
    }

    /// Sets one draft value from a typed control; an invalid value is kept as
    /// an inline error and the draft keeps the last valid one.
    pub(super) fn settings_set(&mut self, id: &'static str, value: Value, cx: &mut Context<Self>) {
        let Some(descriptor) = registry::find(id) else {
            return;
        };
        let Some(page) = self.settings_page_mut() else {
            return;
        };
        match descriptor.set(&mut page.draft, value) {
            Ok(()) => {
                page.errors.remove(id);
            }
            Err(error) => {
                page.errors.insert(id, error.to_string());
            }
        }
        self.notify_pane_views(cx);
    }

    fn settings_edit_text(&mut self, id: &'static str, text: String, cx: &mut Context<Self>) {
        let Some(descriptor) = registry::find(id) else {
            return;
        };
        let value = match descriptor.kind {
            Kind::Number { .. } => match text.trim().parse::<f64>() {
                Ok(number) => Value::Number(number),
                Err(_) => {
                    if let Some(page) = self.settings_page_mut() {
                        page.errors.insert(id, t!("settings.error.not_a_number").into_owned());
                    }
                    self.notify_pane_views(cx);
                    return;
                }
            },
            Kind::Model => Value::Text(text.trim().to_owned()),
            _ => Value::Text(text),
        };
        self.settings_set(id, value, cx);
    }

    /// A Select was confirmed: `label` is an option label or a font family.
    fn settings_choose(&mut self, id: &'static str, label: &str, cx: &mut Context<Self>) {
        let Some(descriptor) = registry::find(id) else {
            return;
        };
        // The formatter tool can be chosen once it is installed.
        if id == "editor.formatter"
            && label == descriptor.option_text("sqruff")
            && self.formatter_tool_missing()
        {
            if let Some(page) = self.settings_page_mut() {
                page.errors.insert(id, t!("settings.error.install_sqruff").into_owned());
            }
            self.notify_pane_views(cx);
            return;
        }
        let value = match &descriptor.kind {
            Kind::Choice { options } => options
                .iter()
                .find(|(option, _)| descriptor.option_text(option) == label)
                .map(|(option, _)| Value::Choice(option)),
            Kind::Font => Some(Value::Text(if label == default_font_label().as_ref() {
                String::new()
            } else {
                label.to_owned()
            })),
            Kind::Model => Some(Value::Text(label.to_owned())),
            Kind::Zone => crate::time_zone::ZoneChoices::new(true)
                .zone_of(label)
                .map(|zone| Value::Text(zone.text().into_owned())),
            _ => None,
        };
        if let Some(value) = value {
            self.settings_set(id, value, cx);
        }
        if id == "ai.provider" {
            self.settings_provider_changed();
        } else if id == "ai.model" {
            // Picked from the list: the typed id box shows it.
            if let Some(page) = self.settings_page_mut() {
                page.resync.insert(id);
            }
        }
    }

    /// The Model and Base URL rows now show the entry of the provider just selected: a typed error
    /// belonged to the old one, and the address box takes the new text.
    fn settings_provider_changed(&mut self) {
        if let Some(page) = self.settings_page_mut() {
            for id in ["ai.model", "ai.base_url"] {
                page.errors.remove(id);
                page.resync.insert(id);
            }
            // A key typed for the old provider must not be saved as the new one's.
            page.ai.key_input = None;
        }
    }

    pub(super) fn settings_reset_one(&mut self, id: &'static str, cx: &mut Context<Self>) {
        let Some(descriptor) = registry::find(id) else {
            return;
        };
        if let Some(page) = self.settings_page_mut() {
            descriptor.reset(&mut page.draft);
            page.errors.remove(id);
            page.resync.insert(id);
        }
        if id == "ai.provider" {
            self.settings_provider_changed();
        }
        self.notify_pane_views(cx);
    }

    pub(super) fn settings_reset_section(&mut self, section: Section, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_page_mut() {
            registry::reset_section(&mut page.draft, section);
            if section == Section::Ai {
                // No row of the registry: the Skills section's switches go back on with the rest.
                page.draft.ai.skills_off.clear();
            }
            if section == Section::Query {
                page.draft.connection_types = ConnectionType::builtins();
                page.type_editor = None;
            }
            for descriptor in registry::visible(section) {
                page.errors.remove(descriptor.id);
                page.resync.insert(descriptor.id);
            }
        }
        self.notify_pane_views(cx);
    }

    pub(super) fn settings_reset_defaults(&mut self, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_page_mut() {
            registry::reset_all(&mut page.draft);
            page.draft.ai.skills_off.clear();
            page.draft.shortcuts.clear();
            page.shortcut_errors.clear();
            page.recording = None;
            page.draft.connection_types = ConnectionType::builtins();
            page.type_editor = None;
            page.errors.clear();
            page.resync
                .extend(registry::registry().iter().map(|descriptor| descriptor.id));
        }
        self.notify_pane_views(cx);
    }

    /// Apply: the draft becomes the app's settings. Refused while a value is
    /// invalid. Returns whether it was applied.
    pub(super) fn settings_apply(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(page) = self.settings_ui.page.as_ref() else {
            return false;
        };
        if page.has_errors() {
            return false;
        }
        let draft = page.draft.clone();
        self.apply_settings(draft, Some(window), cx);
        self.notify_pane_views(cx);
        true
    }

    /// Apply and Close.
    pub(super) fn settings_apply_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_apply(window, cx) {
            return;
        }
        if let Some(tab_id) = self.settings_tab_id() {
            self.close_tab(tab_id, cx);
            cx.notify();
        }
    }

    // ---- search and navigation --------------------------------------------------

    fn settings_search_changed(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_page_mut() {
            // Clearing the box (a jump, a nav click) keeps the highlight and
            // the scroll position; a new query starts over.
            if !text.trim().is_empty() {
                page.highlight = None;
                page.reveal = None;
                page.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
            }
            page.query = text;
        }
        self.notify_pane_views(cx);
    }

    /// Enter in the search box: jump to the first result.
    fn settings_jump_to_first_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = self
            .settings_ui
            .page
            .as_ref()
            .and_then(|page| registry::search(&page.query).first().map(|d| d.id));
        if let Some(id) = first {
            self.settings_jump_to(id, window, cx);
        }
    }

    /// Opens the page of setting `id`, clears the search and highlights the row.
    pub(super) fn settings_jump_to(
        &mut self,
        id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(descriptor) = registry::find(id) else {
            return;
        };
        self.settings_clear_search(window, cx);
        let Some(page) = self.settings_page_mut() else {
            return;
        };
        page.page = Page::Section(descriptor.section);
        page.highlight = Some(id);
        page.reveal = Some(id);
        self.notify_pane_views(cx);
    }

    pub(super) fn settings_go_to_page(&mut self, target: Page, cx: &mut Context<Self>) {
        // What is installed may have changed in the Driver Manager since the page was last seen.
        if target == Page::Section(Section::Editor) {
            self.scan_format_tools(cx);
        }
        if target == Page::SshProfiles {
            self.reload_ssh_profiles();
        }
        self.settings_skills_stale();
        if let Some(page) = self.settings_page_mut() {
            page.recording = None;
            page.page = target;
            page.highlight = None;
            page.reveal = None;
            page.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
        }
        self.notify_pane_views(cx);
    }

    // ---- controls ---------------------------------------------------------------

    /// Creates the control entities of `rows` that do not exist yet and
    /// rewrites the ones a reset touched.
    fn ensure_setting_controls(
        &mut self,
        rows: &[&'static SettingDescriptor],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(page) = self.settings_ui.page.as_mut() else {
            return;
        };
        let mut new_subscriptions = Vec::new();
        for &descriptor in rows {
            let id = descriptor.id;
            let value = descriptor.get(&page.draft);
            match (&descriptor.kind, &value) {
                (Kind::Number { min, max, step }, Value::Number(number)) => {
                    let input = match page.inputs.get(id) {
                        Some(input) => input.clone(),
                        None => {
                            let (min, max, step, text) =
                                (*min, *max, *step, format_number(*number));
                            let input = cx.new(|cx| {
                                InputState::new(window, cx)
                                    .default_value(text)
                                    .step(step)
                                    .min(min)
                                    .max(max)
                            });
                            new_subscriptions.push(subscribe_text(&input, id, window, cx));
                            page.inputs.insert(id, input.clone());
                            input
                        }
                    };
                    if page.resync.remove(id) {
                        let text = format_number(*number);
                        input.update(cx, |state, cx| state.set_value(text, window, cx));
                    }
                }
                (Kind::Text { .. }, Value::Text(text)) => {
                    let input = match page.inputs.get(id) {
                        Some(input) => input.clone(),
                        None => {
                            let text = text.clone();
                            let input =
                                cx.new(|cx| InputState::new(window, cx).default_value(text));
                            new_subscriptions.push(subscribe_text(&input, id, window, cx));
                            page.inputs.insert(id, input.clone());
                            input
                        }
                    };
                    if page.resync.remove(id) {
                        let text = text.clone();
                        input.update(cx, |state, cx| state.set_value(text, window, cx));
                    }
                }
                (Kind::Choice { options }, Value::Choice(choice)) => {
                    let labels: Vec<SharedString> = options
                        .iter()
                        .map(|(option, _)| SharedString::from(descriptor.option_text(option).into_owned()))
                        .collect();
                    let current = options
                        .iter()
                        .find(|(option, _)| option == choice)
                        .map(|(option, _)| SharedString::from(descriptor.option_text(option).into_owned()));
                    ensure_select(
                        page,
                        id,
                        labels,
                        current,
                        false,
                        window,
                        cx,
                        &mut new_subscriptions,
                    );
                }
                (Kind::Model, Value::Text(model)) => {
                    let provider = page.draft.ai.provider;
                    // Anthropic's row is the list alone. The others type the id (a server may not
                    // list its models), with the list as a helper to pick from.
                    let typed = provider.default_model().is_empty();
                    let mut labels: Vec<SharedString> = self
                        .assistant
                        .models_for(provider)
                        .into_iter()
                        .map(SharedString::from)
                        .collect();
                    // A provider that has no model chosen yet shows none.
                    let current =
                        (!model.trim().is_empty()).then(|| SharedString::from(model.clone()));
                    if typed {
                        let input = match page.inputs.get(id) {
                            Some(input) => input.clone(),
                            None => {
                                let text = model.clone();
                                let input = cx.new(|cx| {
                                    InputState::new(window, cx)
                                        .default_value(text)
                                        .placeholder(t!("settings.model.id_placeholder"))
                                });
                                new_subscriptions.push(subscribe_text(&input, id, window, cx));
                                page.inputs.insert(id, input.clone());
                                input
                            }
                        };
                        if page.resync.remove(id) {
                            let text = model.clone();
                            input.update(cx, |state, cx| state.set_value(text, window, cx));
                        }
                    } else if let Some(current) =
                        current.as_ref().filter(|current| !labels.contains(current))
                    {
                        // A model typed into the settings file stays selectable.
                        labels.push(current.clone());
                    }
                    // The helper shows the typed id only when the list has it.
                    let current = current.filter(|current| labels.contains(current));
                    // The list is the provider's own: reload it when the provider or its models changed.
                    let seen = (provider, self.assistant.models_version);
                    let reload = page.ai.models_seen != seen;
                    page.ai.models_seen = seen;
                    ensure_select(
                        page,
                        id,
                        labels.clone(),
                        current.clone(),
                        true,
                        window,
                        cx,
                        &mut new_subscriptions,
                    );
                    if reload {
                        if let Some(select) = page.selects.get(id) {
                            select.update(cx, |state, cx| {
                                state.set_items(labels.into(), window, cx);
                                match &current {
                                    Some(current) => state.set_selected_value(current, window, cx),
                                    None => state.set_selected_index(None, window, cx),
                                }
                            });
                        }
                    }
                }
                (Kind::Zone, Value::Text(zone)) => {
                    let choices = crate::time_zone::ZoneChoices::new(true);
                    let current = choices
                        .index_of(&crate::time_zone::Zone::from(zone.clone()))
                        .map(|row| choices.labels[row].clone());
                    ensure_select(
                        page,
                        id,
                        choices.labels,
                        current,
                        true,
                        window,
                        cx,
                        &mut new_subscriptions,
                    );
                }
                (Kind::Font, Value::Text(family)) => {
                    let mut labels = page.fonts.clone();
                    let current = if family.is_empty() {
                        default_font_label()
                    } else {
                        SharedString::from(family.clone())
                    };
                    if !labels.contains(&current) {
                        labels.push(current.clone());
                    }
                    ensure_select(
                        page,
                        id,
                        labels,
                        Some(current),
                        true,
                        window,
                        cx,
                        &mut new_subscriptions,
                    );
                }
                _ => {}
            }
        }
        page._subscriptions.extend(new_subscriptions);
        // What is left (a row that is not on this page) waits for the page it is on: the rows that
        // use `resync` drop their own entry.
    }

    fn render_setting_control(
        &self,
        descriptor: &'static SettingDescriptor,
        value: &Value,
        disabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = descriptor.id;
        let page = self
            .settings_ui
            .page
            .as_ref()
            .expect("settings page exists while rendering");
        match (&descriptor.kind, value) {
            (Kind::Toggle, Value::Bool(checked)) => div()
                .debug_selector(move || format!("setting-control-{id}"))
                .child(
                    Switch::new(SharedString::from(format!("setting-switch-{id}")))
                        .checked(*checked)
                        .disabled(disabled)
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            this.settings_set(id, Value::Bool(*checked), cx);
                        })),
                )
                .into_any_element(),
            (Kind::Number { .. }, _) => match page.inputs.get(id) {
                Some(input) => div()
                    .debug_selector(move || format!("setting-control-{id}"))
                    .w(px(NUMBER_WIDTH))
                    .child(NumberInput::new(input).small())
                    .into_any_element(),
                None => div().into_any_element(),
            },
            (Kind::Text { .. }, _) => match page.inputs.get(id) {
                Some(input) => div()
                    .debug_selector(move || format!("setting-control-{id}"))
                    .w(px(CONTROL_WIDTH))
                    .child(Input::new(input).small())
                    .into_any_element(),
                None => div().into_any_element(),
            },
            // The other providers' model: the id typed, and the list to pick it from.
            (Kind::Model, _) if page.draft.ai.provider.default_model().is_empty() => {
                match (page.inputs.get(id), page.selects.get(id)) {
                    (Some(input), Some(select)) => div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .debug_selector(move || format!("setting-control-{id}"))
                                .w(px(CONTROL_WIDTH))
                                .child(Input::new(input).small()),
                        )
                        .child(
                            div()
                                .debug_selector(move || format!("setting-pick-{id}"))
                                .w(px(CONTROL_WIDTH))
                                .child(
                                    Select::new(select)
                                        .small()
                                        .w(px(CONTROL_WIDTH))
                                        .placeholder(t!("settings.model.pick_placeholder"))
                                        .search_placeholder(t!("settings.model.search"))
                                        .menu_max_h(px(320.0)),
                                ),
                        )
                        .into_any_element(),
                    _ => div().into_any_element(),
                }
            }
            (Kind::Choice { .. } | Kind::Font | Kind::Model | Kind::Zone, _) => match page.selects.get(id) {
                Some(select) => div()
                    .debug_selector(move || format!("setting-control-{id}"))
                    .w(px(CONTROL_WIDTH))
                    .child(
                        Select::new(select)
                            .small()
                            .w(px(CONTROL_WIDTH))
                            .search_placeholder(if matches!(descriptor.kind, Kind::Model) {
                                t!("settings.model.search")
                            } else if matches!(descriptor.kind, Kind::Zone) {
                                t!("time_zone.search")
                            } else {
                                t!("settings.font.search")
                            })
                            .when(matches!(descriptor.kind, Kind::Model), |select| {
                                select.placeholder(t!("settings.model.choose"))
                            })
                            .menu_max_h(px(320.0)),
                    )
                    .into_any_element(),
                None => div().into_any_element(),
            },
            _ => div().into_any_element(),
        }
    }

    fn render_setting_row(
        &self,
        descriptor: &'static SettingDescriptor,
        breadcrumb: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = descriptor.id;
        let page = self
            .settings_ui
            .page
            .as_ref()
            .expect("settings page exists while rendering");
        let value = descriptor.get(&page.draft);
        let modified = value != descriptor.saved_value_for(&self.settings, &page.draft);
        let not_default = value != descriptor.default_in(&page.draft);
        let unavailable = descriptor.unavailable_reason(&page.draft);
        let highlighted = page.highlight == Some(id);
        let error = page.errors.get(id).cloned().or_else(|| {
            registry::cross_field_errors(&page.draft)
                .into_iter()
                .find(|(error_id, _)| *error_id == id)
                .map(|(_, message)| message.into_owned())
        });
        let control = self.render_setting_control(descriptor, &value, unavailable.is_some(), cx);
        // Beside a long text the control stays at its title, not halfway down.
        let long = descriptor.description_text().chars().count() > LONG_TEXT;
        div()
            .id(SharedString::from(format!("setting-row-{id}")))
            .group(format!("setting-row-{id}"))
            .debug_selector(move || format!("setting-{id}"))
            .flex()
            // Too narrow for the text and its control side by side: the control goes under the text, which then
            // has the row's whole width (not a column squeezed beside a wide input).
            .flex_wrap()
            .map(|this| if long { this.items_start() } else { this.items_center() })
            .justify_between()
            .gap_x(px(24.0))
            .gap_y(px(8.0))
            .px(px(12.0))
            .py(px(10.0))
            .when(highlighted, |this| this.bg(theme::accent_surface()))
            .child(
                div()
                    .debug_selector(move || format!("setting-text-{id}"))
                    .flex_1()
                    .min_w(px(SETTING_TEXT_MIN))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .min_h(px(TITLE_LINE))
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme::text())
                                    .child(descriptor.title_text()),
                            )
                            .child(
                                div()
                                    .debug_selector(move || format!("setting-modified-{id}"))
                                    .w(px(6.0))
                                    .h(px(6.0))
                                    .rounded_full()
                                    .flex_shrink_0()
                                    .when(modified, |this| this.bg(theme::accent())),
                            )
                            .when(not_default, |this| {
                                this.child(
                                    // Shown while the pointer is on the row: one on every changed row is too much to look at.
                                    div().opacity(0.0).group_hover(format!("setting-row-{id}"), |style| style.opacity(1.0)).child(
                                    Button::new(SharedString::from(format!("setting-reset-{id}")))
                                        .debug_selector(move || format!("setting-reset-{id}"))
                                        .icon(Icon::empty().path("icons/undo-2.svg").size(px(12.0)))
                                        .xsmall()
                                        .compact()
                                        .ghost()
                                        .tooltip(t!("settings.reset_to_default"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.settings_reset_one(id, cx);
                                        }))),
                                )
                            })
                            .when(breadcrumb, |this| {
                                this.child(
                                    Button::new(SharedString::from(format!("setting-goto-{id}")))
                                        .debug_selector(move || format!("setting-goto-{id}"))
                                        .label(format!(
                                            "{} \u{203A} {}",
                                            descriptor.section.title_text(),
                                            descriptor.group_text()
                                        ))
                                        .xsmall()
                                        .compact()
                                        .ghost()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.settings_jump_to(id, window, cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::text_muted())
                            .child(descriptor.description_text()),
                    )
                    .when_some(unavailable, |this, reason| {
                        this.child(
                            div()
                                .debug_selector(move || format!("setting-unavailable-{id}"))
                                .text_size(px(12.0))
                                .text_color(theme::text_faint())
                                .child(reason),
                        )
                    })
                    .when_some(error, |this, message| {
                        this.child(
                            div()
                                .debug_selector(move || format!("setting-error-{id}"))
                                .text_size(px(12.0))
                                .text_color(theme::danger())
                                .child(message),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .child(control)
            )
            .into_any_element()
    }

    fn render_settings_nav(&self, cx: &mut Context<Self>) -> AnyElement {
        let page = self
            .settings_ui
            .page
            .as_ref()
            .expect("settings page exists while rendering");
        let searching = !page.query.trim().is_empty();
        div()
            .debug_selector(|| "settings-nav".into())
            .w(px(NAV_WIDTH))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .border_r_1()
            .border_color(theme::border())
            .bg(theme::sidebar())
            .child(
                div().debug_selector(|| "settings-search".into()).child(
                    Input::new(&page.search)
                        .small()
                        .prefix(Icon::empty().path("icons/search.svg").size(px(14.0)))
                        .cleanable(true),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    // Security holds the master password on every platform (and, where the key can live
                    // in a file, where it is kept).
                    .children(Page::ALL.into_iter().map(|target| {
                        let key = target.key();
                        Button::new(SharedString::from(format!("settings-nav-{key}")))
                            .debug_selector(move || format!("settings-nav-{key}"))
                            // The label fills the button so it reads from the left
                            // (a plain `.label()` is centered).
                            .child(Icon::new(target.icon()).size(px(15.0)).flex_shrink_0().text_color(theme::text_muted()))
                            .child(
                                div()
                                    .debug_selector(move || format!("settings-nav-label-{key}"))
                                    .pl(px(4.0))
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .text_left()
                                    .child(target.title()),
                            )
                            .w_full()
                            .ghost()
                            .selected(!searching && page.page == target)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.settings_clear_search(window, cx);
                                this.settings_go_to_page(target, cx);
                            }))
                    })),
            )
            .into_any_element()
    }

    /// Empties the search box (a nav click leaves the results view).
    fn settings_clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = self.settings_page_mut() else {
            return;
        };
        if page.query.is_empty() {
            return;
        }
        page.query.clear();
        let search = page.search.clone();
        search.update(cx, |state, cx| state.set_value("", window, cx));
    }

    fn render_section_heading(
        &self,
        title: impl Into<SharedString>,
        section: Option<Section>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .items_center()
            .justify_between()
            .pb(px(4.0))
            .child(
                div()
                    .text_size(px(20.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(title.into()),
            )
            .when_some(section, |this, section| {
                this.child(
                    Button::new(SharedString::from(format!(
                        "settings-reset-section-{}",
                        section.key()
                    )))
                    .debug_selector(move || format!("settings-reset-section-{}", section.key()))
                    .label(t!("settings.reset_section"))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings_reset_section(section, cx);
                    })),
                )
            })
            .into_any_element()
    }

    fn render_settings_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let scanning = self.format_ui.scan.is_none();
        let reveal = self.settings_page_mut().and_then(|page| {
            if scanning && page.page == Page::Section(Section::Editor) {
                page.reveal
            } else {
                page.reveal.take()
            }
        });
        let page = self
            .settings_ui
            .page
            .as_ref()
            .expect("settings page exists while rendering");
        let rows = page.rows();
        let searching = !page.query.trim().is_empty();
        let target = page.page;
        let query = page.query.trim().to_owned();
        let scroll = page.scroll.clone();
        self.ensure_setting_controls(&rows, window, cx);
        if !searching && target == Page::Section(Section::Query) {
            self.ensure_type_editor(window, cx);
        }
        // The first time the Editor page is painted, look for the formatters (later visits look again).
        if !searching
            && target == Page::Section(Section::Editor)
            && self.format_ui.scan.is_none()
            && self.format_ui.scan_task.is_none()
        {
            self.scan_format_tools(cx);
        }
        let ai_page = !searching && target == Page::Section(Section::Ai);

        let mut content: Vec<AnyElement> = Vec::new();
        if searching {
            content.push(self.render_section_heading(t!("settings.search_results"), None, cx));
            content.push(
                div()
                    .debug_selector(|| "settings-result-count".into())
                    .pb(px(10.0))
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(match rows.len() {
                        1 => t!("settings.found_one", query = query),
                        count => t!("settings.found_other", count = count, query = query),
                    }.into_owned())
                    .into_any_element(),
            );
            let found = rows.iter().map(|descriptor| self.render_setting_row(descriptor, true, cx)).collect();
            push_card(&mut content, found);
            let found = self.matching_shortcuts(&query);
            if !found.is_empty() {
                content.push(
                    group_heading(t!("settings.shortcuts_found", count = found.len()).into_owned())
                        .debug_selector(|| "settings-shortcut-results".into())
                        .into_any_element(),
                );
                let found = found.into_iter().map(|def| self.render_shortcut_row(def, true, cx)).collect();
                push_card(&mut content, found);
            }
        } else {
            match target {
                Page::Section(section) => {
                    content.push(self.render_section_heading(section.title_text(), Some(section), cx));
                    if ai_page {
                        content.push(
                            div().h(px(12.0)).into_any_element(),
                        );
                        push_card(&mut content, vec![self.render_ai_key_row(window, cx)]);
                    }
                    let mut groups: Vec<(&'static str, Vec<&'static SettingDescriptor>)> =
                        Vec::new();
                    for descriptor in &rows {
                        match groups
                            .iter_mut()
                            .find(|(group, _)| *group == descriptor.group)
                        {
                            Some((_, members)) => members.push(descriptor),
                            None => groups.push((descriptor.group, vec![descriptor])),
                        }
                    }
                    for (group, descriptors) in groups {
                        content.push(group_heading(registry::group_text(group)).into_any_element());
                        let mut card: Vec<AnyElement> = Vec::new();
                        for descriptor in descriptors {
                            if reveal == Some(descriptor.id) {
                                scroll.scroll_to_item(content.len() + card.len());
                            }
                            card.push(self.render_setting_row(descriptor, false, cx));
                        }
                        if section == Section::Ai && group == "Model" {
                            card.push(self.render_ai_models_row(cx));
                        }
                        if section == Section::Ai && group == "Conversations" {
                            card.push(self.render_ai_conversations_row(cx));
                        }
                        if section == Section::Editor && group == "Format SQL" {
                            card.push(self.render_format_tools_row(cx));
                        }
                        push_card(&mut content, card);
                    }
                    if section == Section::Ai {
                        #[cfg(any(test, feature = "ui-scenarios"))]
                        if self.assistant.scenario_scroll_skills {
                            scroll.scroll_to_top_of_item(content.len());
                        }
                        content.push(self.render_ai_skills_section(cx));
                        // Room below, so that the scene's section can stand at the top.
                        #[cfg(any(test, feature = "ui-scenarios"))]
                        if self.assistant.scenario_scroll_skills {
                            content.push(div().h(window.viewport_size().height).into_any_element());
                        }
                    }
                    if section == Section::Query {
                        content.push(self.render_connection_types(cx));
                    }
                }
                Page::Shortcuts => content.extend(self.render_shortcuts_page(cx)),
                Page::Security => {
                    content.push(self.render_section_heading(t!("settings.nav.security"), None, cx));
                    let rows = vec![self.render_security_page(cx), self.render_master_password_section(window, cx)];
                    content.push(div().h(px(12.0)).into_any_element());
                    push_card(&mut content, rows);
                }
                Page::Drivers => {
                    content.push(self.render_section_heading(t!("settings.nav.drivers"), None, cx));
                    content.push(div().h(px(12.0)).into_any_element());
                    push_card(&mut content, vec![self.render_drivers_page(cx)]);
                }
                Page::SshProfiles => {
                    content.push(self.render_section_heading(t!("ssh_profiles.nav"), None, cx));
                    content.push(self.render_ssh_profiles_page(cx));
                }
                Page::Snippets => {
                    content.push(self.render_section_heading(t!("snippets.nav"), None, cx));
                    content.push(self.render_snippets_page(cx));
                }
                Page::About => {
                    content.push(self.render_section_heading(t!("settings.nav.about"), None, cx));
                    content.push(div().h(px(12.0)).into_any_element());
                    push_card(&mut content, vec![div().py(px(8.0)).child(self.render_about_page()).into_any_element()]);
                }
            }
        }
        // The page scrolls by the handle it holds, which `overflow_y_scrollbar` would not let it do
        // (its wrapper keeps one of its own); the bounce and the scrollbar are what that wrapper draws.
        let area = div()
            .id("settings-content")
            .debug_selector(|| "settings-content".into())
            .size_full()
            .flex()
            .flex_col()
            .px(px(24.0))
            .py(px(16.0))
            .overflow_y_scroll()
            .lock_scroll_axis()
            .track_scroll(&scroll)
            // Direct children, so that the handle can scroll to one; none shrinks to fit the window.
            .children(content.into_iter().map(|row| div().flex_none().w_full().max_w(px(CONTENT_MAX)).flex().flex_col().child(row)));
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(gpui_base::ScrollBounce::new("settings-content-bounce", &scroll, area))
            .vertical_scrollbar(&scroll)
            .into_any_element()
    }

    fn render_drivers_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let developer = self.driver_ui.developer_mode;
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(16.0))
                    .px(px(12.0))
                    .py(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(13.0)).text_color(theme::text()).child(t!("settings.developer.title")))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme::text_muted())
                                    .child(t!("settings.developer.description")),
                            ),
                    )
                    .child(
                        div().flex_shrink_0().debug_selector(|| "settings-developer-mode".into()).child(
                            Switch::new("settings-developer-switch")
                                .checked(developer)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.request_developer_mode(window, cx);
                                })),
                        ),
                    ),
            )
            .child(
                div().flex().px(px(12.0)).pb(px(12.0)).child(
                    Button::new("settings-open-driver-manager")
                        .debug_selector(|| "settings-open-driver-manager".into())
                        .label(t!("settings.developer.open_driver_manager"))
                        .compact()
                        .on_click(cx.listener(|this, _, _, cx| this.open_driver_manager(cx))),
                ),
            )
            .into_any_element()
    }

    fn render_about_page(&self) -> AnyElement {
        let path = self.settings_ui.path.as_ref().map_or_else(
            || t!("settings.about.not_saved").into_owned(),
            |path| path.display().to_string(),
        );
        let line = |label: std::borrow::Cow<'static, str>, value: String| {
            div()
                .flex()
                .gap(px(12.0))
                .px(px(12.0))
                .py(px(4.0))
                .text_size(px(12.0))
                .child(
                    div()
                        .w(px(110.0))
                        .text_color(theme::text_muted())
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme::text())
                        .child(value),
                )
        };
        div()
            .debug_selector(|| "settings-about".into())
            .flex()
            .flex_col()
            .child(line(t!("settings.about.version"), env!("CARGO_PKG_VERSION").to_owned()))
            .child(line(t!("settings.about.settings_file"), path))
            .child(
                div()
                    .flex()
                    .gap(px(12.0))
                    .px(px(12.0))
                    .py(px(4.0))
                    .text_size(px(12.0))
                    .child(div().w(px(110.0)).text_color(theme::text_muted()).child(t!("settings.about.sponsor")))
                    // A flex row keeps the button as wide as its label, at the start of the column.
                    .child(div().flex_1().min_w_0().flex().child(super::menus::sponsor_link("settings-about-sponsor"))),
            )
            .into_any_element()
    }

    fn render_settings_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let page = self
            .settings_ui
            .page
            .as_ref()
            .expect("settings page exists while rendering");
        let dirty = page.is_dirty(&self.settings);
        let invalid = page.has_errors();
        div()
            .debug_selector(|| "settings-footer".into())
            .h(px(48.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(16.0))
            .border_t_1()
            .border_color(theme::border())
            .bg(theme::chrome())
            .child(
                Button::new("settings-reset-defaults")
                    .debug_selector(|| "settings-reset-defaults".into())
                    .label(t!("settings.footer.reset_defaults"))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| this.settings_reset_defaults(cx))),
            )
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.0))
                    .text_color(if invalid {
                        theme::danger()
                    } else {
                        theme::text_muted()
                    })
                    .debug_selector(|| "settings-status".into())
                    .child(if invalid {
                        t!("settings.footer.fix_values")
                    } else if dirty {
                        t!("settings.footer.not_applied")
                    } else {
                        "".into()
                    }),
            )
            .child(
                Button::new("settings-close")
                    .debug_selector(|| "settings-close".into())
                    .label(t!("common.close"))
                    .compact()
                    .on_click(
                        cx.listener(|this, _, window, cx| this.request_close_settings(window, cx)),
                    ),
            )
            .child(
                Button::new("settings-apply")
                    .debug_selector(|| "settings-apply".into())
                    .label(t!("settings.footer.apply"))
                    .compact()
                    .disabled(!dirty || invalid)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.settings_apply(window, cx);
                    })),
            )
            .child(
                Button::new("settings-apply-close")
                    .debug_selector(|| "settings-apply-close".into())
                    .label(t!("settings.footer.apply_close"))
                    .compact()
                    .primary()
                    .disabled(invalid)
                    .on_click(
                        cx.listener(|this, _, window, cx| {
                            this.settings_apply_and_close(window, cx)
                        }),
                    ),
            )
            .into_any_element()
    }

    /// The content of the Settings tab.
    pub(super) fn render_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_settings_page(window, cx);
        let focus = self
            .settings_ui
            .page
            .as_ref()
            .map(|page| page.focus.clone())
            .expect("settings page created above");
        // A dismissed dialog (Discard changes?) leaves nothing focused; Escape
        // and the other page shortcuts need the page back in the focus path.
        if window.focused(cx).is_none() && !window.has_active_dialog(cx) {
            window.focus(&focus, cx);
        }
        let nav = self.render_settings_nav(cx);
        let content = self.render_settings_content(window, cx);
        let footer = self.render_settings_footer(cx);
        div()
            .key_context("settings")
            .track_focus(&focus)
            .debug_selector(|| "settings-page".into())
            .on_action(cx.listener(|this, _: &CloseSettings, window, cx| {
                this.request_close_settings(window, cx);
            }))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(div().flex().flex_1().min_h_0().child(nav).child(content))
            .child(footer)
            .into_any_element()
    }
}

// ---- connection types ------------------------------------------------------------

impl AppRoot {
    /// Builds the name / color inputs for the type the editor shows.
    fn ensure_type_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = self.settings_ui.page.as_ref() else {
            return;
        };
        let Some(ty) = page.selected_connection_type() else {
            return;
        };
        if page
            .type_editor
            .as_ref()
            .is_some_and(|editor| editor.id == ty.id)
        {
            return;
        }
        let (id, name, color, agent_level) = (
            ty.id.clone(),
            ty.name.clone(),
            ty.color.clone(),
            ty.agent_access,
        );
        let (changes_level, production) =
            (crate::agent_changes::level_of(ty.agent_changes.as_deref()), ty.is_production());
        let name_input = cx.new(|cx| InputState::new(window, cx).default_value(name));
        let color_input = cx.new(|cx| InputState::new(window, cx).default_value(color));
        let subscribe = |input: &Entity<InputState>,
                         edit: fn(&mut AppRoot, &str, String, &mut Context<AppRoot>),
                         window: &mut Window,
                         cx: &mut Context<AppRoot>| {
            let type_id = id.clone();
            cx.subscribe_in(
                input,
                window,
                move |this: &mut AppRoot, input: &Entity<InputState>, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        let text = input.read(cx).value().to_string();
                        edit(this, &type_id, text, cx);
                    }
                },
            )
        };
        let agent = agent_select(&AgentLevel::ALL, Some(agent_level), window, cx);
        let agent_subscription = {
            let type_id = id.clone();
            cx.subscribe_in(
                &agent,
                window,
                move |this: &mut AppRoot, _, event: &SelectEvent<Vec<AgentChoice>>, _, cx| {
                    if let SelectEvent::Confirm(Some(level)) = event {
                        this.settings_type_set_agent(&type_id, *level, cx);
                    }
                },
            )
        };
        let changes = crate::agent_changes::changes_select(
            changes_level,
            crate::agent_changes::Scope::Type,
            std::rc::Rc::new(std::cell::Cell::new(production)),
            window,
            cx,
        );
        let changes_subscription = {
            let type_id = id.clone();
            cx.subscribe_in(
                &changes,
                window,
                move |this: &mut AppRoot, _, event: &SelectEvent<Vec<crate::agent_changes::ChangesChoice>>, _, cx| {
                    if let SelectEvent::Confirm(Some(level)) = event {
                        this.settings_type_set_changes(&type_id, *level, cx);
                    }
                },
            )
        };
        let subscriptions = vec![
            subscribe(&name_input, Self::settings_type_set_name, window, cx),
            subscribe(&color_input, Self::settings_type_set_color, window, cx),
            agent_subscription,
            changes_subscription,
        ];
        if let Some(page) = self.settings_ui.page.as_mut() {
            page.type_editor = Some(TypeEditor {
                id,
                name: name_input,
                color: color_input,
                changes,
                agent,
                _subscriptions: subscriptions,
            });
        }
    }

    fn settings_type_mut(&mut self, id: &str) -> Option<&mut ConnectionType> {
        self.settings_ui
            .page
            .as_mut()?
            .draft
            .connection_types
            .iter_mut()
            .find(|ty| ty.id == id)
    }

    fn settings_type_set_name(&mut self, id: &str, text: String, cx: &mut Context<Self>) {
        if let Some(ty) = self.settings_type_mut(id) {
            ty.name = text;
        }
        self.notify_pane_views(cx);
    }

    fn settings_type_set_color(&mut self, id: &str, text: String, cx: &mut Context<Self>) {
        if let Some(ty) = self.settings_type_mut(id) {
            ty.color = text.trim().to_ascii_lowercase();
        }
        self.notify_pane_views(cx);
    }

    pub(super) fn settings_type_set_agent(
        &mut self,
        id: &str,
        level: AgentLevel,
        cx: &mut Context<Self>,
    ) {
        if let Some(ty) = self.settings_type_mut(id) {
            ty.agent_access = level;
        }
        self.notify_pane_views(cx);
    }

    /// Sets the type's "Ask before agent changes" level (`None`: Default). `never` is refused for a
    /// production type, as the select does.
    pub(super) fn settings_type_set_changes(
        &mut self,
        id: &str,
        level: crate::agent_changes::Level,
        cx: &mut Context<Self>,
    ) {
        if let Some(ty) = self.settings_type_mut(id) {
            if !(ty.is_production() && level == Some(connection::ApprovalLevel::Never)) {
                ty.agent_changes = level.map(|level| level.id().to_owned());
            }
        }
        self.notify_pane_views(cx);
    }

    pub(super) fn settings_type_set_flag(
        &mut self,
        id: &str,
        flag: PresetFlag,
        value: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(ty) = self.settings_type_mut(id) {
            flag.set(ty, value);
        }
        self.notify_pane_views(cx);
    }

    pub(super) fn settings_select_type(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_page_mut() {
            page.selected_type = id.to_owned();
        }
        self.notify_pane_views(cx);
    }

    /// Adds a custom type (copying Development's presets) and selects it.
    pub(super) fn settings_add_type(&mut self, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_page_mut() {
            let types = &mut page.draft.connection_types;
            let ty = ConnectionType {
                id: ConnectionType::new_custom_id(types),
                name: ConnectionType::new_custom_name(types),
                ..ConnectionType::default()
            };
            page.selected_type = ty.id.clone();
            types.push(ty);
        }
        self.notify_pane_views(cx);
    }

    /// Removes a custom type; connections that used it fall back to no type.
    pub(super) fn settings_delete_type(&mut self, id: &str, cx: &mut Context<Self>) {
        if connection::is_builtin_id(id) {
            return;
        }
        if let Some(page) = self.settings_page_mut() {
            page.draft.connection_types.retain(|ty| ty.id != id);
            page.selected_type.clear();
            page.type_editor = None;
        }
        self.notify_pane_views(cx);
    }

    fn render_connection_types(&self, cx: &mut Context<Self>) -> AnyElement {
        let page = self
            .settings_ui
            .page
            .as_ref()
            .expect("settings page exists while rendering");
        let selected_id = page.selected_connection_type().map(|ty| ty.id.clone());
        let errors = connection::type_errors(&page.draft.connection_types);
        let list = div()
            .debug_selector(|| "connection-types-list".into())
            .w(px(190.0))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(page.draft.connection_types.iter().map(|ty| {
                let id = ty.id.clone();
                let modified = self.settings.connection_type(&ty.id) != Some(ty);
                let selector_id = id.clone();
                let click_id = id.clone();
                Button::new(SharedString::from(format!("connection-type-{id}")))
                    .debug_selector(move || format!("connection-type-row-{selector_id}"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .size(px(8.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(connection_policy::type_color(ty)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .text_left()
                                    .child(if ty.name.trim().is_empty() {
                                        t!("settings.types.unnamed").into_owned()
                                    } else {
                                        ty.name.clone()
                                    }),
                            )
                            .when(modified, |this| {
                                this.child(div().size(px(6.0)).rounded_full().bg(theme::accent()))
                            }),
                    )
                    .w_full()
                    .ghost()
                    .selected(selected_id.as_deref() == Some(id.as_str()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings_select_type(&click_id, cx);
                    }))
            }))
            .child(
                Button::new("connection-type-add")
                    .debug_selector(|| "connection-type-add".into())
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(Icon::new(IconName::Plus).size(px(14.0)))
                            .child(t!("settings.types.add")),
                    )
                    .w_full()
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| this.settings_add_type(cx))),
            );
        let editor = match page
            .selected_connection_type()
            .zip(page.type_editor.as_ref())
        {
            Some((ty, editor)) if editor.id == ty.id => {
                self.render_type_editor(ty, editor, &errors, cx)
            }
            _ => div().into_any_element(),
        };
        div()
            .debug_selector(|| "connection-types".into())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(group_heading(t!("settings.types.heading")))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(t!("settings.types.help")),
            )
            .child(div().flex().items_start().gap(px(16.0)).p(px(12.0)).rounded(px(8.0)).border_1().border_color(theme::border()).child(list).child(editor))
            .into_any_element()
    }

    fn render_type_editor(
        &self,
        ty: &ConnectionType,
        editor: &TypeEditor,
        errors: &[(String, connection::TypeError)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let builtin = ty.is_builtin();
        let error = errors
            .iter()
            .find(|(id, _)| *id == ty.id)
            .map(|(_, error)| error.to_string());
        let field = |label: std::borrow::Cow<'static, str>, control: AnyElement| {
            div()
                .flex()
                .items_center()
                .gap(px(12.0))
                .child(
                    div()
                        .w(px(70.0))
                        .flex_shrink_0()
                        .text_size(px(13.0))
                        .text_color(theme::text())
                        .child(label),
                )
                .child(control)
        };
        let id = ty.id.clone();
        div()
            .debug_selector(|| "connection-type-editor".into())
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(field(
                t!("settings.types.name"),
                div()
                    .debug_selector(|| "connection-type-name".into())
                    .w(px(CONTROL_WIDTH))
                    .child(Input::new(&editor.name).small().disabled(builtin))
                    .into_any_element(),
            ))
            .child(field(
                t!("settings.types.color"),
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .debug_selector(|| "connection-type-color".into())
                            .w(px(120.0))
                            .child(Input::new(&editor.color).small()),
                    )
                    .child(
                        div()
                            .debug_selector(|| "connection-type-swatch".into())
                            .size(px(18.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(theme::border())
                            .bg(connection_policy::type_color(ty)),
                    )
                    .into_any_element(),
            ))
            .when_some(error, |this, message| {
                this.child(
                    div()
                        .debug_selector(|| "connection-type-error".into())
                        .text_size(px(12.0))
                        .text_color(theme::danger())
                        .child(message),
                )
            })
            .children(PresetFlag::ALL.into_iter().map(|flag| {
                let id = id.clone();
                div()
                    .debug_selector(move || format!("connection-type-preset-{}", flag.key()))
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(16.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .text_size(px(13.0))
                                    .text_color(theme::text())
                                    .child(flag.title()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme::text_muted())
                                    .child(flag.description()),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(move || format!("connection-type-flag-{}", flag.key()))
                            .flex_shrink_0()
                            .child(
                                Switch::new(SharedString::from(format!("connection-type-switch-{}", flag.key())))
                                    // Returning to auto-commit is part of smart commit: without it the switch is off (what
                                    // was chosen is kept, and shows again when smart commit is on).
                                    .checked(flag.get(ty) && (flag != PresetFlag::SmartCommitRecover || ty.smart_commit))
                                    .disabled(flag == PresetFlag::SmartCommitRecover && !ty.smart_commit)
                                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                        this.settings_type_set_flag(&id, flag, *checked, cx);
                                    })),
                            ),
                    )
            }))
            .child(
                div()
                    .debug_selector(|| "connection-type-agent".into())
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .justify_between()
                    .gap(px(16.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(SETTING_TEXT_MIN))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(13.0)).text_color(theme::text()).child(t!("settings.types.agent_access")))
                            .child(
                                div().text_size(px(12.0)).text_color(theme::text_muted()).child(
                                    t!("settings.types.agent_access_help"),
                                ),
                            )
                            .child(
                                div()
                                    .debug_selector(|| "connection-type-agent-explanation".into())
                                    .text_size(px(12.0))
                                    .text_color(theme::text_faint())
                                    .child(ty.agent_access.description()),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(|| "connection-type-agent-select".into())
                            .flex_shrink_0()
                            .w(px(160.0))
                            .child(Select::new(&editor.agent).menu_width(px(400.0))),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "connection-type-changes".into())
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .justify_between()
                    .gap(px(16.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(SETTING_TEXT_MIN))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(13.0)).text_color(theme::text()).child(t!("agent_changes.title")))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme::text_muted())
                                    .child(t!("agent_changes.type_help")),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(|| "connection-type-changes-select".into())
                            .flex_shrink_0()
                            .w(px(220.0))
                            .child(Select::new(&editor.changes).menu_width(px(560.0))),
                    ),
            )
            .when(!builtin, |this| {
                let id = id.clone();
                this.child(
                    div().child(
                        Button::new("connection-type-delete")
                            .debug_selector(|| "connection-type-delete".into())
                            .label(t!("settings.types.delete"))
                            .compact()
                            .danger()
                            .on_click(cx.listener(move |this, _, _, cx| this.settings_delete_type(&id, cx))),
                    ),
                )
            })
            .into_any_element()
    }
}

fn subscribe_text(
    input: &Entity<InputState>,
    id: &'static str,
    window: &mut Window,
    cx: &mut Context<AppRoot>,
) -> Subscription {
    cx.subscribe_in(
        input,
        window,
        move |this: &mut AppRoot, input: &Entity<InputState>, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                let text = input.read(cx).value().to_string();
                this.settings_edit_text(id, text, cx);
            }
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn ensure_select(
    page: &mut SettingsPage,
    id: &'static str,
    labels: Vec<SharedString>,
    current: Option<SharedString>,
    searchable: bool,
    window: &mut Window,
    cx: &mut Context<AppRoot>,
    subscriptions: &mut Vec<Subscription>,
) {
    let position = current
        .as_ref()
        .and_then(|current| labels.iter().position(|label| label == current));
    let select = match page.selects.get(id) {
        Some(select) => select.clone(),
        None => {
            let select = cx.new(|cx| {
                SelectState::new(
                    SearchableVec::new(labels),
                    position.map(|row| IndexPath::default().row(row)),
                    window,
                    cx,
                )
                .searchable(searchable)
            });
            subscriptions.push(cx.subscribe_in(
                &select,
                window,
                move |this: &mut AppRoot,
                      _: &ChoiceSelect,
                      event: &SelectEvent<SearchableVec<SharedString>>,
                      _,
                      cx| {
                    let SelectEvent::Confirm(Some(label)) = event else {
                        return;
                    };
                    this.settings_choose(id, label, cx);
                },
            ));
            page.selects.insert(id, select.clone());
            return;
        }
    };
    // A reset, a rebase or another provider moved the draft: show it.
    match current {
        Some(current) if select.read(cx).selected_value() != Some(&current) => {
            select.update(cx, |state, cx| {
                state.set_selected_value(&current, window, cx)
            });
        }
        None if select.read(cx).selected_value().is_some() => {
            select.update(cx, |state, cx| state.set_selected_index(None, window, cx));
        }
        _ => {}
    }
}

// ---- shortcuts ---------------------------------------------------------------------

impl AppRoot {
    /// The actions whose title, category or chord matches `query`, judged on
    /// the draft.
    fn matching_shortcuts(&self, query: &str) -> Vec<&'static shortcuts::ShortcutDef> {
        let Some(page) = self.settings_ui.page.as_ref() else {
            return Vec::new();
        };
        shortcuts::all()
            .filter(|def| shortcuts::matches(def, &page.draft.shortcuts, query))
            .collect()
    }

    /// Starts recording a chord for `id` (replacing `slot`, or adding one).
    /// The next keystroke is taken instead of running its action.
    pub(super) fn shortcut_start_record(
        &mut self,
        id: &'static str,
        slot: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        let intercept = cx.intercept_keystrokes(move |event, _, cx| {
            let stroke = event.keystroke.clone();
            let taken = weak
                .update(cx, |this, cx| this.shortcut_captured(&stroke, cx))
                .unwrap_or(false);
            if taken {
                cx.stop_propagation();
            }
        });
        let Some(page) = self.settings_page_mut() else {
            return;
        };
        page.shortcut_errors.remove(id);
        page.recording = Some(Recording {
            id,
            slot,
            _intercept: intercept,
        });
        // Keys go to the page, not to a text field that would also type them.
        let focus = page.focus.clone();
        window.focus(&focus, cx);
        self.notify_pane_views(cx);
    }

    /// A keystroke arrived while recording. Returns whether it was consumed
    /// (a lone modifier is, so the chord can still be completed). Leaving the
    /// Settings tab ends the recording without consuming anything.
    pub(super) fn shortcut_captured(
        &mut self,
        stroke: &gpui::Keystroke,
        cx: &mut Context<Self>,
    ) -> bool {
        let on_settings = self
            .workspace
            .active_tab()
            .is_some_and(|tab| tab.kind == TabKind::Settings);
        let Some(page) = self.settings_page_mut() else {
            return false;
        };
        let Some((id, slot)) = page
            .recording
            .as_ref()
            .map(|recording| (recording.id, recording.slot))
        else {
            return false;
        };
        if !on_settings {
            page.recording = None;
            return false;
        }
        match shortcuts::record(stroke) {
            Ok(shortcuts::Recorded::Modifier) => return true,
            Ok(shortcuts::Recorded::Cancel) => page.recording = None,
            Ok(shortcuts::Recorded::Chord(chord)) => {
                page.recording = None;
                if let Some(def) = shortcuts::find(id) {
                    match shortcuts::assign(&mut page.draft.shortcuts, def, chord, slot) {
                        Ok(()) => {
                            page.shortcut_errors.remove(id);
                        }
                        Err(error) => {
                            page.shortcut_errors.insert(id, error.to_string());
                        }
                    }
                }
            }
            Err(error) => {
                page.recording = None;
                page.shortcut_errors.insert(id, error.to_string());
            }
        }
        self.notify_pane_views(cx);
        true
    }

    pub(super) fn shortcut_remove(
        &mut self,
        id: &'static str,
        slot: usize,
        cx: &mut Context<Self>,
    ) {
        if let (Some(page), Some(def)) = (self.settings_page_mut(), shortcuts::find(id)) {
            shortcuts::remove(&mut page.draft.shortcuts, def, slot);
            page.shortcut_errors.remove(id);
        }
        self.notify_pane_views(cx);
    }

    pub(super) fn shortcut_reset(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if let (Some(page), Some(def)) = (self.settings_page_mut(), shortcuts::find(id)) {
            shortcuts::reset(&mut page.draft.shortcuts, def);
            page.shortcut_errors.remove(id);
            if page
                .recording
                .as_ref()
                .is_some_and(|recording| recording.id == id)
            {
                page.recording = None;
            }
        }
        self.notify_pane_views(cx);
    }

    pub(super) fn shortcuts_reset_all(&mut self, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_page_mut() {
            page.draft.shortcuts.clear();
            page.shortcut_errors.clear();
            page.recording = None;
        }
        self.notify_pane_views(cx);
    }

    fn render_shortcuts_page(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut content: Vec<AnyElement> = Vec::new();
        content.push(
            div()
                .flex()
                .items_center()
                .justify_between()
                .pb(px(4.0))
                .child(
                    div()
                        .text_size(px(20.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(t!("settings.nav.shortcuts")),
                )
                .child(
                    Button::new("shortcuts-reset-all")
                        .debug_selector(|| "shortcuts-reset-all".into())
                        .label(t!("settings.shortcuts.reset_all"))
                        .compact()
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| this.shortcuts_reset_all(cx))),
                )
                .into_any_element(),
        );
        content.push(
            div()
                .text_size(px(12.0))
                .text_color(theme::text_muted())
                .child(t!("settings.shortcuts.intro"))
                .into_any_element(),
        );
        let mut categories: Vec<&'static str> = Vec::new();
        for def in shortcuts::all() {
            if !categories.contains(&def.category) {
                categories.push(def.category);
            }
        }
        for category in categories {
            content.push(
                group_heading(shortcuts::category_text(category)).into_any_element(),
            );
            let rows = shortcuts::all()
                .filter(|def| def.category == category)
                .map(|def| self.render_shortcut_row(def, false, cx))
                .collect();
            push_card(&mut content, rows);
        }
        content
    }

    fn render_shortcut_row(
        &self,
        def: &'static shortcuts::ShortcutDef,
        // Among search results: under its own heading the category would only repeat it.
        show_category: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = def.id;
        let page = self
            .settings_ui
            .page
            .as_ref()
            .expect("settings page exists while rendering");
        let macos = cfg!(target_os = "macos");
        let chords = def.effective(&page.draft.shortcuts);
        let modified = chords != def.effective(&self.settings.shortcuts);
        let not_default = def.is_modified(&page.draft.shortcuts);
        let error = page.shortcut_errors.get(id).cloned();
        let recording = page
            .recording
            .as_ref()
            .filter(|recording| recording.id == id);
        let controls = if !def.editable {
            // The keys it answers to, then why they cannot be changed.
            div()
                .debug_selector(move || format!("shortcut-fixed-{id}"))
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(px(12.0))
                .children(chords.iter().map(|chord| {
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme::border())
                        .text_color(theme::text_muted())
                        .child(shortcuts::display(chord, macos))
                }))
                .child(div().text_color(theme::text_faint()).child(t!("settings.shortcuts.fixed")))
                .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .children(chords.iter().enumerate().map(|(slot, chord)| {
                    let capturing = recording.is_some_and(|recording| recording.slot == Some(slot));
                    let label = if capturing {
                        t!("settings.shortcuts.press_keys").into_owned()
                    } else {
                        shortcuts::display(chord, macos)
                    };
                    div()
                        .flex()
                        .items_center()
                        .child(
                            Button::new(SharedString::from(format!("shortcut-chip-{id}-{slot}")))
                                .debug_selector(move || format!("shortcut-chip-{id}-{slot}"))
                                .label(label)
                                .compact()
                                .selected(capturing)
                                .tooltip(t!("settings.shortcuts.change"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.shortcut_start_record(id, Some(slot), window, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("shortcut-remove-{id}-{slot}")))
                                .debug_selector(move || format!("shortcut-remove-{id}-{slot}"))
                                .icon(Icon::empty().path("icons/close.svg").size(px(12.0)))
                                .compact()
                                .ghost()
                                .tooltip(t!("settings.shortcuts.remove"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.shortcut_remove(id, slot, cx);
                                })),
                        )
                }))
                .when(chords.is_empty() && recording.is_none(), |this| {
                    this.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::text_faint())
                            .child(t!("settings.shortcuts.not_set")),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!("shortcut-record-{id}")))
                        .debug_selector(move || format!("shortcut-record-{id}"))
                        .label(match recording {
                            Some(recording) if recording.slot.is_none() => t!("settings.shortcuts.press_keys"),
                            _ => t!("settings.shortcuts.record"),
                        })
                        .compact()
                        .ghost()
                        .selected(recording.is_some_and(|recording| recording.slot.is_none()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.shortcut_start_record(id, None, window, cx);
                        })),
                )
                .into_any_element()
        };
        div()
            .id(SharedString::from(format!("shortcut-row-{id}")))
            .group(format!("shortcut-row-{id}"))
            .debug_selector(move || format!("shortcut-{id}"))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_x(px(24.0))
            .gap_y(px(4.0))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(6.0))
            .child(
                div()
                    .debug_selector(move || format!("shortcut-text-{id}"))
                    .flex_1()
                    .min_w(px(SHORTCUT_TEXT_MIN))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            // The category tag wraps under the title instead of running into the keys beside it.
                            .flex_wrap()
                            .items_center()
                            .min_h(px(TITLE_LINE))
                            .gap_x(px(6.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme::text())
                                    .child(def.title_text()),
                            )
                            .child(
                                div()
                                    .debug_selector(move || format!("shortcut-modified-{id}"))
                                    .w(px(6.0))
                                    .h(px(6.0))
                                    .rounded_full()
                                    .flex_shrink_0()
                                    .when(modified, |this| this.bg(theme::accent())),
                            )
                            .when(not_default && def.editable, |this| {
                                this.child(
                                    // Shown while the pointer is on the row: one on every changed row is too much to look at.
                                    div().opacity(0.0).group_hover(format!("shortcut-row-{id}"), |style| style.opacity(1.0)).child(
                                    Button::new(SharedString::from(format!("shortcut-reset-{id}")))
                                        .debug_selector(move || format!("shortcut-reset-{id}"))
                                        .icon(Icon::empty().path("icons/undo-2.svg").size(px(12.0)))
                                        .xsmall()
                                        .compact()
                                        .ghost()
                                        .tooltip(t!("settings.reset_to_default"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.shortcut_reset(id, cx);
                                        }))),
                                )
                            })
                            .when(show_category, |this| this.child(
                                div()
                                    .debug_selector(move || format!("shortcut-category-{id}"))
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_size(px(11.0))
                                    .text_color(theme::text_faint())
                                    .child(def.category_text()),
                            )),
                    )
                    .when_some(error, |this, message| {
                        this.child(
                            div()
                                .debug_selector(move || format!("shortcut-error-{id}"))
                                .text_size(px(12.0))
                                .text_color(theme::danger())
                                .child(message),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .child(controls)
            )
            .into_any_element()
    }
}
