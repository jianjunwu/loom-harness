use loom_core::{LoomError, Message};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub type EntryId = String;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryKind {
    Message {
        message: Message,
    },
    ModelChange {
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    Compaction {
        summary: String,
        /// Last entry (inclusive, ancestor on the path) replaced by this summary.
        replaces_up_to: EntryId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<usize>,
    },
    Custom {
        #[serde(default)]
        data: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: EntryId,
    #[serde(rename = "parentId", default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<EntryId>,
    #[serde(flatten)]
    pub kind: EntryKind,
}

impl SessionEntry {
    pub fn new(id: impl Into<EntryId>, parent_id: Option<EntryId>, kind: EntryKind) -> Self {
        Self {
            id: id.into(),
            parent_id,
            kind,
        }
    }

    /// Compact single-line JSON representation (no trailing newline).
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("session entry is always serializable")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LeafRecord {
    pub leaf_id: EntryId,
}

impl LeafRecord {
    pub fn new(leaf_id: impl Into<EntryId>) -> Self {
        Self {
            leaf_id: leaf_id.into(),
        }
    }

    /// Compact single-line JSON representation (no trailing newline).
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("leaf record is always serializable")
    }
}

impl Serialize for LeafRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("LeafRecord", 2)?;
        state.serialize_field("type", "leaf")?;
        state.serialize_field("leafId", &self.leaf_id)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for LeafRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawLeafRecord {
            #[serde(rename = "type")]
            kind: String,
            #[serde(rename = "leafId")]
            leaf_id: EntryId,
        }

        let raw = RawLeafRecord::deserialize(deserializer)?;
        if raw.kind != "leaf" {
            return Err(serde::de::Error::custom(format!(
                "expected record type `leaf`, got `{}`",
                raw.kind
            )));
        }
        Ok(Self {
            leaf_id: raw.leaf_id,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedLine {
    Entry(SessionEntry),
    Leaf(LeafRecord),
}

fn parse_trimmed_line(line: &str) -> Result<ParsedLine, String> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| err.to_string())?;
    let type_name = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "missing or non-string `type` field".to_string())?;
    if type_name == "leaf" {
        serde_json::from_value::<LeafRecord>(value)
            .map(ParsedLine::Leaf)
            .map_err(|err| err.to_string())
    } else {
        serde_json::from_value::<SessionEntry>(value)
            .map(ParsedLine::Entry)
            .map_err(|err| err.to_string())
    }
}

/// Parse one JSONL record line.
pub fn parse_entry_line(line: &str) -> Result<ParsedLine, LoomError> {
    parse_trimmed_line(line)
        .map_err(|detail| LoomError::session(format!("invalid session record: {detail}")))
}

/// Parse one JSONL record line, tagging errors with the 1-based line number.
pub fn parse_entry_line_at(line: &str, line_number: usize) -> Result<ParsedLine, LoomError> {
    parse_trimmed_line(line).map_err(|detail| {
        LoomError::session(format!(
            "invalid session record at line {line_number}: {detail}"
        ))
    })
}
