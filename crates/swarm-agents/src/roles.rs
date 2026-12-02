use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy)]
pub enum AgentRole {
    Planner,
    Coder,
    RedGreenTester,
    AdversarialReviewer,
    ConflictResolver,
}

impl AgentRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Planner => "planner",
            Self::Coder => "coder",
            Self::RedGreenTester => "tester",
            Self::AdversarialReviewer => "reviewer",
            Self::ConflictResolver => "conflict_resolver",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEdit {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoderOutput {
    pub summary: String,
    pub edits: Vec<FileEdit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewDecision {
    Approve,
    RequestChanges,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewVerdict {
    pub decision: ReviewDecision,
    pub findings: Vec<String>,
}
