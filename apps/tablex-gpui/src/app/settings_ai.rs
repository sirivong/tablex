//! The extra rows of Settings › AI Assistant: the API key of the selected provider (saved straight
//! to the system credential store, not through Apply, and never shown again) and the models
//! Refresh. The other rows (provider, model, effort, fallback, base URL) are ordinary registry
//! descriptors; the model and the address are the selected provider's.

use super::assistant::KeyState;
use super::*;
use crate::settings::AiProvider;
use engine_ai::skills::{self, Library, Reason, Skill};
use gpui::{Entity, SharedString};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputState;
use gpui_component::switch::Switch;
use std::path::{Path, PathBuf};

const KEY_WIDTH: f32 = 220.0;

/// The controls of the AI page that are not registry rows.
pub(super) struct AiPage {
    /// The key being typed; emptied the moment it is saved.
    pub(super) key_input: Option<Entity<InputState>>,
    /// The provider the typed key was typed for: a key is never kept across a change of provider.
    key_for: AiProvider,
    /// The provider and `models_version` the model picker's items were last loaded at.
    pub(super) models_seen: (AiProvider, u64),
    /// The skills folder as the Skills section last read it.
    pub(super) skills: Option<Arc<Library>>,
    /// The section is to read it again: it was shown again.
    skills_stale: bool,
    /// The read under way.
    skills_reading: Option<gpui::Task<()>>,
    /// Why "New Skill" or "Open Folder" failed.
    skills_error: Option<SharedString>,
}

impl Default for AiPage {
    fn default() -> Self {
        Self {
            key_input: None,
            key_for: AiProvider::Anthropic,
            models_seen: (AiProvider::Anthropic, 0),
            skills: None,
            skills_stale: false,
            skills_reading: None,
            skills_error: None,
        }
    }
}

impl AppRoot {
    /// The API key row of the provider the page has selected. The key goes from the input to the
    /// credential store and the input is emptied; nothing shows it again, only whether one is
    /// saved.
    pub(super) fn render_ai_key_row(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(provider) = self
            .settings_ui
            .page
            .as_ref()
            .map(|page| page.draft.ai.provider)
        else {
            return div().into_any_element();
        };
        // Whether a key is saved is asked of the credential store once, off the UI thread.
        self.assistant_refresh_key(provider, cx);
        let input = {
            let Some(page) = self.settings_ui.page.as_mut() else {
                return div().into_any_element();
            };
            // A key typed for another provider is not this one's: the box starts empty.
            if page.ai.key_for != provider {
                page.ai.key_input = None;
                page.ai.key_for = provider;
            }
            page.ai
                .key_input
                .get_or_insert_with(|| {
                    cx.new(|cx| {
                        InputState::new(window, cx)
                            .masked(true)
                            .placeholder(t!("settings.ai.key_placeholder"))
                    })
                })
                .clone()
        };
        let busy = self.assistant.key_busy(provider);
        let state = self.assistant.key_state(provider);
        let saved = *state == KeyState::Set;
        let optional = !provider.requires_key();
        let status = self.assistant.key_state_label(provider);
        let problem = self
            .assistant
            .key_error(provider)
            .map(str::to_owned)
            .or_else(|| match state {
                KeyState::Unavailable(why) => Some(why.clone()),
                _ => None,
            });
        let detail = if optional {
            t!("settings_ai.detail_optional", provider = provider.label()).into_owned()
        } else {
            t!("settings_ai.detail_required", provider = provider.label()).into_owned()
        };
        div()
            .id("ai-key-row")
            .debug_selector(|| "ai-key-row".into())
            .flex()
            // As every setting row: the key's field goes under the text when the two do not fit side by side.
            .flex_wrap()
            .items_start()
            .justify_between()
            .gap_x(px(16.0))
            .gap_y(px(8.0))
            .px(px(12.0))
            .py(px(10.0))
            .child(
                div()
                    .debug_selector(|| "ai-key-text".into())
                    .flex_1()
                    .min_w(px(super::settings_view::SETTING_TEXT_MIN))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme::text())
                            .child(if optional {
                                tstatic!("settings_ai.api_key_optional")
                            } else {
                                tstatic!("settings_ai.api_key")
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::text_muted())
                            .child(SharedString::from(detail)),
                    )
                    .child(
                        div()
                            .debug_selector(|| "ai-key-status".into())
                            .text_size(px(12.0))
                            .text_color(if saved {
                                theme::accent()
                            } else {
                                theme::text_faint()
                            })
                            .child(status),
                    )
                    .when_some(problem, |this, message| {
                        this.child(
                            div()
                                .debug_selector(|| "ai-key-error".into())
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
                    .child(
                        div()
                            .debug_selector(|| "ai-key-input".into())
                            .w(px(KEY_WIDTH))
                            .child(Input::new(&input).small()),
                    )
                    .child(
                        Button::new("ai-key-save")
                            .debug_selector(|| "ai-key-save".into())
                            .label(t!("settings.ai.save"))
                            .compact()
                            .primary()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.settings_ai_save_key(window, cx)
                            })),
                    )
                    .child(
                        Button::new("ai-key-remove")
                            .debug_selector(|| "ai-key-remove".into())
                            .label(t!("settings.ai.remove"))
                            .compact()
                            .disabled(busy || !saved)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.assistant_remove_key(provider, cx)
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Save: the typed key leaves the input at once and is stored off the UI thread, as the key of
    /// the provider the page has selected.
    pub(super) fn settings_ai_save_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((input, provider, typed_for)) = self.settings_ui.page.as_ref().and_then(|page| {
            Some((
                page.ai.key_input.clone()?,
                page.draft.ai.provider,
                page.ai.key_for,
            ))
        }) else {
            return;
        };
        let key = input.read(cx).value().to_string();
        input.update(cx, |state, cx| state.set_value("", window, cx));
        // Typed for another provider (the page has not been drawn since the change): not stored.
        let key = if typed_for == provider {
            key
        } else {
            String::new()
        };
        self.assistant_save_key(provider, key, cx);
    }

    /// The models row: Refresh loads the provider's list (with the draft's address) and merges it
    /// into the picker.
    pub(super) fn render_ai_models_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let (provider, draft_base_url) = self.settings_ui.page.as_ref().map_or_else(
            || (AiProvider::Anthropic, String::new()),
            |page| {
                (
                    page.draft.ai.provider,
                    page.draft.ai.selected().base_url.clone(),
                )
            },
        );
        let refreshing = self.assistant.models_refreshing(provider);
        let error = self.assistant.models_error(provider).map(str::to_owned);
        div()
            .debug_selector(|| "ai-models-row".into())
            .flex()
            .items_center()
            .gap(px(10.0))
            .px(px(12.0))
            .py(px(4.0))
            .child(
                Button::new("ai-models-refresh")
                    .debug_selector(|| "ai-models-refresh".into())
                    .label(if refreshing {
                        "Refreshing\u{2026}"
                    } else {
                        "Refresh models"
                    })
                    .compact()
                    .disabled(refreshing)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let Some(ai) = this
                            .settings_ui
                            .page
                            .as_ref()
                            .map(|page| page.draft.ai.clone())
                        else {
                            return;
                        };
                        this.assistant_refresh_models(ai, cx);
                    })),
            )
            .child(
                div()
                    .debug_selector(|| "ai-models-note".into())
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.0))
                    .text_color(if error.is_some() {
                        theme::danger()
                    } else {
                        theme::text_muted()
                    })
                    .child(match error {
                        Some(message) => SharedString::from(message),
                        None => SharedString::from(models_note(
                            provider,
                            &draft_base_url,
                            self.assistant.models_for(provider).len(),
                        )),
                    }),
            )
            .into_any_element()
    }
}

/// The file "New Skill" writes: the front matter filled in as far as it can be, and a line on
/// what the body is for.
pub(super) fn skill_template(name: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: >-\n  {}\n# databases: [postgres, mongodb]\n---\n\n{}\n",
        t!("settings_ai.skill_template_description"),
        t!("settings_ai.skill_template_body"),
    )
}

/// Writes `<dir>/<name>/SKILL.md`, never over a file that is there.
fn write_skill(dir: &Path, name: &str, text: &str) -> std::io::Result<PathBuf> {
    let folder = dir.join(name);
    std::fs::create_dir_all(&folder)?;
    let path = folder.join(skills::FILE_NAME);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?
        .write_all(text.as_bytes())?;
    Ok(path)
}

fn reason_text(reason: &Reason) -> std::borrow::Cow<'static, str> {
    match reason {
        Reason::LeavesFolder => t!("settings_ai.skill_leaves_folder"),
        Reason::NotAFile => t!("settings_ai.skill_not_a_file"),
        Reason::Unreadable(why) => t!("settings_ai.skill_unreadable", why = why),
        Reason::NotUtf8 => t!("settings_ai.skill_not_utf8"),
        Reason::NoFrontMatter => t!("settings_ai.skill_no_front_matter"),
        Reason::UnclosedFrontMatter => t!("settings_ai.skill_unclosed_front_matter"),
        Reason::FrontMatterTooLarge => t!("settings_ai.skill_front_matter_too_large"),
        Reason::BodyTooLarge => t!("settings_ai.skill_body_too_large"),
        Reason::EmptyBody => t!("settings_ai.skill_empty_body"),
        Reason::BadLine(line) => t!("settings_ai.skill_bad_line", line = line),
        Reason::MissingName => t!("settings_ai.skill_missing_name"),
        Reason::BadName => t!("settings_ai.skill_bad_name"),
        Reason::MissingDescription => t!("settings_ai.skill_missing_description"),
        Reason::DescriptionTooLong => t!("settings_ai.skill_description_too_long"),
        Reason::BadDatabases => t!("settings_ai.skill_bad_databases"),
        Reason::UnknownDatabase(name) => t!("settings_ai.skill_unknown_database", name = name),
        Reason::Duplicate(folder) => t!("settings_ai.skill_duplicate", folder = folder),
        Reason::TooMany => t!("settings_ai.skill_too_many"),
    }
}

/// The databases a skill is offered on, as its row says it.
fn kinds_text(skill: &Skill) -> SharedString {
    if skill.kinds.is_empty() {
        return t!("settings_ai.skill_all_databases").into_owned().into();
    }
    let names: Vec<&str> = skill.kinds.iter().map(|kind| kind.display_name()).collect();
    names.join(", ").into()
}

/// A skill's description in its row: at most three lines of `text` (`full` as drawn), ending in an
/// ellipsis when there is more, and all of `full` on hover.
pub(super) fn skill_description(name: String, full: SharedString, text: impl IntoElement) -> gpui::Stateful<gpui::Div> {
    let selector = name.clone();
    div()
        .id(SharedString::from(format!("ai-skill-description-{name}")))
        .debug_selector(move || format!("ai-skill-description-{selector}"))
        .text_size(px(12.0))
        .text_color(theme::text_muted())
        .line_clamp(3)
        // gpui draws the ellipsis only when told how the text overflows.
        .text_ellipsis()
        .tooltip(move |window, cx| {
            let (name, full) = (name.clone(), full.clone());
            gpui_component::tooltip::Tooltip::element(move |_, _| {
                let name = name.clone();
                div().debug_selector(move || format!("ai-skill-tooltip-{name}")).child(full.clone())
            })
            .max_w(px(420.0))
            .build(window, cx)
        })
        .child(text)
}

impl AppRoot {
    /// The skills may have changed on disk (the section is shown again): read them again the
    /// next time it is drawn.
    pub(super) fn settings_skills_stale(&mut self) {
        if let Some(page) = self.settings_ui.page.as_mut() {
            page.ai.skills_stale = true;
        }
    }

    /// Reads the skills folder off the UI thread; what is shown stays until the answer is in.
    fn settings_read_skills(&mut self, cx: &mut Context<Self>) {
        let dir = self.assistant.skills_dir.clone();
        let read = cx.background_executor().spawn(async move {
            dir.as_deref().map(skills::load).unwrap_or_default()
        });
        let task = cx.spawn(async move |this, cx| {
            let library = read.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(page) = this.settings_ui.page.as_mut() {
                    page.ai.skills = Some(Arc::new(library));
                    page.ai.skills_reading = None;
                }
                cx.notify();
                this.notify_pane_views(cx);
            });
        });
        if let Some(page) = self.settings_ui.page.as_mut() {
            page.ai.skills_stale = false;
            page.ai.skills_reading = Some(task);
        }
    }

    /// The Skills section of the AI page: each skill with its switch, the files that cannot be
    /// used with why, and the two buttons. Drawn from what was last read; no file is touched here.
    pub(super) fn render_ai_skills_section(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.settings_ui.page.as_ref().is_some_and(|page| {
            page.ai.skills_stale || (page.ai.skills.is_none() && page.ai.skills_reading.is_none())
        }) {
            self.settings_read_skills(cx);
        }
        let Some(page) = self.settings_ui.page.as_ref() else {
            return div().into_any_element();
        };
        let library = page.ai.skills.clone();
        let error = page.ai.skills_error.clone();
        let off = &page.draft.ai.skills_off;
        let available = self.assistant.skills_dir.is_some();
        let empty = library
            .as_ref()
            .is_some_and(|library| library.skills.is_empty() && library.problems.is_empty());
        let buttons = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(12.0))
            .py(px(4.0))
            .child(
                Button::new("ai-skills-new")
                    .debug_selector(|| "ai-skills-new".into())
                    .label(t!("settings_ai.new_skill"))
                    .compact()
                    .disabled(!available)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_new_skill_dialog(window, cx)
                    })),
            )
            .child(
                Button::new("ai-skills-folder")
                    .debug_selector(|| "ai-skills-folder".into())
                    .label(t!("settings_ai.open_skills_folder"))
                    .compact()
                    .disabled(!available)
                    .on_click(cx.listener(|this, _, _, cx| this.open_skills_folder(cx))),
            );
        let line = |selector: String, text: SharedString, color: gpui::Rgba| {
            div()
                .debug_selector(move || selector)
                .px(px(12.0))
                .py(px(2.0))
                .text_size(px(12.0))
                .text_color(color)
                .child(text)
        };
        let rows = library.iter().flat_map(|library| library.skills.iter()).map(|skill| {
            let name = skill.name.clone();
            let on = !off.contains(&name);
            div()
                .debug_selector({
                    let name = name.clone();
                    move || format!("ai-skill-{name}")
                })
                .flex()
                .items_start()
                .gap(px(16.0))
                .px(px(12.0))
                .py(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(theme::text())
                                .child(SharedString::from(name.clone())),
                        )
                        .child({
                            let full = SharedString::from(skill.description.clone());
                            skill_description(name.clone(), full.clone(), full)
                        })
                        .child(
                            div()
                                .debug_selector({
                                    let name = name.clone();
                                    move || format!("ai-skill-kinds-{name}")
                                })
                                .text_size(px(11.0))
                                .text_color(theme::text_faint())
                                .child(kinds_text(skill)),
                        ),
                )
                .child(
                    div()
                        .debug_selector({
                            let name = name.clone();
                            move || format!("ai-skill-switch-{name}")
                        })
                        .flex_shrink_0()
                        .child(
                            Switch::new(SharedString::from(format!("ai-skill-on-{name}")))
                                .checked(on)
                                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                    this.settings_switch_skill(&name, *on, cx)
                                })),
                        ),
                )
        });
        let rows: Vec<_> = rows.collect();
        let problems = library.iter().flat_map(|library| library.problems.iter()).map(|problem| {
            let folder = problem.folder.clone();
            div()
                .debug_selector({
                    let folder = folder.clone();
                    move || format!("ai-skill-problem-{folder}")
                })
                .flex()
                .flex_col()
                .gap(px(2.0))
                .px(px(12.0))
                .py(px(6.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(theme::text())
                        .child(SharedString::from(format!("{folder}/{}", skills::FILE_NAME))),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::warning())
                        .child(SharedString::from(reason_text(&problem.reason).into_owned())),
                )
        });
        div()
            .debug_selector(|| "ai-skills".into())
            .flex()
            .flex_col()
            .child(
                div()
                    .pt(px(12.0))
                    .pb(px(4.0))
                    .text_size(px(11.0))
                    .text_color(theme::text_faint())
                    .child(t!("settings_ai.skills").to_uppercase()),
            )
            .child(buttons)
            .when(empty, |this| {
                this.child(line(
                    "ai-skills-empty".into(),
                    t!("settings_ai.skills_empty").into_owned().into(),
                    theme::text_muted(),
                ))
            })
            .when_some(error, |this, error| {
                this.child(line("ai-skills-error".into(), error, theme::danger()))
            })
            .children(rows)
            .children(problems)
            .into_any_element()
    }

    /// The switch of one skill: what is kept is the names switched off (in the draft, as the
    /// page's other rows are, until Apply).
    fn settings_switch_skill(&mut self, name: &str, on: bool, cx: &mut Context<Self>) {
        let Some(page) = self.settings_ui.page.as_mut() else {
            return;
        };
        if on {
            page.draft.ai.skills_off.remove(name);
        } else {
            page.draft.ai.skills_off.insert(name.to_owned());
        }
        cx.notify();
        self.notify_pane_views(cx);
    }

    /// Asks for a name; "Create" writes the template and opens it in the system's editor.
    fn open_new_skill_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("settings_ai.new_skill_placeholder"))
        });
        let focus = input.clone();
        let root = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let typed = input.read(cx).value();
            let wrong = !typed.is_empty() && !skills::valid_name(&typed);
            // True once the name was taken: the dialog closes.
            let create = {
                let (input, root) = (input.clone(), root.clone());
                move |window: &mut Window, cx: &mut gpui::App| {
                    let name = input.read(cx).value().to_string();
                    skills::valid_name(&name)
                        && root
                            .update(cx, |root, cx| root.create_skill(name, window, cx))
                            .is_ok()
                }
            };
            let on_enter = create.clone();
            dialog
                .title(t!("settings_ai.new_skill"))
                .w(px(420.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .debug_selector(|| "ai-skill-name".into())
                                .child(Input::new(&input)),
                        )
                        .child(
                            div()
                                .debug_selector(move || {
                                    if wrong {
                                        "ai-skill-name-wrong".into()
                                    } else {
                                        "ai-skill-name-rule".into()
                                    }
                                })
                                .text_size(px(11.0))
                                .text_color(if wrong {
                                    theme::danger()
                                } else {
                                    theme::text_muted()
                                })
                                .child(t!("settings_ai.new_skill_rule")),
                        ),
                )
                .on_ok(move |_, window, cx| on_enter(window, cx))
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("ai-skill-cancel")
                                .label(t!("common.cancel"))
                                .compact()
                                .ghost()
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("ai-skill-create")
                                .debug_selector(|| "ai-skill-create".into())
                                .label(t!("settings_ai.create_skill"))
                                .compact()
                                .primary()
                                .on_click(move |_, window, cx| {
                                    if create(window, cx) {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                )
        });
        focus.update(cx, |input, cx| input.focus(window, cx));
    }

    fn create_skill(&mut self, name: String, _: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.assistant.skills_dir.clone() else {
            return;
        };
        let text = skill_template(&name);
        let written = {
            let name = name.clone();
            cx.background_executor()
                .spawn(async move { write_skill(&dir, &name, &text) })
        };
        cx.spawn(async move |this, cx| {
            let written = written.await;
            let _ = this.update(cx, |this, cx| {
                let error = match &written {
                    Ok(path) => {
                        cx.open_with_system(path);
                        None
                    }
                    Err(why) => Some(SharedString::from(
                        t!("settings_ai.skill_create_failed", name = name, why = why)
                            .into_owned(),
                    )),
                };
                this.settings_skills_done(error, cx);
            });
        })
        .detach();
    }

    fn open_skills_folder(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.assistant.skills_dir.clone() else {
            return;
        };
        let made = cx.background_executor().spawn(async move {
            std::fs::create_dir_all(&dir).map(|()| dir)
        });
        cx.spawn(async move |this, cx| {
            let made = made.await;
            let _ = this.update(cx, |this, cx| {
                let error = match &made {
                    Ok(dir) => {
                        cx.open_with_system(dir);
                        None
                    }
                    Err(why) => Some(SharedString::from(
                        t!("settings_ai.skills_folder_failed", why = why).into_owned(),
                    )),
                };
                this.settings_skills_done(error, cx);
            });
        })
        .detach();
    }

    /// After "New Skill" or "Open Folder": shows why it failed, and reads the folder again.
    fn settings_skills_done(&mut self, error: Option<SharedString>, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_ui.page.as_mut() {
            page.ai.skills_error = error;
            page.ai.skills_stale = true;
        }
        cx.notify();
        self.notify_pane_views(cx);
    }

    /// Where conversations are kept, or why they are not.
    pub(super) fn ai_conversations_place(&self) -> String {
        match self.assistant_store() {
            Some(store) => t!("settings.ai.kept_in", path = store.db().display()).into_owned(),
            None => t!("settings.ai.nothing_kept").into_owned(),
        }
    }

    /// The row under "Keep conversations on this computer": where they are, and "Delete all
    /// conversations" (after a confirmation) with the result line.
    pub(super) fn render_ai_conversations_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.assistant.delete_all.busy;
        let result = self.assistant.delete_all.result.as_ref();
        let place = self.ai_conversations_place();
        let can_delete = self.assistant_store().is_some();
        div()
            .debug_selector(|| "ai-conversations-row".into())
            .flex()
            .items_center()
            .gap(px(10.0))
            .px(px(12.0))
            .py(px(4.0))
            .child(
                Button::new("ai-conversations-delete")
                    .debug_selector(|| "ai-conversations-delete".into())
                    .label(t!("settings.ai.delete_all"))
                    .compact()
                    .disabled(busy || !can_delete)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.confirm_delete_all_conversations(window, cx)
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .text_size(px(12.0))
                    .child(
                        div()
                            .debug_selector(|| "ai-conversations-place".into())
                            .text_color(theme::text_muted())
                            .child(SharedString::from(place)),
                    )
                    .children(result.map(|result| {
                        let (text, color) = match result {
                            Ok(report) => {
                                let count = match report.deleted {
                                    1 => t!("settings.ai.deleted_one").into_owned(),
                                    count => t!("settings.ai.deleted_many", count = count).into_owned(),
                                };
                                match &report.error {
                                    None => (count, theme::text()),
                                    Some(why) => (
                                        t!("settings.ai.delete_rest_failed", count = count, why = why).into_owned(),
                                        theme::danger(),
                                    ),
                                }
                            }
                            Err(why) => (t!("settings.ai.delete_failed", why = why).into_owned(), theme::danger()),
                        };
                        div()
                            .debug_selector(|| "ai-conversations-result".into())
                            .text_color(color)
                            .child(SharedString::from(text))
                    })),
            )
            .into_any_element()
    }

    /// Asks once, then deletes every kept conversation of every connection.
    fn confirm_delete_all_conversations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            dialog
                .title(t!("settings.ai.delete_all_title"))
                .child(t!("settings.ai.delete_all_body"))
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text(t!("settings.ai.delete_all_ok")),
                )
                .confirm()
                .on_ok(move |_, _, cx| {
                    let _ = root.update(cx, |this, cx| this.assistant_delete_all_conversations(cx));
                    true
                })
        });
    }
}

/// The help under Refresh: which address is asked, and with what.
pub(super) fn models_note(provider: AiProvider, draft_base_url: &str, count: usize) -> String {
    let key = if provider.requires_key() {
        t!("settings.ai.key_saved")
    } else {
        t!("settings.ai.key_saved_if_any")
    };
    // With no address there is nothing to ask: Refresh would be refused.
    let url = draft_base_url.trim();
    let asked = if url.is_empty() { t!("settings.ai.refresh_needs_url") } else { t!("settings.ai.refresh_asks", url = url, key = key) }.into_owned();
    match (count, provider) {
        (0, AiProvider::Anthropic) => t!("settings.ai.models_none", asked = asked).into_owned(),
        (0, _) => t!("settings.ai.models_none_type", asked = asked).into_owned(),
        (count, _) => t!("settings.ai.models_count", count = count, asked = asked).into_owned(),
    }
}
