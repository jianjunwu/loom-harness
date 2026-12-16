use async_trait::async_trait;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::permission::PlanModeState;

pub struct EnterPlanModeTool {
    plan: PlanModeState,
}

impl EnterPlanModeTool {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait]
impl Tool for EnterPlanModeTool {
    fn name(&self) -> &str {
        "enter_plan_mode"
    }

    fn description(&self) -> &str {
        "Enter read-only planning mode: inspect the workspace, write a plan under .loom/plans/, then call exit_plan_mode for user approval."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.plan.set_active(true);
        ToolResult::text(format!(
            "plan mode enabled; write your plan to {} then call exit_plan_mode",
            self.plan.plan_path().display()
        ))
    }
}

#[derive(Debug, Deserialize)]
struct ExitPlanModeArgs {
    plan: String,
}

pub struct ExitPlanModeTool {
    plan: PlanModeState,
}

impl ExitPlanModeTool {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait]
impl Tool for ExitPlanModeTool {
    fn name(&self) -> &str {
        "exit_plan_mode"
    }

    fn description(&self) -> &str {
        "Submit the final plan for user approval: writes the plan to the plan file and leaves plan mode once approved."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "plan": {
                    "type": "string",
                    "description": "Final plan markdown"
                }
            },
            "required": ["plan"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<ExitPlanModeArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if let Err(err) = std::fs::create_dir_all(self.plan.plan_dir()) {
            return ToolResult::error(format!(
                "failed to create plan directory {}: {err}",
                self.plan.plan_dir().display()
            ));
        }
        if let Err(err) = std::fs::write(self.plan.plan_path(), args.plan.as_bytes()) {
            return ToolResult::error(format!(
                "failed to write plan {}: {err}",
                self.plan.plan_path().display()
            ));
        }
        self.plan.set_active(false);
        ToolResult::text(format!(
            "plan saved to {}; plan mode disabled",
            self.plan.plan_path().display()
        ))
    }
}
