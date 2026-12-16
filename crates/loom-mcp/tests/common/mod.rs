#![allow(dead_code)]

use std::sync::Mutex;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_mcp::Transport;
use serde_json::Value;

type Responder = Box<dyn Fn(&str, &Value) -> Result<Value, LoomError> + Send + Sync>;

/// In-memory transport that records every request/notification and delegates
/// responses to a closure keyed by method.
pub struct MockTransport {
    requests: Mutex<Vec<(String, Value)>>,
    notifications: Mutex<Vec<(String, Option<Value>)>>,
    responder: Responder,
}

impl MockTransport {
    pub fn new(
        responder: impl Fn(&str, &Value) -> Result<Value, LoomError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            notifications: Mutex::new(Vec::new()),
            responder: Box::new(responder),
        }
    }

    pub fn requests(&self) -> Vec<(String, Value)> {
        self.requests.lock().unwrap().clone()
    }

    pub fn notifications(&self) -> Vec<(String, Option<Value>)> {
        self.notifications.lock().unwrap().clone()
    }
}

#[async_trait]
impl Transport for MockTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError> {
        self.requests
            .lock()
            .unwrap()
            .push((method.to_string(), params.clone()));
        (self.responder)(method, &params)
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError> {
        self.notifications
            .lock()
            .unwrap()
            .push((method.to_string(), params));
        Ok(())
    }
}

pub fn initialize_result(name: &str, version: &str) -> Value {
    serde_json::json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {"tools": {}},
        "serverInfo": {"name": name, "version": version},
    })
}
