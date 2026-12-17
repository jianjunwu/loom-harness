mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    RunBehavior, TestEnv, assistant_with_usage, create_session, prompt_params, spawn_server,
};
use loom_core::{AgentEndReason, AgentEvent, Role};
use loom_protocol::SessionEvent;
use serde_json::json;
use tokio::sync::Notify;

fn second_script(text: &str) -> Vec<AgentEvent> {
    vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageEnd {
            message: assistant_with_usage(text, None),
        },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ]
}

#[tokio::test]
async fn steer_after_agent_end_routes_to_follow_up_instead_of_ended_turn() {
    let emitted = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![
        RunBehavior::GatedEnd {
            emitted: emitted.clone(),
            release: release.clone(),
        },
        RunBehavior::Script(second_script("second")),
    ]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let first = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    let first_turn = first["turn_id"].as_str().unwrap().to_string();
    client.until_agent_end().await;

    // The first turn task still occupies the active slot (blocked until
    // release), but the backend turn already ended. A steer must queue a
    // follow-up turn instead of attaching to the ended turn.
    let steer = tokio::time::timeout(
        Duration::from_secs(1),
        client.call(
            "session/prompt",
            prompt_params(&session_id, "after end", "steer"),
        ),
    )
    .await
    .expect("steer must not block on the ended turn");
    assert_eq!(steer["queued"], true);
    let steer_turn = steer["turn_id"].as_str().unwrap();
    assert_ne!(
        steer_turn, first_turn,
        "steer after agent_end must allocate a follow-up turn"
    );

    release.notify_one();
    let events = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("follow-up turn must run after the blocked turn task finishes");
    assert!(events.iter().any(|params| match &params.event {
        SessionEvent::MessageEnd { message, .. } if message.role == Role::User => message
            .content
            .iter()
            .any(|block| matches!(block, loom_core::ContentBlock::Text { text } if text == "after end")),
        _ => false,
    }));
    let inputs = env.inputs();
    assert_eq!(inputs.len(), 2, "follow-up input must start a second turn");
    assert!(format!("{:?}", inputs[1]).contains("after end"));
    assert!(
        !format!("{:?}", env.hooks.steers.lock().unwrap()).contains("after end"),
        "ended turn must not receive the steer"
    );
}

#[tokio::test]
async fn steer_targets_active_turn_and_follow_ups_queue_in_order() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![
        RunBehavior::Gated {
            started: started.clone(),
            release: release.clone(),
        },
        RunBehavior::Script(second_script("second")),
        RunBehavior::Script(second_script("third")),
    ]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let first = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    assert_eq!(first["queued"], false);
    let first_turn = first["turn_id"].as_str().unwrap().to_string();
    started.notified().await;

    // Steer joins the running turn and is delivered through the steer sink.
    let steer = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "steer me", "steer"),
        )
        .await;
    assert_eq!(steer["queued"], true);
    assert_eq!(steer["turn_id"].as_str().unwrap(), first_turn);
    let mut steer_delivered = false;
    for _ in 0..200 {
        let steered = env.hooks.steers.lock().unwrap().clone();
        if steered
            .iter()
            .any(|input| format!("{input:?}").contains("steer me"))
        {
            steer_delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(steer_delivered, "steer input must reach the steer sink");

    // Follow-ups allocate new turn ids and run after the active turn ends.
    let follow_one = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "follow one", "follow_up"),
        )
        .await;
    assert_eq!(follow_one["queued"], true);
    let second_turn = follow_one["turn_id"].as_str().unwrap().to_string();
    assert_ne!(second_turn, first_turn);
    let follow_two = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "follow two", "follow_up"),
        )
        .await;
    assert_eq!(follow_two["queued"], true);
    let third_turn = follow_two["turn_id"].as_str().unwrap().to_string();
    assert_ne!(third_turn, second_turn);
    assert_ne!(third_turn, first_turn);

    release.notify_one();

    // Collect through all three agent_end events.
    let mut events = Vec::new();
    let mut agent_ends = 0;
    while agent_ends < 3 {
        let params = client.next_event().await;
        if matches!(params.event, SessionEvent::AgentEnd { .. }) {
            agent_ends += 1;
        }
        events.push(params);
    }
    for (index, params) in events.iter().enumerate() {
        assert_eq!(params.seq, index as u64 + 1);
    }

    let user_starts: Vec<(String, String)> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageStart {
                role: Role::User,
                turn_id,
                ..
            } => Some(turn_id.clone()),
            _ => None,
        })
        .map(|turn| (turn, String::new()))
        .collect();
    assert_eq!(user_starts.len(), 4);
    assert_eq!(user_starts[0].0, first_turn);
    assert_eq!(
        user_starts[1].0, first_turn,
        "accepted steer inputs synthesize a user message pair for the active turn"
    );
    assert_eq!(user_starts[2].0, second_turn);
    assert_eq!(user_starts[3].0, third_turn);

    let user_texts: Vec<String> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::User => {
                match message.content.first() {
                    Some(loom_core::ContentBlock::Text { text }) => Some(text.clone()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        user_texts,
        vec!["first", "steer me", "follow one", "follow two"]
    );

    let assistant_texts: Vec<String> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                match message.content.first() {
                    Some(loom_core::ContentBlock::Text { text }) => Some(text.clone()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect();
    assert_eq!(assistant_texts, vec!["partial", "second", "third"]);

    // Backend saw three turns in queue order; the steer was not a turn.
    let inputs = env.inputs();
    assert_eq!(inputs.len(), 3);
    assert!(format!("{:?}", inputs[0]).contains("first"));
    assert!(format!("{:?}", inputs[1]).contains("follow one"));
    assert!(format!("{:?}", inputs[2]).contains("follow two"));

    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["status"], "idle");
    // The synthesized steer message_end is covered by the snapshot seq, so the
    // snapshot keeps it even though this scripted backend never stored it.
    assert_eq!(load["snapshot"]["messages"].as_array().unwrap().len(), 7);
}
