mod common;

use std::time::Duration;

use common::{RunBehavior, TestEnv, create_session, prompt_params, spawn_server};
use loom_core::Message;
use loom_protocol::{
    DEFAULT_SESSION_HISTORY_LIMIT, MAX_SESSION_HISTORY_LIMIT, SNAPSHOT_MESSAGE_LIMIT,
};
use loom_session::{EntryKind, SessionStore};
use serde_json::{Value, json};

fn message_ids(result: &Value) -> Vec<String> {
    result["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["entry_id"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn append_messages(env: &TestEnv, session_id: &str, start: usize, count: usize) -> Vec<String> {
    let store = env.store();
    (start..start + count)
        .map(|index| {
            let text = format!("msg-{index}");
            let message = if index % 2 == 0 {
                Message::user(text)
            } else {
                Message::assistant_text(text)
            };
            store
                .append(session_id, EntryKind::Message { message })
                .unwrap()
                .id
        })
        .collect()
}

#[tokio::test]
async fn session_history_pages_backwards_in_chronological_order() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let ids = append_messages(&env, &session_id, 0, 5);

    let page = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 2}),
        )
        .await;
    assert_eq!(page["session_id"], session_id);
    assert_eq!(page["leaf"], ids[4]);
    assert_eq!(message_ids(&page), vec![ids[3].clone(), ids[4].clone()]);
    assert_eq!(page["next_cursor"], ids[3]);
    assert_eq!(
        page["messages"][0]["message"]["content"][0]["text"],
        "msg-3"
    );
    assert_eq!(
        page["messages"][1]["message"]["content"][0]["text"],
        "msg-4"
    );

    let page = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": ids[3],
                "limit": 2
            }),
        )
        .await;
    assert_eq!(message_ids(&page), vec![ids[1].clone(), ids[2].clone()]);
    assert_eq!(page["next_cursor"], ids[1]);

    let page = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": ids[1],
                "limit": 2
            }),
        )
        .await;
    assert_eq!(message_ids(&page), vec![ids[0].clone()]);
    assert!(page.get("next_cursor").is_none());

    let empty = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": ids[0],
                "limit": 2
            }),
        )
        .await;
    assert!(empty["messages"].as_array().unwrap().is_empty());
    assert!(empty.get("next_cursor").is_none());

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert!(loaded["snapshot"].get("history_cursor").is_none());
}

#[tokio::test]
async fn session_history_validates_limits_cursors_and_compaction_summary() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let unknown_session = client
        .call_err("session/history", json!({"session_id": "missing-session"}))
        .await;
    assert_eq!(unknown_session["code"], -32002);

    let session_id = create_session(&mut client).await;
    let ids = append_messages(&env, &session_id, 0, 4);
    let store = env.store();
    let compaction = store
        .append(
            &session_id,
            EntryKind::Compaction {
                summary: "compacted".into(),
                replaces_up_to: ids[1].clone(),
                tokens_before: None,
                first_kept_entry_id: Some(ids[2].clone()),
            },
        )
        .unwrap();
    let tail = append_messages(&env, &session_id, 4, 1);

    let page = client
        .call("session/history", json!({"session_id": session_id}))
        .await;
    let messages = page["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert!(messages[0].get("entry_id").is_none());
    assert_eq!(
        messages[0]["message"]["content"][0]["text"],
        "[compaction summary]\ncompacted"
    );
    assert_eq!(
        message_ids(&page),
        vec![
            String::new(),
            ids[2].clone(),
            ids[3].clone(),
            tail[0].clone()
        ]
    );
    assert!(page.get("next_cursor").is_none());

    let page = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 2}),
        )
        .await;
    assert_eq!(message_ids(&page), vec![ids[3].clone(), tail[0].clone()]);
    assert_eq!(page["next_cursor"], ids[3]);

    let page = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": ids[3],
                "limit": 2
            }),
        )
        .await;
    let messages = page["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(messages[0].get("entry_id").is_none());
    assert_eq!(messages[1]["entry_id"], ids[2]);
    assert!(page.get("next_cursor").is_none());

    for cursor in [
        ids[0].clone(),
        compaction.id.clone(),
        "missing-entry".into(),
    ] {
        let error = client
            .call_err(
                "session/history",
                json!({"session_id": session_id, "before_entry_id": cursor}),
            )
            .await;
        assert_eq!(error["code"], -32602);
        assert_eq!(error["data"]["kind"], "invalid_request");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("unknown history cursor")
        );
    }

    for limit in [0, MAX_SESSION_HISTORY_LIMIT + 1] {
        let error = client
            .call_err(
                "session/history",
                json!({"session_id": session_id, "limit": limit}),
            )
            .await;
        assert_eq!(error["code"], -32602);
        assert_eq!(error["data"]["kind"], "invalid_request");
    }
    let missing = client.call_err("session/history", json!({})).await;
    assert_eq!(missing["code"], -32602);
}

#[tokio::test]
async fn snapshot_is_bounded_and_history_backfills_older_messages() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let total = SNAPSHOT_MESSAGE_LIMIT + 5;
    let ids = append_messages(&env, &session_id, 0, total);

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let snapshot = &loaded["snapshot"];
    let messages = snapshot["messages"].as_array().unwrap();
    assert_eq!(messages.len(), SNAPSHOT_MESSAGE_LIMIT);
    assert_eq!(messages[0]["entry_id"], ids[5]);
    assert_eq!(
        messages[SNAPSHOT_MESSAGE_LIMIT - 1]["entry_id"],
        ids[total - 1]
    );
    assert_eq!(snapshot["history_cursor"], ids[5]);

    let backfill = client
        .call(
            "session/history",
            json!({
                "session_id": session_id,
                "before_entry_id": snapshot["history_cursor"],
                "limit": DEFAULT_SESSION_HISTORY_LIMIT
            }),
        )
        .await;
    assert_eq!(message_ids(&backfill), ids[..5].to_vec());
    assert!(backfill.get("next_cursor").is_none());

    let default_page = client
        .call("session/history", json!({"session_id": session_id}))
        .await;
    let default_messages = default_page["messages"].as_array().unwrap();
    assert_eq!(
        default_messages.len(),
        DEFAULT_SESSION_HISTORY_LIMIT as usize
    );
    assert_eq!(
        default_messages[0]["entry_id"],
        ids[total - DEFAULT_SESSION_HISTORY_LIMIT as usize]
    );
    assert_eq!(
        default_page["next_cursor"],
        ids[total - DEFAULT_SESSION_HISTORY_LIMIT as usize]
    );

    let max_page = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": MAX_SESSION_HISTORY_LIMIT}),
        )
        .await;
    assert_eq!(max_page["messages"].as_array().unwrap().len(), total);
    assert_eq!(message_ids(&max_page), ids);
    assert!(max_page.get("next_cursor").is_none());
}

#[tokio::test]
async fn session_history_reads_during_active_turn_without_emitting_events() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "waiting", "follow_up"),
        )
        .await;
    client
        .events_until(|params| {
            matches!(
                params.event,
                loom_protocol::SessionEvent::MessageDelta { .. }
            )
        })
        .await;

    let page = tokio::time::timeout(
        Duration::from_secs(1),
        client.call("session/history", json!({"session_id": session_id})),
    )
    .await
    .expect("session/history must not wait on the active turn");
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        page["messages"][0]["message"]["content"][0]["text"],
        "waiting"
    );
    let stray: Vec<&Value> = client
        .inbox
        .iter()
        .chain(client.responses.iter())
        .filter(|message| message.get("method").and_then(Value::as_str) == Some("session/event"))
        .collect();
    assert!(stray.is_empty(), "unexpected events: {stray:?}");

    tokio::time::timeout(
        Duration::from_secs(2),
        client.call("session/cancel", json!({"session_id": session_id})),
    )
    .await
    .expect("cancel response");
    tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("turn ends");
}
