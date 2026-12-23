// The user's skills with real keys and clicks: the composer's `/` list, the message that asks for
// one, the step of one the model loads, and the Settings section. The skills are files in a
// temporary folder; the user's own are never looked at.
// (Included by `assistant_panel.rs`, whose rig it uses.)

fn skill_file(dir: &std::path::Path, folder: &str, front: &str, body: &str) {
    let folder = dir.join(folder);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("SKILL.md"), format!("---\n{front}\n---\n{body}\n")).unwrap();
}

/// Four skills (one for another database, one that the test switches off) and a broken file.
fn skills_folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, extra, body) in [
        ("naming-rules", "", "Tables are plural."),
        ("revenue-rules", "\ndatabases: [postgres]", "Count paid orders only."),
        ("shard-keys", "\ndatabases: [mongodb]", "Pick the shard key."),
        ("switched-off", "", "Not used."),
    ] {
        skill_file(
            dir.path(),
            name,
            &format!("name: {name}\ndescription: About {name}.{extra}"),
            body,
        );
    }
    std::fs::create_dir_all(dir.path().join("draft")).unwrap();
    std::fs::write(dir.path().join("draft/SKILL.md"), "Notes.").unwrap();
    dir
}

fn use_skills(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, dir: &std::path::Path) {
    let dir = dir.to_path_buf();
    app.update(visual, |this, _| this.assistant.skills_dir = Some(dir));
}

fn switch_off(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, name: &str) {
    app.update(visual, |this, cx| {
        let mut settings = (**this.settings()).clone();
        settings.ai.skills_off.insert(name.to_owned());
        this.apply_settings(settings, None, cx);
    });
    settle(visual);
}

fn skills_app<'a>(
    cx: &'a mut TestAppContext,
    steps: Vec<Step>,
    dir: &std::path::Path,
) -> (gpui::Entity<AppRoot>, &'a mut gpui::VisualTestContext, Armed) {
    cx.dispatcher.allow_parking();
    let (app, visual) = assistant_app(cx);
    let armed = arm(&app, visual, steps, Some("read"), true);
    use_skills(&app, visual, dir);
    switch_off(&app, visual, "switched-off");
    open_dock(&app, visual);
    (app, visual, armed)
}

/// What a request's user message number `message` carried beside its text, and the text.
fn input_of(armed: &Armed, request: usize, message: usize) -> (String, Vec<engine_ai::Attached>) {
    let requests = armed.provider.requests.lock().unwrap();
    let engine_ai::Message::User { content } = &requests[request][message] else {
        panic!("not a user message: {:?}", requests[request]);
    };
    match content.last().unwrap() {
        engine_ai::UserBlock::Input { text, attached } => (text.clone(), attached.clone()),
        engine_ai::UserBlock::Text { text } => (text.clone(), Vec::new()),
        other => panic!("{other:?}"),
    }
}

fn skill_items(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> Vec<String> {
    items_of(app, visual)
        .into_iter()
        .filter_map(|item| match item {
            ChatItem::Skill { name, .. } => Some(name),
            _ => None,
        })
        .collect()
}

fn enter_and_wait(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    keys(visual, "enter");
    wait_chat(visual, "the answer", |visual| !is_running(app, visual));
    settle(visual);
}

#[gpui::test]
fn slash_lists_the_skills_that_fit_and_a_picked_one_goes_with_the_message_once(
    cx: &mut TestAppContext,
) {
    let dir = skills_folder();
    let (app, visual, armed) = skills_app(cx, vec![say("ok"), say("sure")], dir.path());
    typed(visual, "/");
    wait_rows(&app, visual, "naming-rules");
    // Not the one for another database, the one switched off or the broken file.
    let (rows, selected) = mention_rows(&app, visual).unwrap();
    assert_eq!(rows, ["naming-rules", "revenue-rules"]);
    assert_eq!(selected, Some(0));
    assert!(shown(visual, "assistant-mention"));
    keys(visual, "down");
    assert_eq!(mention_rows(&app, visual).unwrap().1, Some(1));
    keys(visual, "up");
    typed(visual, "rev");
    assert_eq!(mention_rows(&app, visual).unwrap().0, ["revenue-rules"]);
    keys(visual, "enter");
    assert!(mention_rows(&app, visual).is_none(), "the pick closes the list");
    assert_eq!(composer_value(&app, visual), "/revenue-rules ");
    assert_eq!(tokens(&app, visual), [("/revenue-rules".to_owned(), 0..14)]);
    assert!(items_of(&app, visual).is_empty(), "Enter did not send");

    typed(visual, "last month");
    enter_and_wait(&app, visual);
    let (text, attached) = input_of(&armed, 0, 0);
    assert_eq!(text, "/revenue-rules last month");
    let [engine_ai::Attached::Skill { name, text, .. }] = attached.as_slice() else {
        panic!("{attached:?}")
    };
    assert_eq!(name, "revenue-rules");
    assert!(text.ends_with("Count paid orders only."));
    assert_eq!(skill_items(&app, visual), ["revenue-rules"]);
    assert!(shown(visual, "assistant-skill-1"), "the chip under the message");
    // The context lists what the chat may load: the two that fit.
    let request = armed.provider.request_text.lock().unwrap()[0].clone();
    assert!(request.contains("- naming-rules: About naming-rules."));
    assert!(request.contains("- revenue-rules: About revenue-rules."));
    assert!(!request.contains("shard-keys") && !request.contains("switched-off"));

    typed(visual, "and the month before?");
    enter_and_wait(&app, visual);
    assert_eq!(input_of(&armed, 1, 2), ("and the month before?".into(), Vec::new()));
    assert_eq!(input_of(&armed, 1, 0).1.len(), 1, "the history holds it once");
}

#[gpui::test]
fn a_click_and_tab_pick_a_skill_and_escape_closes_the_list(cx: &mut TestAppContext) {
    let dir = skills_folder();
    let (app, visual, armed) = skills_app(cx, vec![say("ok")], dir.path());
    typed(visual, "/");
    wait_rows(&app, visual, "naming-rules");
    click(visual, "assistant-mention-row-1".into());
    assert_eq!(composer_value(&app, visual), "/revenue-rules ");
    assert_eq!(tokens(&app, visual).len(), 1);
    assert!(composer_focused(&app, visual));

    // The token is one unit: a backspace over the space, one over the name.
    keys(visual, "backspace");
    keys(visual, "backspace");
    assert_eq!(composer_value(&app, visual), "");

    typed(visual, "/");
    wait_rows(&app, visual, "naming-rules");
    keys(visual, "tab");
    assert_eq!(composer_value(&app, visual), "/naming-rules ");
    keys(visual, "backspace");
    keys(visual, "backspace");

    typed(visual, "/");
    wait_rows(&app, visual, "naming-rules");
    keys(visual, "escape");
    assert!(mention_rows(&app, visual).is_none());
    assert!(dock_open(&app, visual));
    assert_eq!(composer_value(&app, visual), "/");
    typed(visual, "n");
    assert!(mention_rows(&app, visual).is_none(), "the same `/` stays closed");
    assert_eq!(armed.provider.calls(), 0);
}

#[gpui::test]
fn text_that_names_no_skill_stays_plain_and_enter_sends_it(cx: &mut TestAppContext) {
    let dir = skills_folder();
    let (app, visual, armed) =
        skills_app(cx, vec![say("a"), say("b"), say("c")], dir.path());
    typed(visual, "/");
    wait_rows(&app, visual, "naming-rules");
    typed(visual, "nothing");
    assert!(!shown(visual, "assistant-mention"), "no row, no popup");
    enter_and_wait(&app, visual);
    assert_eq!(input_of(&armed, 0, 0), ("/nothing".into(), Vec::new()));

    typed(visual, "/usr/local is full");
    assert!(!shown(visual, "assistant-mention"));
    enter_and_wait(&app, visual);
    assert_eq!(input_of(&armed, 1, 2), ("/usr/local is full".into(), Vec::new()));

    // Only the first character opens it, and a switched-off name is no skill.
    typed(visual, "see /nam");
    assert!(mention_rows(&app, visual).is_none());
    keys(visual, "backspace backspace backspace backspace backspace backspace backspace backspace");
    typed(visual, "/switched-off now");
    enter_and_wait(&app, visual);
    assert_eq!(input_of(&armed, 2, 4), ("/switched-off now".into(), Vec::new()));
    assert!(skill_items(&app, visual).is_empty());
}

#[gpui::test]
fn without_skills_a_slash_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (app, visual, armed) = skills_app(cx, vec![say("ok")], dir.path());
    typed(visual, "/");
    assert!(!shown(visual, "assistant-mention"));
    enter_and_wait(&app, visual);
    assert_eq!(input_of(&armed, 0, 0), ("/".into(), Vec::new()));
    let request = armed.provider.request_text.lock().unwrap()[0].clone();
    assert!(!request.contains("load_skill") && !request.contains("Skills."));
}

#[gpui::test]
fn a_loaded_skill_and_an_asked_one_are_shown_again_from_history(cx: &mut TestAppContext) {
    let dir = skills_folder();
    let load = Step::Say {
        reasoning: vec![],
        text: vec![],
        tools: vec![("t1", "load_skill", serde_json::json!({"name": "revenue-rules"}))],
    };
    let (app, visual, armed, _kept, _store) = kept_app(cx, vec![load, say("done")], "read", 0);
    use_skills(&app, visual, dir.path());
    typed(visual, "/naming-rules then revenue");
    enter_and_wait(&app, visual);

    let step = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        items_of(app, visual)
            .into_iter()
            .find_map(|item| match item {
                ChatItem::Tool(step) => Some((step.name, step.args, step.state)),
                _ => None,
            })
            .expect("a step")
    };
    let used = (
        "load_skill".to_owned(),
        "name: revenue-rules".to_owned(),
        StepState::Ok,
    );
    assert_eq!(step(&app, visual), used);
    assert_eq!(skill_items(&app, visual), ["naming-rules"]);
    assert_eq!(armed.session.run_count(), 0, "a skill touches no database");
    let id = open_conversation_id(&app, visual).unwrap();

    wait_history(&app, visual, 1);
    let chat = chat_of(&app, visual);
    let scope = chat.read_with(visual, |chat, _| chat.scope().cloned());
    app.update(visual, |this, cx| {
        chat.update(cx, |chat, cx| chat.new_chat(scope, "warehouse", cx));
        this.assistant_sync(cx);
    });
    settle(visual);
    assert!(items_of(&app, visual).is_empty());
    open_history_menu(visual);
    click(visual, "assistant-history-row-0".into());
    wait_chat(visual, "the conversation", |visual| {
        open_conversation_id(&app, visual).as_deref() == Some(id.as_str())
    });
    settle(visual);
    assert_eq!(step(&app, visual), used);
    assert_eq!(skill_items(&app, visual), ["naming-rules"]);
    assert!(shown(visual, "assistant-skill-1"));
}

#[gpui::test]
fn a_retried_message_keeps_its_one_skill(cx: &mut TestAppContext) {
    let dir = skills_folder();
    let fail = Step::Fail(engine_ai::ProviderError::Overloaded(
        super::assistant::scripted::failure("busy"),
    ));
    let (app, visual, armed) = skills_app(cx, vec![fail, say("ok")], dir.path());
    typed(visual, "/naming-rules check");
    enter_and_wait(&app, visual);
    app.update(visual, |this, cx| assert!(this.assistant_retry(cx)));
    wait_chat(visual, "the retry", |visual| !is_running(&app, visual));
    assert_eq!(skill_items(&app, visual), ["naming-rules"]);
    assert_eq!(input_of(&armed, 1, 0).1.len(), 1);
}

#[gpui::test]
fn the_skill_scenarios_show_the_list_the_used_skill_and_the_section(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = scenario_app(cx, "assistant-skills");
    wait_rows(&app, visual, "naming-rules");
    assert_eq!(
        mention_rows(&app, visual).unwrap().0,
        ["naming-rules", "revenue-rules", "slow-query-checklist"]
    );
}

#[gpui::test]
fn the_used_skill_scenario_shows_the_chip_and_the_step(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = scenario_app(cx, "assistant-skill-used");
    wait_chat(visual, "the answer", |visual| !is_running(&app, visual));
    assert_eq!(skill_items(&app, visual), ["naming-rules"]);
    assert!(items_of(&app, visual).iter().any(|item| matches!(
        item,
        ChatItem::Tool(step) if step.name == "load_skill" && step.state == StepState::Ok
    )));
}

#[gpui::test]
fn the_settings_skills_scenario_shows_the_section(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (_app, visual) = scenario_app(cx, "settings-ai-skills");
    wait_chat(visual, "the skills", |visual| shown(visual, "ai-skill-revenue-rules"));
    assert!(shown(visual, "ai-skill-problem-draft"));
}

// ---- Settings ----------------------------------------------------------------------------------

fn skills_settings(
    cx: &mut TestAppContext,
    dir: std::path::PathBuf,
) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    app.update(visual, |this, _| this.assistant.skills_dir = Some(dir));
    open_settings_page(&app, visual);
    click(visual, "settings-nav-ai".into());
    (app, visual)
}

fn wait_shown(visual: &mut gpui::VisualTestContext, selector: &str) {
    wait_chat(visual, selector, |visual| shown(visual, selector));
    settle(visual);
}

#[gpui::test]
fn the_settings_section_lists_each_skill_with_a_switch_and_each_broken_file(
    cx: &mut TestAppContext,
) {
    let dir = skills_folder();
    let (app, visual) = skills_settings(cx, dir.path().to_path_buf());
    wait_shown(visual, "ai-skill-naming-rules");
    for name in ["revenue-rules", "shard-keys", "switched-off"] {
        assert!(shown(visual, &format!("ai-skill-{name}")), "{name}");
        assert!(shown(visual, &format!("ai-skill-kinds-{name}")));
    }
    assert!(shown(visual, "ai-skill-problem-draft"));
    assert!(!shown(visual, "ai-skills-empty"));

    let off = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        draft_of(app, visual).ai.skills_off.into_iter().collect::<Vec<_>>()
    };
    assert!(off(&app, visual).is_empty(), "every skill starts on");
    click(visual, "ai-skill-switch-naming-rules".into());
    assert_eq!(off(&app, visual), ["naming-rules"]);
    click(visual, "settings-apply".into());
    assert_eq!(
        applied(&app, visual).ai.skills_off.into_iter().collect::<Vec<_>>(),
        ["naming-rules"]
    );
    click(visual, "ai-skill-switch-naming-rules".into());
    assert!(off(&app, visual).is_empty());

    // Shown again, the section reads the folder again.
    skill_file(dir.path(), "added", "name: added\ndescription: New.", "Body.");
    click(visual, "settings-nav-editor".into());
    click(visual, "settings-nav-ai".into());
    wait_shown(visual, "ai-skill-added");
}

/// More than three lines of the Skills section.
fn long_description() -> String {
    "Read the orders table before saying what a change costs on writes. ".repeat(12)
}

/// A description as a skill's row draws it, 300px wide, keeping the layout of its text.
struct DrawnDescription(Option<gpui::TextLayout>);

impl gpui::Render for DrawnDescription {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use gpui::{ParentElement as _, Styled as _};
        let full = gpui::SharedString::from(long_description());
        let text = gpui::StyledText::new(full.clone());
        self.0 = Some(text.layout().clone());
        gpui::div()
            .w(gpui::px(300.0))
            .child(super::settings_ai::skill_description("long".into(), full, text))
    }
}

#[gpui::test]
fn a_long_skill_description_ends_in_an_ellipsis(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (_app, visual) = settings_app(cx);
    let view = visual.update(|_, cx| gpui::AppContext::new(cx, |_| DrawnDescription(None)));
    visual.draw(
        gpui::point(gpui::px(0.0), gpui::px(0.0)),
        gpui::size(gpui::AvailableSpace::Definite(gpui::px(300.0)), gpui::AvailableSpace::MinContent),
        |_, _| {
            use gpui::{IntoElement as _, ParentElement as _};
            gpui::div().child(view.clone().into_any_element())
        },
    );
    let drawn = view.read_with(visual, |view, _| view.0.as_ref().expect("drawn").wrapped_text());
    assert!(drawn.ends_with('\u{2026}'), "{drawn:?}");
    assert_eq!(drawn.lines().count(), 3, "{drawn:?}");
}

#[gpui::test]
fn hovering_a_skill_description_shows_all_of_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let extra = format!("name: long\ndescription: {}", long_description());
    skill_file(dir.path(), "long", &extra, "Body.");
    let (_app, visual) = skills_settings(cx, dir.path().to_path_buf());
    wait_shown(visual, "ai-skill-long");
    assert!(!shown(visual, "ai-skill-tooltip-long"));
    let row = scene_bounds(visual, "ai-skill-description-long");
    visual.simulate_mouse_move(row.center(), None, Default::default());
    visual.executor().advance_clock(std::time::Duration::from_secs(1));
    settle(visual);
    let tooltip = scene_bounds(visual, "ai-skill-tooltip-long");
    assert!(
        tooltip.size.width <= gpui::px(420.0) && tooltip.size.height > row.size.height,
        "the whole text, wrapped: {tooltip:?} beside {row:?}"
    );
}

#[gpui::test]
fn new_skill_writes_a_template_that_reads_and_open_folder_makes_the_folder(
    cx: &mut TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("skills");
    let (_app, visual) = skills_settings(cx, dir.clone());
    wait_shown(visual, "ai-skills-empty");
    assert!(!dir.exists(), "showing the section makes nothing");
    click(visual, "ai-skills-folder".into());
    wait_chat(visual, "the folder", |_| dir.is_dir());
    settle(visual);

    click(visual, "ai-skills-new".into());
    assert!(shown(visual, "ai-skill-name-rule"));
    typed(visual, "Bad Name");
    assert!(shown(visual, "ai-skill-name-wrong"));
    keys(visual, "enter");
    assert!(shown(visual, "ai-skill-name-wrong"), "the dialog stays");
    keys(visual, "secondary-a backspace");
    typed(visual, "my-skill");
    click(visual, "ai-skill-create".into());
    let file = dir.join("my-skill/SKILL.md");
    wait_shown(visual, "ai-skill-my-skill");
    assert!(!shown(visual, "ai-skill-name"), "the dialog closed");
    let text = std::fs::read_to_string(&file).unwrap();
    let skill = engine_ai::skills::parse(&text, "my-skill").expect("the template is a skill");
    assert_eq!(skill.name, "my-skill");
    assert!(skill.kinds.is_empty());

    // Never written over.
    std::fs::write(&file, "mine").unwrap();
    click(visual, "ai-skills-new".into());
    typed(visual, "my-skill");
    keys(visual, "enter");
    wait_shown(visual, "ai-skills-error");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
}

/// To the start of the composer's line.
fn to_start(visual: &mut gpui::VisualTestContext) {
    keys(visual, if cfg!(target_os = "macos") { "cmd-left" } else { "home" });
}

#[gpui::test]
fn picking_a_skill_keeps_the_text_behind_the_caret(cx: &mut TestAppContext) {
    let dir = skills_folder();
    let (app, visual, _armed) = skills_app(cx, vec![], dir.path());
    typed(visual, "Total revenue last month");
    to_start(visual);
    typed(visual, "/");
    wait_rows(&app, visual, "naming-rules");
    keys(visual, "enter");
    assert_eq!(
        composer_value(&app, visual),
        "/naming-rules Total revenue last month"
    );
    assert_eq!(tokens(&app, visual), [("/naming-rules".to_owned(), 0..13)]);

    // With part of a name typed in front of the old text.
    keys(visual, &chord("secondary-a"));
    keys(visual, "backspace");
    typed(visual, "orders by day");
    to_start(visual);
    typed(visual, "/");
    wait_rows(&app, visual, "naming-rules");
    typed(visual, "rev");
    keys(visual, "enter");
    assert_eq!(composer_value(&app, visual), "/revenue-rules orders by day");
}

#[gpui::test]
fn picking_a_skill_takes_the_rest_of_the_name_the_caret_stands_in(cx: &mut TestAppContext) {
    let dir = skills_folder();
    let (app, visual, _armed) = skills_app(cx, vec![], dir.path());
    typed(visual, "/revenue");
    wait_rows(&app, visual, "revenue-rules");
    for _ in 0..3 {
        keys(visual, "left");
    }
    keys(visual, "enter");
    assert_eq!(composer_value(&app, visual), "/revenue-rules ");

    // A bare `/` in front of a word takes nothing.
    keys(visual, &chord("secondary-a"));
    keys(visual, "backspace");
    typed(visual, "revenue");
    to_start(visual);
    typed(visual, "/");
    wait_rows(&app, visual, "naming-rules");
    keys(visual, "enter");
    assert_eq!(composer_value(&app, visual), "/naming-rules revenue");
}

#[gpui::test]
fn the_list_holds_every_skill_the_folder_may_have(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..engine_ai::skills::MAX_SKILLS {
        let name = format!("s{n:02}");
        skill_file(dir.path(), &name, &format!("name: {name}\ndescription: d"), "Body.");
    }
    let (app, visual, _armed) = skills_app(cx, vec![], dir.path());
    typed(visual, "/");
    wait_rows(&app, visual, "s00");
    assert_eq!(mention_rows(&app, visual).unwrap().0.len(), 64);
    keys(visual, "up");
    assert_eq!(mention_rows(&app, visual).unwrap().1, Some(63), "around the top");
    keys(visual, "enter");
    assert_eq!(composer_value(&app, visual), "/s63 ");
}

#[gpui::test]
fn reset_section_and_reset_to_defaults_switch_every_skill_on_again(cx: &mut TestAppContext) {
    let dir = skills_folder();
    let (app, visual) = skills_settings(cx, dir.path().to_path_buf());
    wait_shown(visual, "ai-skill-naming-rules");
    for button in ["settings-reset-section-ai", "settings-reset-defaults"] {
        click(visual, "ai-skill-switch-naming-rules".into());
        assert_eq!(draft_of(&app, visual).ai.skills_off.len(), 1);
        click(visual, button.into());
        assert!(draft_of(&app, visual).ai.skills_off.is_empty(), "{button}");
    }
    // Another section's reset leaves them.
    click(visual, "ai-skill-switch-naming-rules".into());
    click(visual, "settings-nav-editor".into());
    click(visual, "settings-reset-section-editor".into());
    assert_eq!(draft_of(&app, visual).ai.skills_off.len(), 1);
}

/// The names of the skill blocks a request's user message carried, the ones that could not be
/// used marked with `!`.
fn sent_skills(armed: &Armed, request: usize, message: usize) -> Vec<String> {
    input_of(armed, request, message)
        .1
        .iter()
        .filter_map(|added| match added {
            engine_ai::Attached::Skill { name, text, .. } => Some(
                if text.contains("could not be used") {
                    format!("!{name}")
                } else {
                    name.clone()
                },
            ),
            _ => None,
        })
        .collect()
}

/// `/`, Enter: the first skill of the list, `naming-rules`.
fn pick_first(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    typed(visual, "/");
    wait_rows(app, visual, "naming-rules");
    keys(visual, "enter");
}

#[gpui::test]
fn a_picked_skill_goes_whatever_follows_or_precedes_it(cx: &mut TestAppContext) {
    let dir = skills_folder();
    let (app, visual, armed) =
        skills_app(cx, vec![say("a"), say("b"), say("c")], dir.path());
    pick_first(&app, visual);
    keys(visual, "backspace");
    typed(visual, ", check orders");
    enter_and_wait(&app, visual);
    assert_eq!(input_of(&armed, 0, 0).0, "/naming-rules, check orders");
    assert_eq!(sent_skills(&armed, 0, 0), ["naming-rules"]);

    pick_first(&app, visual);
    typed(visual, "check orders");
    to_start(visual);
    typed(visual, "Please ");
    enter_and_wait(&app, visual);
    assert_eq!(input_of(&armed, 1, 2).0, "Please /naming-rules check orders");
    assert_eq!(sent_skills(&armed, 1, 2), ["naming-rules"]);

    // The token deleted again: nothing goes.
    pick_first(&app, visual);
    keys(visual, "backspace");
    keys(visual, "backspace");
    typed(visual, "check");
    enter_and_wait(&app, visual);
    assert!(sent_skills(&armed, 2, 4).is_empty());
    assert_eq!(skill_items(&app, visual), ["naming-rules", "naming-rules"]);
}

#[gpui::test]
fn a_picked_skill_goes_with_a_held_message_and_with_one_typed_while_an_answer_runs(
    cx: &mut TestAppContext,
) {
    let dir = skills_folder();
    let (release, gate) = std::sync::mpsc::channel();
    let slow = Step::Wait {
        text: "thinking".into(),
        gate,
    };
    let (app, visual, armed) = skills_app(cx, vec![say("a"), slow, say("c")], dir.path());
    // Held: an action's message that was not sent, for another database of the connection.
    let target = engine_ai::Scope {
        connection_id: WAREHOUSE.into(),
        database: Some("reporting".into()),
        schema: Some("analytics".into()),
    };
    let panel = panel_of(&app, visual);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.hold(
                "compare".into(),
                "Not sent yet.".into(),
                Some((target, "warehouse".into())),
                window,
                cx,
            )
        })
    });
    settle(visual);
    keys(visual, &chord("secondary-a"));
    keys(visual, "backspace");
    pick_first(&app, visual);
    typed(visual, "compare");
    to_start(visual);
    typed(visual, "Now ");
    enter_and_wait(&app, visual);
    assert_eq!(sent_skills(&armed, 0, 0), ["naming-rules"]);

    // Typed while an answer runs: Enter does not send, the token stays and goes later.
    typed(visual, "slow one");
    keys(visual, "enter");
    wait_chat(visual, "the run", |visual| is_running(&app, visual));
    pick_first(&app, visual);
    typed(visual, "next");
    to_start(visual);
    typed(visual, "And ");
    keys(visual, "enter");
    assert_eq!(composer_value(&app, visual), "And /naming-rules next");
    release.send(()).unwrap();
    wait_chat(visual, "the slow answer", |visual| !is_running(&app, visual));
    settle(visual);
    enter_and_wait(&app, visual);
    assert_eq!(sent_skills(&armed, 2, 4), ["naming-rules"]);
}

#[gpui::test]
fn a_picked_skill_that_cannot_be_used_is_said_not_dropped(cx: &mut TestAppContext) {
    let dir = skills_folder();
    skill_file(dir.path(), "zz-broken", "name: zz-broken\ndescription: d", "Body.");
    let (app, visual, armed) =
        skills_app(cx, vec![say("a"), say("b"), say("c")], dir.path());

    // Deleted.
    typed(visual, "/");
    wait_rows(&app, visual, "naming-rules");
    typed(visual, "rev");
    keys(visual, "enter");
    std::fs::remove_dir_all(dir.path().join("revenue-rules")).unwrap();
    typed(visual, "check");
    enter_and_wait(&app, visual);
    assert_eq!(sent_skills(&armed, 0, 0), ["!revenue-rules"]);
    assert!(shown(visual, "assistant-skill-left-out-1"), "said in the chat");
    assert!(!shown(visual, "assistant-skill-1"), "not the chip of one that went");

    // Switched off.
    pick_first(&app, visual);
    switch_off(&app, visual, "naming-rules");
    typed(visual, "check");
    enter_and_wait(&app, visual);
    assert_eq!(sent_skills(&armed, 1, 2), ["!naming-rules"]);

    // Its file no longer reads.
    typed(visual, "/");
    wait_rows(&app, visual, "zz-broken");
    keys(visual, "enter");
    std::fs::write(dir.path().join("zz-broken/SKILL.md"), "nothing").unwrap();
    typed(visual, "check");
    enter_and_wait(&app, visual);
    assert_eq!(sent_skills(&armed, 2, 4), ["!zz-broken"]);
}

#[gpui::test]
fn a_retry_keeps_a_picked_skill_or_says_it_is_gone(cx: &mut TestAppContext) {
    let dir = skills_folder();
    let fail = || {
        Step::Fail(engine_ai::ProviderError::Overloaded(
            super::assistant::scripted::failure("busy"),
        ))
    };
    let (app, visual, armed) =
        skills_app(cx, vec![fail(), fail(), say("ok")], dir.path());
    pick_first(&app, visual);
    typed(visual, "check");
    to_start(visual);
    typed(visual, "Please ");
    enter_and_wait(&app, visual);
    let retry = |visual: &mut gpui::VisualTestContext| {
        app.update(visual, |this, cx| assert!(this.assistant_retry(cx)));
        wait_chat(visual, "the retry", |visual| !is_running(&app, visual));
        settle(visual);
    };
    retry(visual);
    assert_eq!(sent_skills(&armed, 1, 0), ["naming-rules"]);
    switch_off(&app, visual, "naming-rules");
    retry(visual);
    assert_eq!(sent_skills(&armed, 2, 0), ["!naming-rules"]);
    assert!(shown(visual, "assistant-skill-left-out-1"));
}

#[gpui::test]
fn history_shows_again_a_skill_picked_behind_other_words_and_one_that_was_not_used(
    cx: &mut TestAppContext,
) {
    let dir = skills_folder();
    let (app, visual, _armed, _kept, _store) =
        kept_app(cx, vec![say("a"), say("b")], "read", 0);
    use_skills(&app, visual, dir.path());
    pick_first(&app, visual);
    typed(visual, "check");
    to_start(visual);
    typed(visual, "Please ");
    enter_and_wait(&app, visual);
    pick_first(&app, visual);
    switch_off(&app, visual, "naming-rules");
    typed(visual, "again");
    enter_and_wait(&app, visual);
    let id = open_conversation_id(&app, visual).unwrap();

    wait_history(&app, visual, 1);
    let chat = chat_of(&app, visual);
    let scope = chat.read_with(visual, |chat, _| chat.scope().cloned());
    app.update(visual, |this, cx| {
        chat.update(cx, |chat, cx| chat.new_chat(scope, "warehouse", cx));
        this.assistant_sync(cx);
    });
    settle(visual);
    open_history_menu(visual);
    click(visual, "assistant-history-row-0".into());
    wait_chat(visual, "the conversation", |visual| {
        open_conversation_id(&app, visual).as_deref() == Some(id.as_str())
    });
    settle(visual);
    assert!(shown(visual, "assistant-skill-1"));
    assert!(shown(visual, "assistant-skill-left-out-4"));
}

/// A chat without a connection cannot send, with skills or without: the composer is disabled.
#[gpui::test]
fn without_a_connection_no_skill_list_opens_in_the_disabled_composer(
    cx: &mut TestAppContext,
) {
    let dir = skills_folder();
    let (app, visual, armed) = skills_app(cx, vec![], dir.path());
    let chat = chat_of(&app, visual);
    app.update(visual, |this, cx| {
        chat.update(cx, |chat, cx| chat.new_chat(None, "", cx));
        this.assistant_sync(cx);
    });
    settle(visual);
    chat.read_with(visual, |chat, _| {
        assert_eq!(chat.status().readiness, Readiness::NoConnection)
    });
    click(visual, "assistant-composer".into());
    typed(visual, "/");
    keys(visual, "enter");
    assert_eq!(composer_value(&app, visual), "");
    assert!(mention_rows(&app, visual).is_none() && !shown(visual, "assistant-mention"));
    assert_eq!(armed.provider.calls(), 0);
}

/// The bounds of `selector`, drawn or scrolled out of sight.
fn scene_bounds(visual: &mut gpui::VisualTestContext, selector: &str) -> gpui::Bounds<gpui::Pixels> {
    visual
        .debug_bounds(leak(selector.to_owned()))
        .unwrap_or_else(|| panic!("{selector} is rendered"))
}

/// The scenario `name` in the window the captures use: the section starts near the top and it
/// and `parts` are all inside the page, above its footer.
fn section_in_view(cx: &mut TestAppContext, name: &str, parts: &[&str]) {
    cx.dispatcher.allow_parking();
    let (_app, visual) = scenario_app(cx, name);
    visual.simulate_resize(gpui::size(gpui::px(1280.0), gpui::px(860.0)));
    wait_chat(visual, "the section", |visual| {
        parts.iter().all(|part| shown(visual, part))
    });
    settle(visual);
    let section = scene_bounds(visual, "ai-skills");
    let footer = scene_bounds(visual, "settings-reset-defaults").top();
    assert!(
        section.top() >= gpui::px(0.0) && section.top() < gpui::px(160.0),
        "{name}: the section starts at {:?}",
        section.top()
    );
    for part in parts.iter().copied().chain(["ai-skills"]) {
        let bounds = scene_bounds(visual, part);
        assert!(
            bounds.top() >= section.top() && bounds.bottom() <= footer,
            "{name}: {part} at {bounds:?}, the footer at {footer:?}"
        );
        assert!(bounds.right() <= gpui::px(1280.0), "{name}: {part} at {bounds:?}");
    }
}

#[gpui::test]
fn the_settings_skills_scenario_shows_the_section_inside_the_window(cx: &mut TestAppContext) {
    section_in_view(
        cx,
        "settings-ai-skills",
        &[
            "ai-skill-naming-rules",
            "ai-skill-revenue-rules",
            "ai-skill-slow-query-checklist",
            "ai-skill-kinds-revenue-rules",
            "ai-skill-problem-draft",
        ],
    );
}

#[gpui::test]
fn the_empty_skills_scenario_shows_the_empty_state_inside_the_window(cx: &mut TestAppContext) {
    section_in_view(cx, "settings-ai-skills-empty", &["ai-skills-new", "ai-skills-empty"]);
}
