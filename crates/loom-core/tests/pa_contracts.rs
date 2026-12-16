use async_trait::async_trait;
use futures::executor::block_on;
use serde_json::{Value, json};
use std::sync::Mutex;

use loom_core::{
    AgentMailbox, AgentMessage, ChildSessionHandle, ChildSessionLauncher, ChildSessionMode,
    ChildSessionSpec, LoomError, MemoryBackend, MemoryEvent, MemoryItem, MemoryQuery,
    ParentChildRecord, PromptSection, ScheduledTrigger, Scheduler, SubAgentEvent, TriggerEvent,
    TriggerKind, Workspace, WorkspaceInfo, render_memory_section,
};

fn assert_roundtrip<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_value(value).unwrap();
    let back: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(&back, value, "roundtrip failed for {json}");
}

struct DummyWorkspace {
    info: WorkspaceInfo,
}

impl Workspace for DummyWorkspace {
    fn info(&self) -> &WorkspaceInfo {
        &self.info
    }
}

struct DummyMemory {
    seen: Mutex<Vec<MemoryEvent>>,
}

#[async_trait]
impl MemoryBackend for DummyMemory {
    async fn observe(&self, event: MemoryEvent) -> Result<(), LoomError> {
        self.seen.lock().unwrap().push(event);
        Ok(())
    }

    async fn recall(&self, query: MemoryQuery) -> Result<Vec<MemoryItem>, LoomError> {
        Ok(vec![MemoryItem::new(query.query)])
    }
}

struct DummyScheduler;

#[async_trait]
impl Scheduler for DummyScheduler {
    async fn register(&self, _trigger: ScheduledTrigger) -> Result<String, LoomError> {
        Ok("t1".into())
    }

    async fn cancel(&self, _trigger_id: &str) -> Result<(), LoomError> {
        Ok(())
    }

    async fn next(&self) -> Option<TriggerEvent> {
        None
    }
}

struct DummyLauncher;

#[async_trait]
impl ChildSessionLauncher for DummyLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        Ok(ChildSessionHandle {
            child_session_id: "child-1".into(),
            mode: spec.mode,
        })
    }
}

struct DummyMailbox {
    queued: Mutex<Vec<AgentMessage>>,
}

#[async_trait]
impl AgentMailbox for DummyMailbox {
    async fn send(&self, message: AgentMessage) -> Result<(), LoomError> {
        self.queued.lock().unwrap().push(message);
        Ok(())
    }

    async fn receive(&self, recipient: &str) -> Result<Option<AgentMessage>, LoomError> {
        let mut queue = self.queued.lock().unwrap();
        let pos = queue.iter().position(|m| m.to == recipient);
        Ok(pos.map(|i| queue.remove(i)))
    }
}

#[test]
fn workspace_info_roundtrip_and_defaults() {
    let info = WorkspaceInfo {
        id: "ws-1".into(),
        name: "Personal".into(),
        description: None,
    };
    assert_roundtrip(&info);
    assert_eq!(
        serde_json::to_value(&info).unwrap(),
        json!({"id": "ws-1", "name": "Personal"})
    );

    let described = WorkspaceInfo {
        description: Some("notes".into()),
        ..info.clone()
    };
    assert_roundtrip(&described);
    assert_eq!(
        serde_json::to_value(&described).unwrap()["description"],
        "notes"
    );

    let workspace: Box<dyn Workspace> = Box::new(DummyWorkspace { info: info.clone() });
    assert_eq!(workspace.info(), &info);
    assert!(workspace.prompt_sections().is_empty());
    assert_eq!(workspace.memory_namespace(), "ws-1");
    assert!(!workspace.is_trusted());
}

#[test]
fn memory_types_roundtrip_and_constructors() {
    let item = MemoryItem::new("likes tea");
    assert!(item.id.is_none());
    assert!(item.tags.is_empty());
    assert!(item.metadata.is_null());
    assert_roundtrip(&item);
    assert_eq!(
        serde_json::to_value(&item).unwrap(),
        json!({"text": "likes tea"})
    );

    let rich = item
        .clone()
        .with_id("m1")
        .with_tags(vec!["pref".into()])
        .with_metadata(json!({"source": "chat"}));
    assert_roundtrip(&rich);
    let v = serde_json::to_value(&rich).unwrap();
    assert_eq!(v["id"], "m1");
    assert_eq!(v["tags"], json!(["pref"]));
    assert_eq!(v["metadata"], json!({"source": "chat"}));

    let query = MemoryQuery::new("tea");
    assert_eq!(query.limit, None);
    assert_roundtrip(&query);
    assert_eq!(
        serde_json::to_value(&query).unwrap(),
        json!({"query": "tea"})
    );
    let limited = query.clone().with_limit(5);
    assert_eq!(limited.limit, Some(5));
    assert_roundtrip(&limited);

    let event = MemoryEvent::new("chat", "user said hi");
    assert_roundtrip(&event);
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        json!({"kind": "chat", "text": "user said hi"})
    );
    let event = event.with_metadata(json!({"session": "s1"}));
    assert_roundtrip(&event);
    assert_eq!(
        serde_json::to_value(&event).unwrap()["metadata"],
        json!({"session": "s1"})
    );
}

#[test]
fn render_memory_section_empty_and_non_empty() {
    assert_eq!(render_memory_section(&[]), None);

    let items = vec![MemoryItem::new("first"), MemoryItem::new("second")];
    let section = render_memory_section(&items).unwrap();
    assert_eq!(
        section,
        PromptSection::new("memory", "Memory", "- first\n- second")
    );
    assert_eq!(section.id, "memory");
    assert_eq!(section.title, "Memory");
    assert_eq!(section.body, "- first\n- second");
}

#[test]
fn memory_backend_object_safe_and_default_proactive() {
    let backend: Box<dyn MemoryBackend> = Box::new(DummyMemory {
        seen: Mutex::new(Vec::new()),
    });
    block_on(async {
        backend
            .observe(MemoryEvent::new("note", "hello"))
            .await
            .unwrap();
        let items = backend.recall(MemoryQuery::new("q")).await.unwrap();
        assert_eq!(items, vec![MemoryItem::new("q")]);
        assert!(backend.proactive("ctx").await.unwrap().is_empty());
    });
}

#[test]
fn trigger_types_roundtrip_and_tags() {
    let interval = TriggerKind::Interval { seconds: 60 };
    assert_roundtrip(&interval);
    assert_eq!(
        serde_json::to_value(&interval).unwrap(),
        json!({"type": "interval", "seconds": 60})
    );

    let one_shot = TriggerKind::OneShot { after_seconds: 5 };
    assert_roundtrip(&one_shot);
    assert_eq!(
        serde_json::to_value(&one_shot).unwrap(),
        json!({"type": "one_shot", "after_seconds": 5})
    );

    let trigger = ScheduledTrigger::new("daily", interval.clone());
    assert!(trigger.payload.is_null());
    assert_roundtrip(&trigger);
    assert_eq!(
        serde_json::to_value(&trigger).unwrap(),
        json!({"name": "daily", "kind": {"type": "interval", "seconds": 60}})
    );

    let with_payload = trigger.clone().with_payload(json!({"k": "v"}));
    assert_roundtrip(&with_payload);
    assert_eq!(
        serde_json::to_value(&with_payload).unwrap()["payload"],
        json!({"k": "v"})
    );

    let event = TriggerEvent {
        trigger_id: "t1".into(),
        name: "daily".into(),
        payload: Value::Null,
    };
    assert_roundtrip(&event);
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        json!({"trigger_id": "t1", "name": "daily"})
    );
    let event = TriggerEvent {
        payload: json!([1]),
        ..event
    };
    assert_roundtrip(&event);
}

#[test]
fn scheduler_object_safe() {
    let scheduler: Box<dyn Scheduler> = Box::new(DummyScheduler);
    block_on(async {
        let id = scheduler
            .register(ScheduledTrigger::new(
                "tick",
                TriggerKind::OneShot { after_seconds: 1 },
            ))
            .await
            .unwrap();
        assert_eq!(id, "t1");
        scheduler.cancel("unknown").await.unwrap();
        assert!(scheduler.next().await.is_none());
    });
}

#[test]
fn child_session_types_roundtrip_and_builders() {
    let mode = ChildSessionMode::Fresh;
    assert_roundtrip(&mode);
    assert_eq!(serde_json::to_value(mode).unwrap(), json!("fresh"));
    let fork = ChildSessionMode::Fork;
    assert_roundtrip(&fork);
    assert_eq!(serde_json::to_value(fork).unwrap(), json!("fork"));

    let spec = ChildSessionSpec::new("parent-1", fork);
    assert!(spec.parent_entry_id.is_none());
    assert!(spec.name.is_none());
    assert_roundtrip(&spec);
    assert_eq!(
        serde_json::to_value(&spec).unwrap(),
        json!({"parent_session_id": "parent-1", "mode": "fork"})
    );

    let spec = spec.with_parent_entry("e7").with_name("helper");
    assert_roundtrip(&spec);
    let v = serde_json::to_value(&spec).unwrap();
    assert_eq!(v["parent_entry_id"], "e7");
    assert_eq!(v["name"], "helper");

    let handle = ChildSessionHandle {
        child_session_id: "child-1".into(),
        mode,
    };
    assert_roundtrip(&handle);

    let record = ParentChildRecord::from_spec(&spec, "child-1");
    assert_eq!(record.parent_session_id, "parent-1");
    assert_eq!(record.child_session_id, "child-1");
    assert_eq!(record.parent_entry_id.as_deref(), Some("e7"));
    assert_eq!(record.mode, ChildSessionMode::Fork);
    assert_eq!(record.name.as_deref(), Some("helper"));
    assert_roundtrip(&record);

    let minimal = ParentChildRecord::from_spec(&ChildSessionSpec::new("p", mode), "c");
    assert_roundtrip(&minimal);
    assert_eq!(
        serde_json::to_value(&minimal).unwrap(),
        json!({"parent_session_id": "p", "child_session_id": "c", "mode": "fresh"})
    );
}

#[test]
fn agent_message_roundtrip_and_optional_fields() {
    let msg = AgentMessage::new("parent", "child", json!({"task": "x"}));
    assert!(msg.kind.is_none());
    assert_roundtrip(&msg);
    assert_eq!(
        serde_json::to_value(&msg).unwrap(),
        json!({"from": "parent", "to": "child", "content": {"task": "x"}})
    );

    let typed = msg.clone().with_kind("status");
    assert_roundtrip(&typed);
    assert_eq!(serde_json::to_value(&typed).unwrap()["kind"], "status");

    let null_content = AgentMessage::new("a", "b", Value::Null);
    assert_roundtrip(&null_content);
    assert_eq!(
        serde_json::to_value(&null_content).unwrap(),
        json!({"from": "a", "to": "b", "content": null})
    );
}

#[test]
fn subagent_event_roundtrip_and_tags() {
    let started = SubAgentEvent::started("c1", ChildSessionMode::Fresh);
    assert_roundtrip(&started);
    assert_eq!(
        serde_json::to_value(&started).unwrap(),
        json!({"type": "started", "child_session_id": "c1", "mode": "fresh"})
    );

    let message = SubAgentEvent::message("p", "c1", json!({"text": "hi"}));
    assert_roundtrip(&message);
    assert_eq!(
        serde_json::to_value(&message).unwrap(),
        json!({"type": "message", "from": "p", "to": "c1", "content": {"text": "hi"}})
    );

    let completed = SubAgentEvent::completed("c1", None);
    assert_roundtrip(&completed);
    assert_eq!(
        serde_json::to_value(&completed).unwrap(),
        json!({"type": "completed", "child_session_id": "c1"})
    );

    let completed_summary = SubAgentEvent::completed("c1", Some("done".into()));
    assert_roundtrip(&completed_summary);
    assert_eq!(
        serde_json::to_value(&completed_summary).unwrap(),
        json!({"type": "completed", "child_session_id": "c1", "summary": "done"})
    );

    let failed = SubAgentEvent::failed("c1", "boom");
    assert_roundtrip(&failed);
    assert_eq!(
        serde_json::to_value(&failed).unwrap(),
        json!({"type": "failed", "child_session_id": "c1", "error": "boom"})
    );
}

#[test]
fn subagent_traits_object_safe() {
    let launcher: Box<dyn ChildSessionLauncher> = Box::new(DummyLauncher);
    let mailbox: Box<dyn AgentMailbox> = Box::new(DummyMailbox {
        queued: Mutex::new(Vec::new()),
    });
    block_on(async {
        let spec = ChildSessionSpec::new("p", ChildSessionMode::Fork).with_name("n");
        let handle = launcher.spawn_child(spec).await.unwrap();
        assert_eq!(handle.mode, ChildSessionMode::Fork);

        mailbox
            .send(AgentMessage::new("p", "c", json!("hi")))
            .await
            .unwrap();
        let received = mailbox.receive("c").await.unwrap().unwrap();
        assert_eq!(received.from, "p");
        assert!(mailbox.receive("c").await.unwrap().is_none());
    });
}
