// The user's skills with real keys and clicks: the composer's `/` list, the message that asks for
// one and the step of one the model loads. The skills are files in a temporary folder; the user's
// own are never looked at.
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
            ChatItem::Skill(name) => Some(name),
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
    let [engine_ai::Attached::Skill { name, text }] = attached.as_slice() else {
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
