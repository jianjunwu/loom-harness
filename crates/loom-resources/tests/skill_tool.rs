use std::path::PathBuf;
use std::sync::Arc;

use futures::executor::block_on;
use loom_core::cancellation::CancellationToken;
use loom_core::message::{ContentBlock, ToolResult};
use loom_core::tool::{Tool, ToolContext};
use loom_resources::{ResourceSet, ResourceSource, Skill, SkillTool};
use serde_json::{Value, json};

fn sample_set() -> Arc<ResourceSet> {
    Arc::new(ResourceSet {
        skills: vec![
            Skill {
                name: "alpha".to_string(),
                description: "Alpha does things".to_string(),
                body: "Alpha body\nline two".to_string(),
                source: ResourceSource::User,
                path: PathBuf::from("/nonexistent/alpha/SKILL.md"),
            },
            Skill {
                name: "beta".to_string(),
                description: "Beta does things".to_string(),
                body: "Beta body".to_string(),
                source: ResourceSource::Project,
                path: PathBuf::from("/nonexistent/beta/SKILL.md"),
            },
        ],
        templates: Vec::new(),
        errors: Vec::new(),
    })
}

fn ctx() -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: "skill".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
    }
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn skill_tool_exposes_name_description_and_schema() {
    let tool = SkillTool::new(sample_set());
    assert_eq!(tool.name(), "skill");
    let description = tool.description();
    assert!(
        description.contains("full body"),
        "unexpected description: {description}"
    );
    assert!(description.contains("- alpha: Alpha does things"));
    assert!(description.contains("- beta: Beta does things"));
    assert!(description.find("alpha").unwrap() < description.find("beta").unwrap());

    let expected_schema = json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": "Skill name"
            }
        },
        "required": ["name"]
    });
    assert_eq!(tool.parameters(), expected_schema);
    assert_eq!(tool.parameters(), expected_schema);

    let empty = SkillTool::new(Arc::new(ResourceSet::default()));
    assert!(empty.description().contains("No skills are available"));
}

#[test]
fn execute_returns_skill_body_from_in_memory_set() {
    let tool = SkillTool::new(sample_set());
    let result = block_on(tool.execute(json!({"name": "alpha"}), ctx()));
    assert!(!result.is_error);
    assert_eq!(text(&result), "Alpha body\nline two");

    let result = block_on(tool.execute(json!({"name": "beta"}), ctx()));
    assert!(!result.is_error);
    assert_eq!(text(&result), "Beta body");
}

#[test]
fn execute_unknown_skill_is_an_error() {
    let tool = SkillTool::new(sample_set());
    let result = block_on(tool.execute(json!({"name": "missing"}), ctx()));
    assert!(result.is_error);
    assert_eq!(text(&result), "unknown skill: missing");
}

#[test]
fn execute_invalid_args_is_an_error() {
    let tool = SkillTool::new(sample_set());
    for args in [json!({}), json!({"skill": "alpha"}), json!({"name": 5})] {
        let args: Value = args;
        let result = block_on(tool.execute(args, ctx()));
        assert!(result.is_error, "expected error for args");
        assert!(
            text(&result).starts_with("invalid arguments:"),
            "unexpected message: {}",
            text(&result)
        );
    }
}
