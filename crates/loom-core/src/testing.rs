use std::collections::VecDeque;
use std::sync::Mutex;

use crate::error::LoomError;
use crate::event::ModelEvent;
use crate::provider::{ModelProvider, ModelRequest, ModelStream};

pub struct ScriptedProvider {
    name: String,
    responses: Mutex<VecDeque<Vec<ModelEvent>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedProvider {
    pub fn new(responses: Vec<Vec<ModelEvent>>) -> Self {
        Self::named("scripted", responses)
    }

    pub fn named(name: impl Into<String>, responses: Vec<Vec<ModelEvent>>) -> Self {
        Self {
            name: name.into(),
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn remaining_responses(&self) -> usize {
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl ModelProvider for ScriptedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request);
        let events = self
            .responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or_else(|| {
                vec![ModelEvent::Error(LoomError::provider(
                    "no scripted response",
                ))]
            });
        Box::pin(futures::stream::iter(events))
    }
}
