use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::LoomError;
use crate::message::ToolResult;
use crate::tool::{ExecutionMode, Tool, ToolContext, ToolDefinition, parse_tool_args};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolGroup {
    pub name: String,
    pub description: String,
    pub tools: Vec<String>,
    #[serde(default)]
    pub default_active: bool,
}

impl ToolGroup {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        tools: impl IntoIterator<Item = impl Into<String>>,
        default_active: bool,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            tools: tools.into_iter().map(Into::into).collect(),
            default_active,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchOutcome {
    pub matched_groups: Vec<String>,
    pub newly_active_tools: Vec<String>,
}

#[derive(Debug, Clone)]
struct GroupEntry {
    group: ToolGroup,
    /// (name, description) for declared tools that exist in the toolkit.
    /// Missing tool names are kept in `group.tools` but never exposed.
    tools: Vec<(String, String)>,
}

/// Shared activation state. Holds only names/groups, never tool or Toolkit
/// handles, so a built-in `ToolSearchTool` owning an `Arc<GroupRuntime>` cannot
/// form an `Arc` cycle with its `Toolkit`.
struct GroupRuntime {
    entries: Vec<GroupEntry>,
    grouped_tools: HashSet<String>,
    /// Shared with toolkits derived through [`Toolkit::with_tool`] so tool
    /// search activation stays visible across both views.
    active: Arc<Mutex<HashSet<String>>>,
}

impl GroupRuntime {
    fn tool_active_with(&self, active: &HashSet<String>, name: &str) -> bool {
        if name == "tool_search" || !self.grouped_tools.contains(name) {
            return true;
        }
        self.entries.iter().any(|entry| {
            active.contains(&entry.group.name) && entry.group.tools.iter().any(|tool| tool == name)
        })
    }

    fn search_and_activate(&self, query: &str) -> SearchOutcome {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return SearchOutcome {
                matched_groups: Vec::new(),
                newly_active_tools: Vec::new(),
            };
        }
        let matched: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry.group.name.to_lowercase().contains(&needle)
                    || entry.group.description.to_lowercase().contains(&needle)
                    || entry.tools.iter().any(|(name, description)| {
                        name.to_lowercase().contains(&needle)
                            || description.to_lowercase().contains(&needle)
                    })
            })
            .map(|(index, _)| index)
            .collect();
        let matched_groups: Vec<String> = matched
            .iter()
            .map(|&index| self.entries[index].group.name.clone())
            .collect();

        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let mut newly_active_tools = Vec::new();
        let mut seen = HashSet::new();
        for &index in &matched {
            for (name, _) in &self.entries[index].tools {
                if !seen.insert(name.clone()) {
                    continue;
                }
                if !self.tool_active_with(&active, name) {
                    newly_active_tools.push(name.clone());
                }
            }
        }
        for &index in &matched {
            active.insert(self.entries[index].group.name.clone());
        }
        SearchOutcome {
            matched_groups,
            newly_active_tools,
        }
    }
}

fn metadata_lines(groups: &[ToolGroup]) -> String {
    groups
        .iter()
        .map(|group| {
            format!(
                "- {}: {} (tools: {})",
                group.name,
                group.description,
                group.tools.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Tool registry with on-demand tool groups. Ungrouped tools are always active;
/// grouped tools are visible only while at least one of their groups is active.
#[derive(Clone)]
pub struct Toolkit {
    tools: Vec<Arc<dyn Tool>>,
    groups: Vec<ToolGroup>,
    runtime: Arc<GroupRuntime>,
}

impl Toolkit {
    pub fn new(tools: Vec<Arc<dyn Tool>>, groups: Vec<ToolGroup>) -> Self {
        let (entries, grouped_tools) = runtime_parts(&tools, &groups);
        let mut active = HashSet::new();
        for group in &groups {
            if group.default_active {
                active.insert(group.name.clone());
            }
        }
        let runtime = Arc::new(GroupRuntime {
            entries,
            grouped_tools,
            active: Arc::new(Mutex::new(active)),
        });

        let mut tools = tools;
        let has_tool_search = tools.iter().any(|t| t.name() == "tool_search");
        if !groups.is_empty() && !has_tool_search {
            let description = metadata_lines(&groups);
            tools.push(Arc::new(ToolSearchTool::new(&description, runtime.clone())));
        }
        Self {
            tools,
            groups,
            runtime,
        }
    }

    pub fn groups(&self) -> &[ToolGroup] {
        &self.groups
    }

    /// Returns a derived toolkit with an extra ungrouped tool appended. The
    /// derived runtime resolves group metadata from the combined tool list and
    /// shares activation state with this toolkit, so dynamically activated
    /// groups and any existing `tool_search` tool keep working.
    pub fn with_tool(&self, tool: Arc<dyn Tool>) -> Toolkit {
        let mut tools = self.tools.clone();
        tools.push(tool);
        let (entries, grouped_tools) = runtime_parts(&tools, &self.groups);
        let runtime = Arc::new(GroupRuntime {
            entries,
            grouped_tools,
            active: self.runtime.active.clone(),
        });
        Self {
            tools,
            groups: self.groups.clone(),
            runtime,
        }
    }

    pub fn all_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }

    pub fn active_tools(&self) -> Vec<Arc<dyn Tool>> {
        let active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.tools
            .iter()
            .filter(|tool| self.runtime.tool_active_with(&active, tool.name()))
            .cloned()
            .collect()
    }

    pub fn active_definitions(&self) -> Vec<ToolDefinition> {
        self.active_tools()
            .iter()
            .map(|tool| ToolDefinition::from(&tool.spec()))
            .collect()
    }

    pub fn is_tool_active(&self, name: &str) -> bool {
        if !self.tools.iter().any(|tool| tool.name() == name) {
            return false;
        }
        let active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.runtime.tool_active_with(&active, name)
    }

    pub fn active_groups(&self) -> Vec<String> {
        let active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.groups
            .iter()
            .filter(|group| active.contains(&group.name))
            .map(|group| group.name.clone())
            .collect()
    }

    pub fn activate_group(&self, name: &str) -> Result<bool, LoomError> {
        if !self.groups.iter().any(|group| group.name == name) {
            return Err(LoomError::config(format!("unknown tool group: {name}")));
        }
        let mut active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(active.insert(name.to_string()))
    }

    pub fn deactivate_group(&self, name: &str) -> Result<bool, LoomError> {
        if !self.groups.iter().any(|group| group.name == name) {
            return Err(LoomError::config(format!("unknown tool group: {name}")));
        }
        let mut active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(active.remove(name))
    }

    pub fn groups_metadata(&self) -> String {
        metadata_lines(&self.groups)
    }

    pub fn search_and_activate(&self, query: &str) -> SearchOutcome {
        self.runtime.search_and_activate(query)
    }
}

fn runtime_parts(
    tools: &[Arc<dyn Tool>],
    groups: &[ToolGroup],
) -> (Vec<GroupEntry>, HashSet<String>) {
    let descriptions: Vec<(String, String)> = tools
        .iter()
        .map(|t| (t.name().to_string(), t.description().to_string()))
        .collect();
    let entries: Vec<GroupEntry> = groups
        .iter()
        .map(|group| {
            let mut seen = HashSet::new();
            let group_tools = group
                .tools
                .iter()
                .filter_map(|name| {
                    if !seen.insert(name.as_str()) {
                        return None;
                    }
                    descriptions
                        .iter()
                        .find(|(tool_name, _)| tool_name == name)
                        .map(|(_, description)| (name.clone(), description.clone()))
                })
                .collect();
            GroupEntry {
                group: group.clone(),
                tools: group_tools,
            }
        })
        .collect();
    let grouped_tools: HashSet<String> = groups
        .iter()
        .flat_map(|group| group.tools.iter().cloned())
        .collect();
    (entries, grouped_tools)
}

pub struct ToolSearchTool {
    description: String,
    runtime: Arc<GroupRuntime>,
}

impl ToolSearchTool {
    fn new(groups_metadata: &str, runtime: Arc<GroupRuntime>) -> Self {
        let description = format!(
            "Activate on-demand tool groups by keyword. Matched groups become available on the next turn.\nAvailable groups:\n{groups_metadata}"
        );
        Self {
            description,
            runtime,
        }
    }
}

#[derive(Deserialize)]
struct ToolSearchArgs {
    query: String,
}

#[async_trait]
impl Tool for ToolSearchTool {
    fn name(&self) -> &str {
        "tool_search"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords naming a tool group or capability to activate"
                }
            },
            "required": ["query"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        // Activation mutates shared toolkit state, so serialize any batch
        // that contains a search.
        ExecutionMode::Sequential
    }

    fn is_read_only(&self) -> bool {
        // Activation only changes what is visible to the model, not workspace
        // or external state, so it should not require approval.
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args: ToolSearchArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let outcome = self.runtime.search_and_activate(&args.query);
        if outcome.matched_groups.is_empty() {
            let available: Vec<&str> = self
                .runtime
                .entries
                .iter()
                .map(|entry| entry.group.name.as_str())
                .collect();
            let available = if available.is_empty() {
                "(none)".to_string()
            } else {
                available.join(", ")
            };
            return ToolResult::text(format!(
                "no tool groups matched; available groups: {available}"
            ));
        }
        let newly = if outcome.newly_active_tools.is_empty() {
            "none".to_string()
        } else {
            outcome.newly_active_tools.join(", ")
        };
        ToolResult::text(format!(
            "matched groups: {}\nnewly activated tools: {newly}",
            outcome.matched_groups.join(", ")
        ))
    }
}
