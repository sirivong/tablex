//! What the app adds to a user message (table definitions) goes out with it, is stored with it,
//! and leaves a message without any exactly as it was.

use crate::test_support::*;
use crate::{Assistant, AssistantEvent, Attached, Conversation, Message, UserBlock, UserInput};
use engine_agent::CancelToken;
use serde_json::{json, Value};

fn tables() -> Attached {
    Attached::Tables {
        names: vec!["users".into()],
        left_out: vec!["gone".into()],
        no_fields: Vec::new(),
        text: "DEFINITIONS".into(),
    }
}

fn run(harness: &mut Harness, text: &str, attached: Vec<Attached>) {
    Assistant::new(&harness.provider, &harness.layer, harness.config.clone())
        .run(
            &mut harness.conversation,
            UserInput {
                text: text.into(),
                attached,
            },
            &mut |_: AssistantEvent<'_>| {},
            &CancelToken::new(),
        )
        .unwrap();
}

fn file() -> Attached {
    Attached::File {
        name: "q.sql".into(),
        size: 8,
        text: "Attached file q.sql".into(),
    }
}

fn image() -> Attached {
    Attached::Image {
        name: "a.png".into(),
        size: 3,
        media_type: "image/png".into(),
        data: Some("QUJD".into()),
    }
}

/// The content of the user message of request `index`, without the cache mark.
fn sent(harness: &Harness, index: usize, message: usize) -> Value {
    let mut content = harness.transport.request(index).json()["messages"][message]["content"].clone();
    for block in content.as_array_mut().unwrap() {
        block.as_object_mut().unwrap().remove("cache_control");
    }
    content
}

#[test]
fn the_definitions_go_before_the_typed_text_in_the_same_message() {
    let mut harness = Harness::new(vec![text_reply("One.").into(), text_reply("Two.").into()]);
    run(&mut harness, "about @users", vec![tables()]);
    let expected = json!([
        {"type": "text", "text": "DEFINITIONS"},
        {"type": "text", "text": "about @users"},
    ]);
    assert_eq!(sent(&harness, 0, 0), expected);
    // The cache mark is on the last block of the last user message, as it was.
    let marked = harness.transport.request(0).json()["messages"][0]["content"].clone();
    assert!(marked[0].get("cache_control").is_none());
    assert_eq!(marked[1]["cache_control"], json!({"type": "ephemeral"}));
    // The history keeps sending it.
    run(&mut harness, "and?", Vec::new());
    assert_eq!(sent(&harness, 1, 0), expected);
    assert_eq!(sent(&harness, 1, 2), json!([{"type": "text", "text": "and?"}]));
}

#[test]
fn a_message_with_nothing_added_is_stored_and_sent_as_before() {
    let mut harness = Harness::new(vec![text_reply("Hi.").into()]);
    run(&mut harness, "hello", Vec::new());
    assert_eq!(
        harness.conversation.messages()[0],
        Message::user_text("hello")
    );
    let stored = serde_json::to_value(&harness.conversation).unwrap();
    assert_eq!(
        stored["messages"][0],
        json!({"role": "user", "content": [{"type": "text", "text": "hello"}]})
    );
}

#[test]
fn a_message_with_definitions_round_trips_through_its_stored_form() {
    let mut harness = Harness::new(vec![text_reply("One.").into()]);
    run(&mut harness, "about @users", vec![tables()]);
    let stored = serde_json::to_value(&harness.conversation).unwrap();
    assert_eq!(
        stored["messages"][0]["content"],
        json!([{"type": "input", "text": "about @users", "attached": [
            {"kind": "tables", "names": ["users"], "left_out": ["gone"], "text": "DEFINITIONS"}
        ]}])
    );
    let read: Conversation = serde_json::from_value(stored).unwrap();
    assert_eq!(read, harness.conversation);
}

#[test]
fn a_message_of_additions_only_is_valid_and_an_empty_one_is_not() {
    let stored = |block: Value| {
        serde_json::from_value::<Conversation>(json!({
            "scope": null, "context": null,
            "messages": [{"role": "user", "content": [block]}]
        }))
    };
    let read = stored(json!({"type": "input", "attached": [
        {"kind": "tables", "names": [], "text": "DEFINITIONS"}
    ]}))
    .unwrap();
    let Message::User { content } = &read.messages()[0] else {
        panic!("a user message")
    };
    assert!(matches!(&content[0], UserBlock::Input { text, .. } if text.is_empty()));
    assert!(stored(json!({"type": "input", "text": " ", "attached": []})).is_err());
}

#[test]
fn an_image_goes_to_anthropic_as_a_base64_block_and_a_file_as_text() {
    let mut harness = Harness::new(vec![text_reply("A cat.").into(), text_reply("Yes.").into()]);
    run(&mut harness, "what is it?", vec![image(), file()]);
    let expected = json!([
        {"type": "text", "text": "Image file \"a.png\":"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}},
        {"type": "text", "text": "Attached file q.sql"},
        {"type": "text", "text": "what is it?"},
    ]);
    assert_eq!(sent(&harness, 0, 0), expected);
    run(&mut harness, "sure?", Vec::new());
    assert_eq!(sent(&harness, 1, 0), expected, "the history sends it again");
}

#[test]
fn attachments_alone_are_a_message_and_the_last_one_carries_the_cache_mark() {
    let mut harness = Harness::new(vec![text_reply("A cat.").into()]);
    run(&mut harness, "", vec![image()]);
    assert_eq!(
        harness.transport.request(0).json()["messages"][0]["content"],
        json!([{"type": "text", "text": "Image file \"a.png\":"},
               {"type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"},
                "cache_control": {"type": "ephemeral"}}])
    );
}

#[test]
fn an_image_is_stored_by_name_only_and_sent_as_a_placeholder_once_read_back() {
    let mut harness = Harness::new(vec![text_reply("A cat.").into()]);
    run(&mut harness, "what is it?", vec![image()]);
    let stored = serde_json::to_string(&harness.conversation).unwrap();
    assert!(!stored.contains("QUJD"), "{stored}");
    assert!(
        stored.contains(r#"{"kind":"image","name":"a.png","size":3,"media_type":"image/png"}"#),
        "{stored}"
    );

    let mut reopened = Harness::new(vec![text_reply("I cannot see it.").into()]);
    reopened.conversation = serde_json::from_str(&stored).unwrap();
    run(&mut reopened, "and now?", Vec::new());
    assert_eq!(
        sent(&reopened, 0, 0),
        json!([
            {"type": "text", "text": "(An image named \"a.png\" was attached here. It was not kept, so it cannot be seen.)"},
            {"type": "text", "text": "what is it?"},
        ])
    );
}

#[test]
fn images_can_be_left_out_of_the_older_messages_without_touching_them() {
    let mut harness = Harness::new(vec![
        text_reply("A cat.").into(),
        text_reply("Another.").into(),
        text_reply("Done.").into(),
    ]);
    run(&mut harness, "first", vec![image()]);
    run(&mut harness, "second", vec![image()]);
    let newest = harness.conversation.newest_input().unwrap();
    assert_eq!(newest, 2);
    assert!(harness.conversation.has_images_before(newest));
    harness.conversation.set_images_left_out_before(newest);
    assert!(!harness.conversation.has_images_before(newest));
    let messages = harness.conversation.messages().to_vec();
    run(&mut harness, "third", Vec::new());
    let placeholder = "(An image named \"a.png\" was attached here. It was not kept, so it cannot be seen.)";
    assert_eq!(
        sent(&harness, 2, 0),
        json!([{"type": "text", "text": placeholder}, {"type": "text", "text": "first"}])
    );
    assert_eq!(sent(&harness, 2, 2)[1]["type"], "image", "the newer one is still sent");
    assert_eq!(harness.conversation.messages()[..4], messages[..]);
    // The boundary is stored with the conversation, and only when there is one.
    let stored = serde_json::to_value(&harness.conversation).unwrap();
    assert_eq!(stored["form"]["images_left_out_before"], json!(2));
    let read: Conversation = serde_json::from_value(stored).unwrap();
    assert_eq!(read.form(), harness.conversation.form());
}

/// What released versions wrote: text and tool results, no `input` block.
#[test]
fn a_conversation_stored_by_a_released_version_still_opens() {
    let old = r#"{"scope":{"connection_id":"c1"},"context":null,"messages":[{"role":"user","content":[{"type":"text","text":"q"}]},{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"list_tables","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"{}"}]},{"role":"assistant","content":[{"type":"text","text":"Done."}]}],"pending_notes":[],"form":{"drop_thinking_before":0,"notes_in_user_turn":false},"effort":"medium","drops_reported":false}"#;
    let conversation: Conversation = serde_json::from_str(old).unwrap();
    assert_eq!(serde_json::to_string(&conversation).unwrap(), old);
}

/// A reopened conversation sends a placeholder where an image was, so the thinking that followed
/// it no longer matches what stands before it. The API refuses it, the thinking is left out, and
/// the conversation goes on.
#[test]
fn thinking_after_an_image_is_given_up_once_when_the_reopened_conversation_is_refused() {
    use crate::tests::hardening::{thinking_turn, types_in, BINDING_400};

    let mut first = Harness::new(vec![thinking_turn().into(), text_reply("A cat.").into()]);
    run(&mut first, "what is it?", vec![image()]);
    let stored = serde_json::to_string(&first.conversation).unwrap();

    let mut reopened = Harness::new(vec![
        Reply::error(400, "invalid_request_error", BINDING_400).into(),
        text_reply("Still here.").into(),
    ]);
    reopened.conversation = serde_json::from_str(&stored).unwrap();
    run(&mut reopened, "and now?", Vec::new());
    assert_eq!(reopened.transport.request_count(), 2);
    // First as stored: the thinking is there, the image is its placeholder.
    let first_try = reopened.transport.request(0);
    assert_eq!(types_in(&first_try, 0), ["text", "text"]);
    assert_eq!(types_in(&first_try, 1), ["thinking", "redacted_thinking", "tool_use"]);
    assert_eq!(types_in(&reopened.transport.request(1), 1), ["tool_use"]);
    assert_eq!(reopened.conversation.form().drop_thinking_before, 4);
    assert!(matches!(
        reopened.conversation.messages().last(),
        Some(Message::Assistant { .. })
    ));
}
