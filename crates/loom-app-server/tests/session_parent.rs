mod common;

use common::{TestEnv, create_session, spawn_server};
use loom_session::{EntryKind, SessionStore, SubagentNotificationKind};
use serde_json::json;

#[tokio::test]
async fn session_list_reports_parent_session_id_from_subagent_metadata() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let parent = create_session(&mut client).await;
    let child = create_session(&mut client).await;
    let ordinary = create_session(&mut client).await;
    let store = env.store();
    store
        .append(
            &child,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: json!({
                    "parent_session_id": parent,
                    "parent_entry_id": null,
                    "mode": "fresh",
                    "name": "do X",
                    "worktree": false
                }),
            },
        )
        .unwrap();
    // Status records share the namespace but carry no parent id and must not
    // hide the earlier child metadata.
    store
        .append(
            &child,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: json!({
                    "record": "status",
                    "child_session_id": child,
                    "status": "running"
                }),
            },
        )
        .unwrap();

    // A parent-side ParentChildRecord also carries parent_session_id and must
    // not mark the parent session as its own child.
    store
        .append(
            &parent,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: json!({
                    "parent_session_id": parent,
                    "child_session_id": child,
                    "mode": "fresh",
                    "name": "do X",
                    "definition": "default"
                }),
            },
        )
        .unwrap();

    let listed = client.call("session/list", json!({})).await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 3);
    let child_entry = sessions
        .iter()
        .find(|entry| entry["session_id"] == child)
        .unwrap();
    assert_eq!(child_entry["parent_session_id"], parent);
    for id in [&parent, &ordinary] {
        let entry = sessions
            .iter()
            .find(|entry| entry["session_id"] == *id)
            .unwrap();
        assert!(
            entry.get("parent_session_id").is_none(),
            "ordinary session must omit parent_session_id: {entry}"
        );
    }
}

#[tokio::test]
async fn session_list_uses_earliest_child_metadata_and_ignores_other_records() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let first_parent = create_session(&mut client).await;
    let second_parent = create_session(&mut client).await;
    let tagged_child = create_session(&mut client).await;
    let legacy_child = create_session(&mut client).await;
    let status_only = create_session(&mut client).await;
    let store = env.store();

    // Tagged spawn entry pins the parent; later child_metadata, status, and
    // non-string record entries must not overwrite it.
    for data in [
        json!({"record": "child_metadata", "parent_session_id": first_parent, "depth": 1}),
        json!({"record": "child_metadata", "parent_session_id": second_parent, "depth": 1}),
        json!({"record": "status", "parent_session_id": second_parent, "status": "running"}),
        json!({"record": 7, "parent_session_id": second_parent}),
    ] {
        store
            .append(
                &tagged_child,
                EntryKind::Custom {
                    namespace: Some("subagent".to_string()),
                    data,
                },
            )
            .unwrap();
    }

    // Legacy untagged entries stay readable and the earliest one wins.
    for data in [
        json!({"parent_session_id": first_parent, "mode": "fresh"}),
        json!({"parent_session_id": second_parent, "mode": "fresh"}),
    ] {
        store
            .append(
                &legacy_child,
                EntryKind::Custom {
                    namespace: Some("subagent".to_string()),
                    data,
                },
            )
            .unwrap();
    }

    // Status-only records cannot mark a session as a child.
    store
        .append(
            &status_only,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: json!({"record": "status", "parent_session_id": first_parent}),
            },
        )
        .unwrap();

    let listed = client.call("session/list", json!({})).await;
    let sessions = listed["sessions"].as_array().unwrap();
    let parent_of = |id: &str| {
        sessions
            .iter()
            .find(|entry| entry["session_id"] == id)
            .unwrap()
            .get("parent_session_id")
            .cloned()
    };
    assert_eq!(parent_of(&tagged_child), Some(json!(first_parent)));
    assert_eq!(parent_of(&legacy_child), Some(json!(first_parent)));
    assert_eq!(parent_of(&status_only), None);
}

#[tokio::test]
async fn session_load_snapshot_includes_subagent_notification_projection() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    env.store()
        .append(
            &session_id,
            EntryKind::SubagentNotification {
                child_session_id: "child-1".to_string(),
                kind: SubagentNotificationKind::Completed,
                text: "finished".to_string(),
                definition: Some("reviewer".to_string()),
                tool_use_id: None,
                usage: None,
            },
        )
        .unwrap();
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let messages = loaded["snapshot"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["message"]["role"], "user");
    assert_eq!(
        messages[0]["message"]["content"][0]["text"],
        "[subagent notification: completed]\nchild: child-1\ndefinition: reviewer\n\nfinished"
    );
}
