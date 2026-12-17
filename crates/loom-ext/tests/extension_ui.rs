use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_ext::*;
use serde_json::{Value, json};

mod support;
use support::*;

#[derive(Default)]
struct BrokerLog {
    shows: Vec<ExtensionUiRequest>,
    updates: Vec<(ExtensionUiHandle, UiDocument)>,
    closes: Vec<(ExtensionUiHandle, Option<String>)>,
    waits: Vec<ExtensionUiHandle>,
}

struct MockUiBroker {
    log: Mutex<BrokerLog>,
    response: ExtensionUiResponse,
    fail_wait: bool,
}

impl MockUiBroker {
    fn new(response: ExtensionUiResponse) -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(BrokerLog::default()),
            response,
            fail_wait: false,
        })
    }

    fn failing_wait() -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(BrokerLog::default()),
            response: response(ExtensionUiAction::Submitted, json!({})),
            fail_wait: true,
        })
    }
}

#[async_trait]
impl ExtensionUiBroker for MockUiBroker {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        let mut log = self.log.lock().unwrap();
        let id = format!("req-{}", log.shows.len() + 1);
        let handle = ExtensionUiHandle {
            request_id: id,
            extension: request.extension.clone(),
            generation: request.generation,
        };
        log.shows.push(request);
        Ok(handle)
    }

    async fn update(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .updates
            .push((handle.clone(), document));
        Ok(())
    }

    async fn close(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .closes
            .push((handle.clone(), reason));
        Ok(())
    }

    async fn wait(&self, handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        self.log.lock().unwrap().waits.push(handle.clone());
        if self.fail_wait {
            return Err(LoomError::new(ErrorKind::Internal, "broker wait failed"));
        }
        Ok(self.response.clone())
    }
}

fn document(title: &str) -> UiDocument {
    UiDocument {
        title: Some(title.to_string()),
        body: vec![UiNode::Text {
            text: "hello".to_string(),
            link: None,
        }],
    }
}

fn response(action: ExtensionUiAction, values: Value) -> ExtensionUiResponse {
    ExtensionUiResponse {
        action,
        values: serde_json::from_value::<BTreeMap<String, Value>>(values).unwrap(),
    }
}

fn ui_context(
    generation: Generation,
    clock: Arc<GenerationClock>,
    requires: &[&str],
    broker: Option<Arc<dyn ExtensionUiBroker>>,
) -> ExtensionContext {
    let manifest = manifest_with_requires("ext", requires);
    let grant = CapabilityGrant::from_manifest(&manifest, &HostCapabilities::standard()).unwrap();
    let context = ExtensionContext::new(ExtensionId::new("ext"), generation, grant, clock);
    match broker {
        Some(broker) => context.with_ui_broker(broker),
        None => context,
    }
}

#[test]
fn ui_capability_is_required() {
    futures::executor::block_on(async {
        let broker = MockUiBroker::new(response(ExtensionUiAction::Submitted, json!({})));
        let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
        let context = ui_context(
            Generation::new(1),
            Arc::new(GenerationClock::new(Generation::new(1))),
            &[TOOL_REGISTER],
            Some(broker_dyn),
        );
        let error = context.show_ui(document("t")).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(error.message.contains("ui:request"), "{}", error.message);
        assert!(broker.log.lock().unwrap().shows.is_empty());
    });
}

#[test]
fn ui_without_broker_fails_closed() {
    futures::executor::block_on(async {
        let context = ui_context(
            Generation::new(1),
            Arc::new(GenerationClock::new(Generation::new(1))),
            &[UI_REQUEST],
            None,
        );
        let error = context.show_ui(document("t")).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("no UI broker"), "{}", error.message);
    });
}

#[test]
fn stale_ui_context_is_rejected() {
    futures::executor::block_on(async {
        let broker = MockUiBroker::new(response(ExtensionUiAction::Submitted, json!({})));
        let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
        let clock = Arc::new(GenerationClock::new(Generation::new(1)));
        let context = ui_context(
            Generation::new(1),
            Arc::clone(&clock),
            &[UI_REQUEST],
            Some(broker_dyn),
        );
        let handle = context.show_ui(document("t")).await.unwrap();
        let _generation2 = clock.begin_generation();
        let error = context.show_ui(document("t")).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
        for error in [
            context.update_ui(&handle, document("u")).await.unwrap_err(),
            context.close_ui(&handle, None).await.unwrap_err(),
            context.wait_ui(&handle).await.unwrap_err(),
        ] {
            assert_eq!(error.kind, ErrorKind::InvalidRequest);
            assert!(error.message.contains("stale extension generation"));
        }
        assert_eq!(broker.log.lock().unwrap().shows.len(), 1);
        assert!(broker.log.lock().unwrap().updates.is_empty());
        assert!(broker.log.lock().unwrap().closes.is_empty());
        assert!(broker.log.lock().unwrap().waits.is_empty());
    });
}

#[test]
fn ui_show_update_close_wait_roundtrip() {
    futures::executor::block_on(async {
        let expected = response(ExtensionUiAction::Submitted, json!({"target": "staging"}));
        let broker = MockUiBroker::new(expected.clone());
        let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
        let context = ui_context(
            Generation::new(3),
            Arc::new(GenerationClock::new(Generation::new(3))),
            &[UI_REQUEST],
            Some(broker_dyn),
        );

        let handle = context.show_ui(document("first")).await.unwrap();
        assert_eq!(
            handle,
            ExtensionUiHandle {
                request_id: "req-1".to_string(),
                extension: "ext".to_string(),
                generation: 3,
            }
        );
        context
            .update_ui(&handle, document("second"))
            .await
            .unwrap();
        context
            .close_ui(&handle, Some("done".to_string()))
            .await
            .unwrap();
        let reply = context.wait_ui(&handle).await.unwrap();
        assert_eq!(reply, expected);

        {
            let log = broker.log.lock().unwrap();
            assert_eq!(
                log.shows,
                vec![ExtensionUiRequest {
                    extension: "ext".to_string(),
                    generation: 3,
                    document: document("first"),
                }]
            );
            assert_eq!(log.updates.len(), 1);
            assert_eq!(log.updates[0].0, handle);
            assert_eq!(log.updates[0].1, document("second"));
            assert_eq!(log.closes, vec![(handle.clone(), Some("done".to_string()))]);
            assert_eq!(log.waits, vec![handle]);
        }

        let convenience = context.request_ui(document("third")).await.unwrap();
        assert_eq!(convenience, expected);
        assert_eq!(broker.log.lock().unwrap().shows.len(), 2);
        assert_eq!(broker.log.lock().unwrap().waits.len(), 2);
    });
}

#[test]
fn ui_foreign_handles_and_broker_errors_fail_closed() {
    futures::executor::block_on(async {
        let broker = MockUiBroker::failing_wait();
        let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
        let context = ui_context(
            Generation::new(1),
            Arc::new(GenerationClock::new(Generation::new(1))),
            &[UI_REQUEST],
            Some(broker_dyn),
        );
        let show = context.show_ui(document("t")).await.unwrap();
        let foreign_extension = ExtensionUiHandle {
            extension: "other".to_string(),
            ..show.clone()
        };
        let foreign_generation = ExtensionUiHandle {
            generation: 2,
            ..show.clone()
        };
        for foreign in [foreign_extension, foreign_generation] {
            for error in [
                context
                    .update_ui(&foreign, document("u"))
                    .await
                    .unwrap_err(),
                context.close_ui(&foreign, None).await.unwrap_err(),
                context.wait_ui(&foreign).await.unwrap_err(),
            ] {
                assert_eq!(error.kind, ErrorKind::InvalidRequest);
                assert!(
                    error.message.contains("does not belong"),
                    "{}",
                    error.message
                );
            }
        }
        let error = context.wait_ui(&show).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert_eq!(error.message, "broker wait failed");
    });
}

#[test]
fn host_propagates_ui_broker_to_extension_contexts() {
    futures::executor::block_on(async {
        let broker = MockUiBroker::new(response(ExtensionUiAction::Cancelled, json!({})));
        let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
        let host = ExtensionHost::default().with_ui_broker(broker_dyn);
        assert!(host.ui_broker().is_some());
        let mut builder = host.begin_generation();
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &[UI_REQUEST, EVENT_SUBSCRIBE]),
            )
            .unwrap();
        let context = api.context().clone();
        api.on(
            EventKind::TurnStart,
            recording_handler("handler", &Arc::new(Mutex::new(Vec::new())), false),
        )
        .unwrap();
        drop(api);
        let snapshot = builder.finish();
        let reply = context.request_ui(document("from-host")).await.unwrap();
        assert_eq!(reply.action, ExtensionUiAction::Cancelled);
        assert_eq!(broker.log.lock().unwrap().shows.len(), 1);
        snapshot
            .notify_event(&ExtensionEvent::TurnStart { turn: 1 })
            .await
            .unwrap();
    });
}

#[test]
fn ui_wire_shapes_match_protocol_fixture() {
    let document = UiDocument {
        title: Some("Deploy".to_string()),
        body: vec![UiNode::Row {
            children: vec![
                UiNode::Text {
                    text: "Pick".to_string(),
                    link: Some("https://example.com".to_string()),
                },
                UiNode::Select {
                    id: "target".to_string(),
                    label: "Target".to_string(),
                    options: vec!["staging".to_string(), "prod".to_string()],
                    default: Some("staging".to_string()),
                },
                UiNode::Confirm {
                    id: "confirm".to_string(),
                    label: "Proceed?".to_string(),
                    default: Some(false),
                },
                UiNode::Input {
                    id: "note".to_string(),
                    label: "Note".to_string(),
                    placeholder: None,
                    default: None,
                    secret: false,
                    multiline: true,
                },
                UiNode::Form {
                    fields: vec![UiNode::Input {
                        id: "password".to_string(),
                        label: "Password".to_string(),
                        placeholder: Some("secret".to_string()),
                        default: None,
                        secret: true,
                        multiline: false,
                    }],
                    submit_label: Some("Run".to_string()),
                },
                UiNode::List {
                    items: vec![UiListItem {
                        label: "prod".to_string(),
                        detail: Some("production".to_string()),
                        link: Some("https://example.com/prod".to_string()),
                    }],
                },
                UiNode::Progress {
                    label: Some("Deploying".to_string()),
                    current: 1,
                    total: Some(2),
                },
            ],
        }],
    };
    assert_eq!(
        serde_json::to_value(&document).unwrap(),
        json!({
            "title": "Deploy",
            "body": [{
                "type": "row",
                "children": [
                    {"type": "text", "text": "Pick", "link": "https://example.com"},
                    {
                        "type": "select",
                        "id": "target",
                        "label": "Target",
                        "options": ["staging", "prod"],
                        "default": "staging"
                    },
                    {"type": "confirm", "id": "confirm", "label": "Proceed?", "default": false},
                    {"type": "input", "id": "note", "label": "Note", "multiline": true},
                    {
                        "type": "form",
                        "fields": [{
                            "type": "input",
                            "id": "password",
                            "label": "Password",
                            "placeholder": "secret",
                            "secret": true
                        }],
                        "submit_label": "Run"
                    },
                    {
                        "type": "list",
                        "items": [{
                            "label": "prod",
                            "detail": "production",
                            "link": "https://example.com/prod"
                        }]
                    },
                    {"type": "progress", "label": "Deploying", "current": 1, "total": 2}
                ]
            }]
        })
    );

    let response = ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values: serde_json::from_value(json!({"target": "prod", "confirm": true})).unwrap(),
    };
    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        json!({"action": "submitted", "values": {"target": "prod", "confirm": true}})
    );
    assert_eq!(
        serde_json::to_value(ExtensionUiAction::Cancelled).unwrap(),
        json!("cancelled")
    );
    let handle = ExtensionUiHandle {
        request_id: "req".to_string(),
        extension: "ext".to_string(),
        generation: 4,
    };
    let wire = serde_json::to_value(&handle).unwrap();
    assert_eq!(
        wire,
        json!({"request_id": "req", "extension": "ext", "generation": 4})
    );
    assert_eq!(
        serde_json::from_value::<ExtensionUiHandle>(wire).unwrap(),
        handle
    );
}
