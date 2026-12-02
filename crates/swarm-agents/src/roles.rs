use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRole {
    Planner,
    Coder,
    RedGreenTester,
    AdversarialReviewer,
    ConflictResolver,
}

impl AgentRole {
    pub const ALL: [AgentRole; 5] = [
        Self::Planner,
        Self::Coder,
        Self::RedGreenTester,
        Self::AdversarialReviewer,
        Self::ConflictResolver,
    ];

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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn role_names_are_stable() {
        assert_eq!(AgentRole::Coder.as_str(), "coder");
        assert_eq!(AgentRole::AdversarialReviewer.as_str(), "reviewer");
        assert_eq!(AgentRole::ALL.len(), 5);
    }

    #[test]
    fn review_decisions_are_screaming_snake_case() {
        let approve: ReviewDecision = serde_json::from_str("\"APPROVE\"").unwrap();
        assert_eq!(approve, ReviewDecision::Approve);
        let request: ReviewDecision = serde_json::from_str("\"REQUEST_CHANGES\"").unwrap();
        assert_eq!(request, ReviewDecision::RequestChanges);
        assert!(serde_json::from_str::<ReviewDecision>("\"LGTM\"").is_err());
    }

    #[test]
    fn coder_output_round_trips() {
        let output = CoderOutput {
            summary: "fix".into(),
            edits: vec![FileEdit {
                path: "src/lib.rs".into(),
                content: "fn main() {}".into(),
            }],
        };
        let json = serde_json::to_string(&output).unwrap();
        let parsed: CoderOutput = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.edits.len(), 1);
        assert_eq!(parsed.edits[0].path, "src/lib.rs");
    }
}
