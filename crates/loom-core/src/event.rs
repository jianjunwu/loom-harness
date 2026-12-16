use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::error::LoomError;
use crate::message::{Message, ToolResult};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageDelta {
    TextDelta {
        delta: String,
    },
    ThinkingDelta {
        delta: String,
    },
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: usize,
        delta: String,
    },
    BlockEnd {
        index: usize,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    TextDelta {
        delta: String,
    },
    ThinkingDelta {
        delta: String,
    },
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: usize,
        delta: String,
    },
    BlockEnd {
        index: usize,
    },
    Message(Message),
    Error(LoomError),
}

impl ModelEvent {
    pub fn to_delta(&self) -> Option<MessageDelta> {
        match self {
            ModelEvent::TextDelta { delta } => Some(MessageDelta::TextDelta {
                delta: delta.clone(),
            }),
            ModelEvent::ThinkingDelta { delta } => Some(MessageDelta::ThinkingDelta {
                delta: delta.clone(),
            }),
            ModelEvent::ToolCallStart { index, id, name } => Some(MessageDelta::ToolCallStart {
                index: *index,
                id: id.clone(),
                name: name.clone(),
            }),
            ModelEvent::ToolCallArgsDelta { index, delta } => {
                Some(MessageDelta::ToolCallArgsDelta {
                    index: *index,
                    delta: delta.clone(),
                })
            }
            ModelEvent::BlockEnd { index } => Some(MessageDelta::BlockEnd { index: *index }),
            ModelEvent::Message(_) | ModelEvent::Error(_) => None,
        }
    }
}

fn value_to_object<T: Serialize>(tag: &str, value: &T) -> Result<Map<String, Value>, String> {
    let mut map = match serde_json::to_value(value).map_err(|e| e.to_string())? {
        Value::Object(map) => map,
        other => return Err(format!("expected object for {tag}, got {other}")),
    };
    map.insert("type".to_string(), Value::String(tag.to_string()));
    Ok(map)
}

impl Serialize for ModelEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let map = match self {
            ModelEvent::TextDelta { delta } => {
                let mut m = Map::new();
                m.insert("type".into(), "text_delta".into());
                m.insert("delta".into(), delta.clone().into());
                m
            }
            ModelEvent::ThinkingDelta { delta } => {
                let mut m = Map::new();
                m.insert("type".into(), "thinking_delta".into());
                m.insert("delta".into(), delta.clone().into());
                m
            }
            ModelEvent::ToolCallStart { index, id, name } => {
                let mut m = Map::new();
                m.insert("type".into(), "tool_call_start".into());
                m.insert("index".into(), (*index).into());
                m.insert("id".into(), id.clone().into());
                m.insert("name".into(), name.clone().into());
                m
            }
            ModelEvent::ToolCallArgsDelta { index, delta } => {
                let mut m = Map::new();
                m.insert("type".into(), "tool_call_args_delta".into());
                m.insert("index".into(), (*index).into());
                m.insert("delta".into(), delta.clone().into());
                m
            }
            ModelEvent::BlockEnd { index } => {
                let mut m = Map::new();
                m.insert("type".into(), "block_end".into());
                m.insert("index".into(), (*index).into());
                m
            }
            ModelEvent::Message(message) => {
                value_to_object("message", message).map_err(serde::ser::Error::custom)?
            }
            ModelEvent::Error(error) => {
                let mut m = Map::new();
                m.insert("type".into(), "error".into());
                m.insert(
                    "error".into(),
                    serde_json::to_value(error).map_err(serde::ser::Error::custom)?,
                );
                m
            }
        };
        map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ModelEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Value::Object(mut map) = value else {
            return Err(serde::de::Error::custom("expected object for ModelEvent"));
        };
        let tag = match map.remove("type") {
            Some(Value::String(tag)) => tag,
            _ => return Err(serde::de::Error::missing_field("type")),
        };
        fn take_field<T: DeserializeOwned, E: serde::de::Error>(
            map: &mut Map<String, Value>,
            key: &str,
        ) -> Result<T, E> {
            let value = map
                .remove(key)
                .ok_or_else(|| E::custom(format!("missing field `{key}`")))?;
            serde_json::from_value(value).map_err(E::custom)
        }
        match tag.as_str() {
            "text_delta" => Ok(ModelEvent::TextDelta {
                delta: take_field(&mut map, "delta")?,
            }),
            "thinking_delta" => Ok(ModelEvent::ThinkingDelta {
                delta: take_field(&mut map, "delta")?,
            }),
            "tool_call_start" => Ok(ModelEvent::ToolCallStart {
                index: take_field(&mut map, "index")?,
                id: take_field(&mut map, "id")?,
                name: take_field(&mut map, "name")?,
            }),
            "tool_call_args_delta" => Ok(ModelEvent::ToolCallArgsDelta {
                index: take_field(&mut map, "index")?,
                delta: take_field(&mut map, "delta")?,
            }),
            "block_end" => Ok(ModelEvent::BlockEnd {
                index: take_field(&mut map, "index")?,
            }),
            "message" => {
                let message: Message =
                    serde_json::from_value(Value::Object(map)).map_err(serde::de::Error::custom)?;
                Ok(ModelEvent::Message(message))
            }
            "error" => Ok(ModelEvent::Error(take_field(&mut map, "error")?)),
            other => Err(serde::de::Error::custom(format!(
                "unknown ModelEvent type: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentEndReason {
    Completed,
    Cancelled,
    Error,
    MaxTurns,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    AgentStart,
    TurnStart {
        turn: usize,
    },
    MessageStart {
        message: Message,
    },
    MessageUpdate {
        delta: MessageDelta,
    },
    MessageEnd {
        message: Message,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        arguments: Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        update: Value,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: ToolResult,
        is_error: bool,
    },
    TurnEnd {
        turn: usize,
    },
    AgentEnd {
        reason: AgentEndReason,
    },
    Error {
        error: LoomError,
    },
    Custom(Value),
}

impl Serialize for AgentEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = Map::new();
        match self {
            AgentEvent::AgentStart => {
                map.insert("type".into(), "agent_start".into());
            }
            AgentEvent::TurnStart { turn } => {
                map.insert("type".into(), "turn_start".into());
                map.insert("turn".into(), (*turn).into());
            }
            AgentEvent::MessageStart { message } => {
                map.insert("type".into(), "message_start".into());
                map.insert(
                    "message".into(),
                    serde_json::to_value(message).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::MessageUpdate { delta } => {
                map.insert("type".into(), "message_update".into());
                map.insert(
                    "delta".into(),
                    serde_json::to_value(delta).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::MessageEnd { message } => {
                map.insert("type".into(), "message_end".into());
                map.insert(
                    "message".into(),
                    serde_json::to_value(message).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                arguments,
            } => {
                map.insert("type".into(), "tool_execution_start".into());
                map.insert("tool_call_id".into(), tool_call_id.clone().into());
                map.insert("tool_name".into(), tool_name.clone().into());
                map.insert("arguments".into(), arguments.clone());
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                update,
            } => {
                map.insert("type".into(), "tool_execution_update".into());
                map.insert("tool_call_id".into(), tool_call_id.clone().into());
                map.insert("tool_name".into(), tool_name.clone().into());
                map.insert("update".into(), update.clone());
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => {
                map.insert("type".into(), "tool_execution_end".into());
                map.insert("tool_call_id".into(), tool_call_id.clone().into());
                map.insert("tool_name".into(), tool_name.clone().into());
                map.insert(
                    "result".into(),
                    serde_json::to_value(result).map_err(serde::ser::Error::custom)?,
                );
                map.insert("is_error".into(), (*is_error).into());
            }
            AgentEvent::TurnEnd { turn } => {
                map.insert("type".into(), "turn_end".into());
                map.insert("turn".into(), (*turn).into());
            }
            AgentEvent::AgentEnd { reason } => {
                map.insert("type".into(), "agent_end".into());
                map.insert(
                    "reason".into(),
                    serde_json::to_value(reason).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::Error { error } => {
                map.insert("type".into(), "error".into());
                map.insert(
                    "error".into(),
                    serde_json::to_value(error).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::Custom(value) => {
                map.insert("type".into(), "custom".into());
                match value {
                    Value::Object(inner) => {
                        for (k, v) in inner {
                            if k != "type" {
                                map.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    other => {
                        map.insert("value".into(), other.clone());
                    }
                }
            }
        }
        map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AgentEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Value::Object(mut map) = value else {
            return Err(serde::de::Error::custom("expected object for AgentEvent"));
        };
        let tag = match map.remove("type") {
            Some(Value::String(tag)) => tag,
            _ => return Err(serde::de::Error::missing_field("type")),
        };
        fn take_field<T: DeserializeOwned, E: serde::de::Error>(
            map: &mut Map<String, Value>,
            key: &str,
        ) -> Result<T, E> {
            let value = map
                .remove(key)
                .ok_or_else(|| E::custom(format!("missing field `{key}`")))?;
            serde_json::from_value(value).map_err(E::custom)
        }
        match tag.as_str() {
            "agent_start" => Ok(AgentEvent::AgentStart),
            "turn_start" => Ok(AgentEvent::TurnStart {
                turn: take_field(&mut map, "turn")?,
            }),
            "message_start" => Ok(AgentEvent::MessageStart {
                message: take_field(&mut map, "message")?,
            }),
            "message_update" => Ok(AgentEvent::MessageUpdate {
                delta: take_field(&mut map, "delta")?,
            }),
            "message_end" => Ok(AgentEvent::MessageEnd {
                message: take_field(&mut map, "message")?,
            }),
            "tool_execution_start" => Ok(AgentEvent::ToolExecutionStart {
                tool_call_id: take_field(&mut map, "tool_call_id")?,
                tool_name: take_field(&mut map, "tool_name")?,
                arguments: take_field(&mut map, "arguments")?,
            }),
            "tool_execution_update" => Ok(AgentEvent::ToolExecutionUpdate {
                tool_call_id: take_field(&mut map, "tool_call_id")?,
                tool_name: take_field(&mut map, "tool_name")?,
                update: take_field(&mut map, "update")?,
            }),
            "tool_execution_end" => Ok(AgentEvent::ToolExecutionEnd {
                tool_call_id: take_field(&mut map, "tool_call_id")?,
                tool_name: take_field(&mut map, "tool_name")?,
                result: take_field(&mut map, "result")?,
                is_error: take_field(&mut map, "is_error")?,
            }),
            "turn_end" => Ok(AgentEvent::TurnEnd {
                turn: take_field(&mut map, "turn")?,
            }),
            "agent_end" => Ok(AgentEvent::AgentEnd {
                reason: take_field(&mut map, "reason")?,
            }),
            "error" => Ok(AgentEvent::Error {
                error: take_field(&mut map, "error")?,
            }),
            "custom" => Ok(AgentEvent::Custom(Value::Object(map))),
            other => Err(serde::de::Error::custom(format!(
                "unknown AgentEvent type: {other}"
            ))),
        }
    }
}
