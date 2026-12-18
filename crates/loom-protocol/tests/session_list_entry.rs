use loom_protocol::results::{SessionListEntry, SessionListResult};
use serde_json::json;

#[test]
fn session_list_entry_parent_session_id_roundtrips_and_omits_none() {
    let child: SessionListEntry = serde_json::from_value(json!({
        "session_id": "child",
        "name": "do X",
        "parent_session_id": "parent",
        "entry_count": 2,
        "message_count": 1
    }))
    .unwrap();
    assert_eq!(child.parent_session_id.as_deref(), Some("parent"));
    let value = serde_json::to_value(SessionListResult {
        sessions: vec![child],
    })
    .unwrap();
    assert_eq!(value["sessions"][0]["parent_session_id"], "parent");

    let ordinary: SessionListEntry = serde_json::from_value(json!({
        "session_id": "ordinary",
        "entry_count": 0,
        "message_count": 0
    }))
    .unwrap();
    assert_eq!(ordinary.parent_session_id, None);
    let value = serde_json::to_value(&ordinary).unwrap();
    assert!(value.get("parent_session_id").is_none());
}
