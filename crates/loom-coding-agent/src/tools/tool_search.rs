use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolContext, ToolGroup, ToolResult, Toolkit, parse_tool_args,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// Tool that activates deferred [`ToolGroup`]s by keyword.
pub struct ToolSearchTool {
    description: String,
    toolkit: Toolkit,
}

impl ToolSearchTool {
    pub fn new(toolkit: Toolkit) -> Self {
        let description = format!(
            "Activate on-demand tool groups by keyword. Matched groups become available on the next turn.\nAvailable groups:\n{}",
            toolkit.groups_metadata()
        );
        Self {
            description,
            toolkit,
        }
    }
}

/// Build a toolkit and, when it has groups and no existing `tool_search` tool,
/// inject the coding-agent tool search implementation.
pub fn toolkit_with_tool_search(tools: Vec<Arc<dyn Tool>>, groups: Vec<ToolGroup>) -> Toolkit {
    let toolkit = Toolkit::new(tools, groups);
    if toolkit.groups().is_empty()
        || toolkit
            .all_tools()
            .iter()
            .any(|tool| tool.name() == "tool_search")
    {
        return toolkit;
    }
    let search = Arc::new(ToolSearchTool::new(toolkit.clone()));
    toolkit.with_tool(search)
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
        let outcome = self.toolkit.search_and_activate(&args.query);
        if outcome.matched_groups.is_empty() {
            let available: Vec<&str> = self
                .toolkit
                .groups()
                .iter()
                .map(|group| group.name.as_str())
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
