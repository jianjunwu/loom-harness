mod app_server_support;
mod subagent_support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_coding_agent::session::CodingSession;
use loom_core::{AgentEvent, ContentBlock, Message, ModelProvider, Role};
use loom_protocol::SessionEvent;
use loom_testing::ScriptedProvider;
use serde_json::json;

use subagent_support::{
    all_text, assistant_calls, assistant_text, child_session_id, run, test_config, tool_call,
    tool_result_text, workspace,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn result_text(result: &loom_core::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn foreground_delegate_forwards_child_events_with_child_id() {
    let (_dir, ws) = workspace();
    std::fs::write(ws.join("note.txt"), "hello child").unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "do X"}),
        )]),
        tool_call("call_read", "read", json!({"path": "note.txt"})),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::new_with_provider(&ws, test_config(), provider).unwrap();
    let recorded: Arc<Mutex<Vec<(String, AgentEvent)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_records = recorded.clone();
    session.set_child_event_sink(Arc::new(move |child_id, event| {
        sink_records.lock().unwrap().push((child_id, event));
    }));

    assert_eq!(
        run(&mut session, "please delegate").await,
        loom_core::AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    let child_id = child_session_id(&delegate_text);
    let events = recorded.lock().unwrap().clone();
    assert!(!events.is_empty(), "delegate run must forward child events");
    assert!(
        events.iter().all(|(id, _)| id == &child_id),
        "all child events must carry the child session id"
    );
    assert!(matches!(
        events.first().map(|(_, event)| event),
        Some(AgentEvent::AgentStart)
    ));
    assert!(matches!(
        events.last().map(|(_, event)| event),
        Some(AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed
        })
    ));
    assert!(
        events.iter().any(|(_, event)| matches!(
            event,
            AgentEvent::ToolExecutionStart { tool_name, .. } if tool_name == "read"
        )),
        "child tool start not forwarded"
    );
    assert!(
        events.iter().any(|(_, event)| matches!(
            event,
            AgentEvent::ToolExecutionEnd { tool_name, is_error: false, .. } if tool_name == "read"
        )),
        "child tool end not forwarded"
    );
    assert!(
        events.iter().any(|(_, event)| matches!(
            event,
            AgentEvent::MessageEnd { message }
                if message.role == Role::Assistant && message_text(message) == "child done"
        )),
        "child message end not forwarded"
    );
}

#[tokio::test]
async fn app_server_forwards_child_events_and_reads_child_history_without_runtime() {
    let (_dir, ws) = workspace();
    std::fs::write(ws.join("note.txt"), "hello child").unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "do X"}),
        )]),
        tool_call("call_read", "read", json!({"path": "note.txt"})),
        assistant_text("child done"),
        assistant_text("parent done"),
        assistant_text("parent again"),
    ]));
    let (mut client, _handle) =
        app_server_support::spawn_server(&ws, test_config(), Some(provider));
    client.initialize().await;
    let session_id = app_server_support::create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            app_server_support::text_prompt(&session_id, "please delegate", "follow_up"),
        )
        .await;

    let mut collected = Vec::new();
    let mut parent_ended = false;
    let mut child_ended = false;
    while !(parent_ended && child_ended) {
        let params = tokio::time::timeout(TIMEOUT, client.next_event())
            .await
            .expect("parent and child events in time");
        if matches!(params.event, SessionEvent::AgentEnd { .. }) {
            if params.session_id == session_id {
                parent_ended = true;
            } else {
                child_ended = true;
            }
        }
        collected.push(params);
    }

    let delegate_text = collected
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                tool_name, result, ..
            } if tool_name == "delegate" && params.session_id == session_id => {
                Some(result_text(result))
            }
            _ => None,
        })
        .expect("delegate tool end on parent");
    let child_id = child_session_id(&delegate_text);
    let child_events: Vec<_> = collected
        .iter()
        .filter(|params| params.session_id == child_id)
        .collect();
    assert!(!child_events.is_empty(), "no child events forwarded");
    assert!(
        collected
            .iter()
            .filter(|params| params.session_id != child_id)
            .all(|params| params.session_id == session_id)
    );
    for (index, params) in child_events.iter().enumerate() {
        assert_eq!(params.seq, index as u64 + 1);
    }
    assert!(child_events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::MessageEnd { message, .. }
            if message.role == Role::Assistant && all_text(message) == "child done"
    )));
    assert!(child_events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::ToolStart { tool_name, .. } if tool_name == "read"
    )));
    assert!(child_events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::ToolEnd {
            tool_name,
            is_error: false,
            ..
        } if tool_name == "read"
    )));

    // Child history reads the finished child session from the store directly.
    let history = client
        .call("session/history", json!({"session_id": child_id}))
        .await;
    assert_eq!(history["session_id"], child_id);
    let messages = history["messages"].as_array().unwrap();
    let texts: Vec<String> = messages
        .iter()
        .map(|item| {
            item["message"]["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    assert!(
        texts.iter().any(|text| text == "do X"),
        "child history missing prompt: {texts:?}"
    );
    assert!(
        texts.iter().any(|text| text == "child done"),
        "child history missing answer: {texts:?}"
    );

    // Reading history did not register a runtime for the child id.
    let cancel = client
        .call_err("session/cancel", json!({"session_id": child_id}))
        .await;
    assert_eq!(cancel["code"], -32002);
    let prompt = client
        .request(
            "session/prompt",
            app_server_support::text_prompt(&child_id, "nope", "follow_up"),
        )
        .await
        .expect_err("child session is not a registered runtime");
    assert_eq!(prompt["code"], -32002);

    // The parent session remains usable after child history reads.
    client
        .call(
            "session/prompt",
            app_server_support::text_prompt(&session_id, "again", "follow_up"),
        )
        .await;
    let follow_up = tokio::time::timeout(TIMEOUT, async {
        let mut events = Vec::new();
        loop {
            let params = client.next_event().await;
            let done = params.session_id == session_id
                && matches!(params.event, SessionEvent::AgentEnd { .. });
            events.push(params);
            if done {
                return events;
            }
        }
    })
    .await
    .expect("follow-up turn ends");
    assert!(follow_up.iter().any(|params| matches!(
        &params.event,
        SessionEvent::MessageEnd { message, .. }
            if message.role == Role::Assistant && all_text(message) == "parent again"
    )));
}
