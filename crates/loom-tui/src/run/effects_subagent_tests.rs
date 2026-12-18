use std::time::Duration;

use loom_app_client::{AppClient, ClientConfig, EventStream, connect_stream};
use loom_protocol::{parse_frame_bytes, read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::time::timeout;

use super::effects::execute_effect;
use crate::app::{Effect, RpcOutcome, SUBAGENT_HISTORY_LIMIT};

struct Peer {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Peer {
    fn new(stream: DuplexStream) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }

    async fn read_line(&mut self) -> Option<Value> {
        let frame = read_frame(&mut self.reader, 1024 * 1024)
            .await
            .expect("frame read")?;
        let line = parse_frame_bytes(&frame).expect("utf8 frame");
        Some(serde_json::from_str(line).expect("json frame"))
    }

    async fn send(&mut self, value: &Value) {
        let line = serde_json::to_string(value).expect("serialize frame");
        write_frame(&mut self.writer, &line)
            .await
            .expect("write frame");
    }
}

async fn connect_pair() -> (AppClient, EventStream, Peer) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, events) = connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
        .await
        .expect("connect");
    (client, events, Peer::new(peer_io))
}

#[tokio::test]
async fn load_subagent_history_effect_reads_child_session_with_bounded_limit() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move {
            execute_effect(
                Effect::LoadSubagentHistory {
                    session_id: "child-1".to_string(),
                },
                &client,
                "parent-session",
            )
            .await
        }
    });
    let request = peer.read_line().await.expect("session/history request");
    assert_eq!(request["method"], "session/history");
    assert_eq!(request["params"]["session_id"], "child-1");
    assert!(request["params"].get("before_entry_id").is_none());
    assert_eq!(
        request["params"]["limit"],
        u64::from(SUBAGENT_HISTORY_LIMIT)
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "session_id": "child-1",
            "messages": [],
            "next_cursor": null
        }
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join");
    match outcome {
        RpcOutcome::SubagentHistory {
            session_id,
            result: Ok(page),
        } => {
            assert_eq!(session_id, "child-1");
            assert_eq!(page.session_id, "child-1");
            assert!(page.messages.is_empty());
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}
