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

/// What released versions wrote: text and tool results, no `input` block.
#[test]
fn a_conversation_stored_by_a_released_version_still_opens() {
    let old = r#"{"scope":{"connection_id":"c1"},"context":null,"messages":[{"role":"user","content":[{"type":"text","text":"q"}]},{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"list_tables","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"{}"}]},{"role":"assistant","content":[{"type":"text","text":"Done."}]}],"pending_notes":[],"form":{"drop_thinking_before":0,"notes_in_user_turn":false},"effort":"medium","drops_reported":false}"#;
    let conversation: Conversation = serde_json::from_str(old).unwrap();
    assert_eq!(serde_json::to_string(&conversation).unwrap(), old);
}
