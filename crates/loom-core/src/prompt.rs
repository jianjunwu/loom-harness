use serde::{Deserialize, Serialize};

/// One titled section of a structured system prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSection {
    pub id: String,
    pub title: String,
    pub body: String,
}

impl PromptSection {
    pub fn new(id: impl Into<String>, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            body: body.into(),
        }
    }
}

/// Ordered sections making up the system prompt. Kept structured rather than
/// pre-rendered so hooks and middleware can address sections by id.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SystemPrompt {
    #[serde(default)]
    pub sections: Vec<PromptSection>,
}

impl SystemPrompt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, section: PromptSection) {
        self.sections.push(section);
    }

    pub fn section(&self, id: &str) -> Option<&PromptSection> {
        self.sections.iter().find(|section| section.id == id)
    }

    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// Each section renders as `# {title}\n{body}\n\n`; trailing whitespace
    /// from the final separator is trimmed so empty prompts stay empty.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for section in &self.sections {
            out.push_str("# ");
            out.push_str(&section.title);
            out.push('\n');
            out.push_str(&section.body);
            out.push_str("\n\n");
        }
        out.trim_end().to_string()
    }

    /// Ids added or modified in `self` (self order), then ids removed
    /// relative to `self` (other order), plus any shared sections whose
    /// relative order changed (self order).
    pub fn diff(&self, other: &SystemPrompt) -> PromptDiff {
        let mut changed_sections = Vec::new();
        for section in &self.sections {
            match other.section(&section.id) {
                Some(existing) if existing == section => {}
                _ => changed_sections.push(section.id.clone()),
            }
        }
        for section in &other.sections {
            if self.section(&section.id).is_none() {
                changed_sections.push(section.id.clone());
            }
        }
        let self_common: Vec<&str> = self
            .sections
            .iter()
            .map(|section| section.id.as_str())
            .filter(|id| other.section(id).is_some())
            .collect();
        let other_common: Vec<&str> = other
            .sections
            .iter()
            .map(|section| section.id.as_str())
            .filter(|id| self.section(id).is_some())
            .collect();
        if self_common != other_common {
            for (index, id) in self_common.iter().enumerate() {
                if other_common.get(index) != Some(id)
                    && !changed_sections.iter().any(|existing| existing == id)
                {
                    changed_sections.push((*id).to_string());
                }
            }
        }
        PromptDiff {
            changed: !changed_sections.is_empty(),
            changed_sections,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptDiff {
    pub changed_sections: Vec<String>,
    pub changed: bool,
}
