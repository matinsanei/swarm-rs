//! Deterministic planning from GitHub issues.
//!
//! Planning is intentionally rule-based rather than model-based: issue text is
//! untrusted and a compromised/confused model must not be able to widen a
//! task's file scope. Issues declare scope and dependencies with simple
//! directives:
//!
//! ```text
//! Scope: src/parser, crates/core
//! Depends-on: #12, issue-13
//! ```
//!
//! Labels of the form `scope:<path>` are also honoured.
use crate::util::truncate_chars;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use swarm_core::dag::DagError;
use swarm_core::paths::normalize_scope;
use swarm_core::{SwarmSettings, TaskDag, TaskNode};
use swarm_github::Issue;
use thiserror::Error;

const SCOPE_KEYS: &[&str] = &["scope", "scopes", "paths", "files"];
const DEPENDENCY_KEYS: &[&str] = &["depends-on", "depends_on", "dependencies", "blocked-by"];
const LABEL_SCOPE_PREFIX: &str = "scope:";
const MAX_TITLE_CHARS: usize = 256;

#[derive(Debug, Error)]
pub enum PlanError {
    #[error("too many open issues ({count}); max_tasks is {max}")]
    TooManyTasks { count: usize, max: usize },
    #[error("duplicate issue number #{0}")]
    DuplicateIssue(u64),
    #[error("issue #{issue}: invalid scope '{value}': {reason}")]
    InvalidScope {
        issue: u64,
        value: String,
        reason: String,
    },
    #[error("issue #{issue}: invalid dependency '{value}'")]
    InvalidDependency { issue: u64, value: String },
    #[error("issue #{issue}: depends on issue #{dependency}, which is not in the plan")]
    UnknownDependency { issue: u64, dependency: u64 },
    #[error("issue #{issue}: task depends on itself")]
    SelfDependency { issue: u64 },
    #[error("task DAG error: {0}")]
    Dag(#[from] DagError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskPlanner {
    pub default_scope_paths: Vec<String>,
    pub max_tasks: usize,
    pub max_description_chars: usize,
}

impl Default for TaskPlanner {
    fn default() -> Self {
        Self {
            default_scope_paths: vec!["src".into(), "crates".into()],
            max_tasks: 200,
            max_description_chars: 20_000,
        }
    }
}

impl TaskPlanner {
    pub fn from_settings(settings: &SwarmSettings) -> Self {
        Self {
            default_scope_paths: settings.default_scope_paths.clone(),
            max_tasks: settings.max_tasks,
            max_description_chars: 20_000,
        }
    }

    pub fn plan(&self, issues: &[Issue]) -> Result<TaskDag, PlanError> {
        if issues.len() > self.max_tasks {
            return Err(PlanError::TooManyTasks {
                count: issues.len(),
                max: self.max_tasks,
            });
        }

        let mut seen = HashSet::new();
        for issue in issues {
            if !seen.insert(issue.number) {
                return Err(PlanError::DuplicateIssue(issue.number));
            }
        }

        // First pass: resolve scopes and dependency numbers.
        let mut resolved = Vec::with_capacity(issues.len());
        for issue in issues {
            let scopes = self.resolve_scopes(issue)?;
            let dependencies = self.resolve_dependencies(issue)?;
            resolved.push((issue, scopes, dependencies));
        }

        let mut dag = TaskDag::new();
        for (issue, scopes, dependencies) in resolved {
            let depends_on: Vec<String> = dependencies
                .iter()
                .map(|dependency| {
                    if !seen.contains(dependency) {
                        return Err(PlanError::UnknownDependency {
                            issue: issue.number,
                            dependency: *dependency,
                        });
                    }
                    Ok(format!("issue-{dependency}"))
                })
                .collect::<Result<_, _>>()?;

            let description = truncate_chars(
                issue.body.as_deref().unwrap_or_default().trim(),
                self.max_description_chars,
            );
            let title = truncate_chars(issue.title.trim(), MAX_TITLE_CHARS);
            let title = if title.is_empty() {
                format!("Issue #{}", issue.number)
            } else {
                title
            };

            dag.add_task(TaskNode::new(
                format!("issue-{}", issue.number),
                Some(issue.number),
                title,
                description,
                scopes,
                depends_on,
            ))?;
        }

        dag.validate()?;
        Ok(dag)
    }

    fn resolve_scopes(&self, issue: &Issue) -> Result<Vec<String>, PlanError> {
        let mut raw = values_for_keys(issue.body.as_deref().unwrap_or_default(), SCOPE_KEYS);
        if raw.is_empty() {
            raw = issue
                .labels
                .iter()
                .filter_map(|label| {
                    label
                        .name
                        .strip_prefix(LABEL_SCOPE_PREFIX)
                        .map(str::to_string)
                })
                .collect();
        }
        if raw.is_empty() {
            raw = self.default_scope_paths.clone();
        }

        let mut scopes = Vec::new();
        for value in raw {
            let normalized = normalize_scope(&value).map_err(|err| PlanError::InvalidScope {
                issue: issue.number,
                value: value.clone(),
                reason: err.to_string(),
            })?;
            if !scopes.contains(&normalized) {
                scopes.push(normalized);
            }
        }
        if scopes.is_empty() {
            return Err(PlanError::InvalidScope {
                issue: issue.number,
                value: String::new(),
                reason: "at least one scope is required".to_string(),
            });
        }
        Ok(scopes)
    }

    fn resolve_dependencies(&self, issue: &Issue) -> Result<Vec<u64>, PlanError> {
        let values = values_for_keys(issue.body.as_deref().unwrap_or_default(), DEPENDENCY_KEYS);
        let mut dependencies = Vec::new();
        for value in values {
            let number = parse_dependency(&value).map_err(|_| PlanError::InvalidDependency {
                issue: issue.number,
                value: value.clone(),
            })?;
            if number == issue.number {
                return Err(PlanError::SelfDependency {
                    issue: issue.number,
                });
            }
            if !dependencies.contains(&number) {
                dependencies.push(number);
            }
        }
        Ok(dependencies)
    }
}

/// Find `Key: value, value` directives case-insensitively, ignoring leading
/// bullets and Markdown emphasis.
fn values_for_keys(body: &str, keys: &[&str]) -> Vec<String> {
    for line in body.lines() {
        let trimmed = line
            .trim()
            .trim_start_matches(['-', '*', ' '])
            .trim_matches('*')
            .trim();
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim().trim_matches('*').trim();
        if keys
            .iter()
            .any(|candidate| key.eq_ignore_ascii_case(candidate))
        {
            return split_list(value);
        }
    }
    Vec::new()
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split([',', ';', ' ', '\t', '\n'])
        .map(|part| {
            part.trim()
                .trim_matches(['`', '*', '_'])
                .trim_start_matches('-')
                .trim()
        })
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_dependency(value: &str) -> Result<u64, std::num::ParseIntError> {
    let value = value.trim().trim_start_matches('#');
    let value = value
        .strip_prefix("issue-")
        .or_else(|| value.strip_prefix("Issue-"))
        .unwrap_or(value);
    value.parse::<u64>()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use swarm_core::TaskStatus;
    use swarm_github::Label;

    fn issue(number: u64, body: &str) -> Issue {
        Issue {
            number,
            title: format!("Issue {number}"),
            body: Some(body.to_string()),
            html_url: format!("https://example.test/issues/{number}"),
            labels: Vec::new(),
        }
    }

    fn planner() -> TaskPlanner {
        TaskPlanner::default()
    }

    #[test]
    fn defaults_apply_when_no_directives_exist() {
        let dag = planner().plan(&[issue(1, "just a bug")]).unwrap();
        let task = dag.get("issue-1").unwrap();
        assert_eq!(task.issue_number, Some(1));
        assert_eq!(
            task.scope_paths,
            vec!["src".to_string(), "crates".to_string()]
        );
        assert_eq!(task.depends_on, Vec::<String>::new());
        assert_eq!(task.status, TaskStatus::Pending);
    }

    #[test]
    fn body_scope_directives_are_parsed_case_insensitively() {
        let body = "## Problem\n\n- **Scope:** `src/parser`, crates/core; tests/\n";
        let dag = planner().plan(&[issue(2, body)]).unwrap();
        let scopes = &dag.get("issue-2").unwrap().scope_paths;
        assert_eq!(scopes, &["src/parser", "crates/core", "tests"]);
    }

    #[test]
    fn label_scopes_are_used_when_body_has_no_directive() {
        let mut item = issue(3, "body");
        item.labels = vec![
            Label {
                name: "scope:src/api".into(),
            },
            Label {
                name: "scope:src/api".into(),
            },
            Label { name: "bug".into() },
            Label {
                name: "scope:tests".into(),
            },
        ];
        let dag = planner().plan(&[item]).unwrap();
        assert_eq!(
            dag.get("issue-3").unwrap().scope_paths,
            vec!["src/api".to_string(), "tests".to_string()]
        );
    }

    #[test]
    fn invalid_scopes_are_rejected() {
        for body in ["Scope: ../etc", "Scope: /absolute", "Scope: src/../../x"] {
            assert!(matches!(
                planner().plan(&[issue(4, body)]),
                Err(PlanError::InvalidScope { .. })
            ));
        }
    }

    #[test]
    fn dependencies_are_resolved_and_validated() {
        let dag = planner()
            .plan(&[
                issue(10, "Scope: src\nDepends-on: #11"),
                issue(11, "Scope: src\nDepends-on: issue-12"),
                issue(12, "Scope: src"),
            ])
            .unwrap();
        assert_eq!(
            dag.get("issue-10").unwrap().depends_on,
            vec!["issue-11".to_string()]
        );
        let order = dag.topological_order().unwrap();
        assert_eq!(order, vec!["issue-12", "issue-11", "issue-10"]);
    }

    #[test]
    fn unknown_dependencies_are_rejected() {
        assert!(matches!(
            planner().plan(&[issue(1, "Depends-on: #99")]),
            Err(PlanError::UnknownDependency { dependency: 99, .. })
        ));
    }

    #[test]
    fn invalid_and_self_dependencies_are_rejected() {
        assert!(matches!(
            planner().plan(&[issue(1, "Depends-on: nope")]),
            Err(PlanError::InvalidDependency { .. })
        ));
        assert!(matches!(
            planner().plan(&[issue(1, "Depends-on: #1")]),
            Err(PlanError::SelfDependency { issue: 1 })
        ));
    }

    #[test]
    fn cycles_are_rejected_by_dag_validation() {
        let result = planner().plan(&[issue(1, "Depends-on: #2"), issue(2, "Depends-on: #1")]);
        assert!(matches!(
            result,
            Err(PlanError::Dag(DagError::CycleDetected(_)))
        ));
    }

    #[test]
    fn duplicate_issue_numbers_are_rejected() {
        assert!(matches!(
            planner().plan(&[issue(1, "a"), issue(1, "b")]),
            Err(PlanError::DuplicateIssue(1))
        ));
    }

    #[test]
    fn task_limit_is_enforced() {
        let mut planner = planner();
        planner.max_tasks = 1;
        assert!(matches!(
            planner.plan(&[issue(1, "a"), issue(2, "b")]),
            Err(PlanError::TooManyTasks { .. })
        ));
    }

    #[test]
    fn long_descriptions_are_truncated_on_char_boundaries() {
        let mut planner = planner();
        planner.max_description_chars = 10;
        let dag = planner
            .plan(&[issue(1, "😀😀😀😀😀😀😀😀😀😀😀😀")])
            .unwrap();
        let description = &dag.get("issue-1").unwrap().description;
        assert!(description.ends_with("[truncated]"));
        assert!(description.chars().count() < 40);
    }

    #[test]
    fn empty_titles_fall_back_to_issue_numbers() {
        let mut item = issue(7, "body");
        item.title = "   ".into();
        let dag = planner().plan(&[item]).unwrap();
        assert_eq!(dag.get("issue-7").unwrap().title, "Issue #7");
    }
}
