//! Deterministic task DAG with cycle detection and blocked-task propagation.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DagError {
    #[error("task '{0}' already exists in DAG")]
    DuplicateTask(String),
    #[error("task '{0}' depends on unknown task '{1}'")]
    UnknownDependency(String, String),
    #[error("dependency cycle detected involving task '{0}'")]
    CycleDetected(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Escalated,
    Skipped,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Escalated | Self::Skipped
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskNode {
    pub id: String,
    pub issue_number: Option<u64>,
    pub title: String,
    pub description: String,
    pub scope_paths: Vec<String>,
    pub depends_on: Vec<String>,
    pub status: TaskStatus,
}

impl TaskNode {
    pub fn new(
        id: impl Into<String>,
        issue_number: Option<u64>,
        title: impl Into<String>,
        description: impl Into<String>,
        scope_paths: Vec<String>,
        depends_on: Vec<String>,
    ) -> Self {
        Self {
            id: id.into(),
            issue_number,
            title: title.into(),
            description: description.into(),
            scope_paths,
            depends_on,
            status: TaskStatus::Pending,
        }
    }
}

#[derive(Debug, Default)]
pub struct TaskDag {
    nodes: HashMap<String, TaskNode>,
}

impl TaskDag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_task(&mut self, node: TaskNode) -> Result<(), DagError> {
        if self.nodes.contains_key(&node.id) {
            return Err(DagError::DuplicateTask(node.id));
        }
        self.nodes.insert(node.id.clone(), node);
        Ok(())
    }

    /// Verify that every dependency exists and that the graph is acyclic.
    pub fn validate(&self) -> Result<(), DagError> {
        for node in self.nodes.values() {
            for dep in &node.depends_on {
                if !self.nodes.contains_key(dep) {
                    return Err(DagError::UnknownDependency(node.id.clone(), dep.clone()));
                }
            }
        }

        // Kahn's algorithm, also yields a deterministic topological order.
        let order = self.topological_order()?;
        debug_assert_eq!(order.len(), self.nodes.len());
        Ok(())
    }

    /// Deterministic topological order (lexicographic tie-break).
    pub fn topological_order(&self) -> Result<Vec<String>, DagError> {
        let mut indegree: HashMap<&str, usize> = HashMap::new();
        let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut unique_deps: HashMap<&str, HashSet<&str>> = HashMap::new();

        for (id, node) in &self.nodes {
            indegree.entry(id.as_str()).or_insert(0);
            let deps = unique_deps.entry(id.as_str()).or_default();
            for dep in &node.depends_on {
                if !self.nodes.contains_key(dep) {
                    return Err(DagError::UnknownDependency(id.clone(), dep.clone()));
                }
                // Duplicate dependency edges are harmless; count them once.
                if deps.insert(dep.as_str()) {
                    *indegree.entry(id.as_str()).or_insert(0) += 1;
                    dependents
                        .entry(dep.as_str())
                        .or_default()
                        .push(id.as_str());
                }
            }
        }

        let mut ready: BTreeSet<&str> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(id, _)| *id)
            .collect();
        let mut order = Vec::with_capacity(self.nodes.len());

        while let Some(id) = ready.pop_first() {
            order.push(id.to_string());
            if let Some(children) = dependents.get(id) {
                for child in children {
                    let degree = indegree.get_mut(child).expect("child indegree exists");
                    *degree = degree.saturating_sub(1);
                    if *degree == 0 {
                        ready.insert(child);
                    }
                }
            }
        }

        if order.len() != self.nodes.len() {
            let unresolved = self
                .nodes
                .keys()
                .filter(|id| !order.iter().any(|done| done == *id))
                .min()
                .cloned()
                .unwrap_or_else(|| "<unknown>".to_string());
            return Err(DagError::CycleDetected(unresolved));
        }
        Ok(order)
    }

    /// Pending tasks whose dependencies are all completed.
    pub fn ready_tasks(&self) -> Vec<&TaskNode> {
        let mut ready: Vec<&TaskNode> = self
            .nodes
            .values()
            .filter(|n| n.status == TaskStatus::Pending)
            .filter(|n| {
                n.depends_on.iter().all(|dep| {
                    self.nodes
                        .get(dep)
                        .map(|d| d.status == TaskStatus::Completed)
                        .unwrap_or(false)
                })
            })
            .collect();
        ready.sort_by(|a, b| a.id.cmp(&b.id));
        ready
    }

    pub fn set_status(&mut self, id: &str, status: TaskStatus) -> bool {
        if let Some(node) = self.nodes.get_mut(id) {
            node.status = status;
            true
        } else {
            false
        }
    }

    pub fn get(&self, id: &str) -> Option<&TaskNode> {
        self.nodes.get(id)
    }

    /// Mark pending tasks that can never run because a dependency failed,
    /// escalated or was skipped. Returns the number of tasks newly skipped.
    pub fn skip_unreachable(&mut self) -> usize {
        let mut skipped = 0;
        loop {
            let newly: Vec<String> = self
                .nodes
                .values()
                .filter(|node| node.status == TaskStatus::Pending)
                .filter(|node| {
                    node.depends_on.iter().any(|dep| {
                        self.nodes
                            .get(dep)
                            .map(|dependency| {
                                matches!(
                                    dependency.status,
                                    TaskStatus::Failed
                                        | TaskStatus::Escalated
                                        | TaskStatus::Skipped
                                )
                            })
                            .unwrap_or(true)
                    })
                })
                .map(|node| node.id.clone())
                .collect();
            if newly.is_empty() {
                return skipped;
            }
            for id in newly {
                if let Some(node) = self.nodes.get_mut(&id) {
                    node.status = TaskStatus::Skipped;
                    skipped += 1;
                }
            }
        }
    }

    pub fn all(&self) -> Vec<&TaskNode> {
        let mut items: Vec<&TaskNode> = self.nodes.values().collect();
        items.sort_by(|a, b| a.id.cmp(&b.id));
        items
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Counts per status, useful for summaries.
    pub fn status_counts(&self) -> HashMap<&'static str, usize> {
        let mut counts: HashMap<&'static str, usize> = HashMap::new();
        for node in self.nodes.values() {
            let key = match node.status {
                TaskStatus::Pending => "pending",
                TaskStatus::Running => "running",
                TaskStatus::Completed => "completed",
                TaskStatus::Failed => "failed",
                TaskStatus::Escalated => "escalated",
                TaskStatus::Skipped => "skipped",
            };
            *counts.entry(key).or_insert(0) += 1;
        }
        counts
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn sample_task(id: &str, deps: Vec<&str>) -> TaskNode {
        TaskNode::new(
            id,
            None,
            id.to_string(),
            String::new(),
            vec![format!("crates/{id}")],
            deps.into_iter().map(String::from).collect(),
        )
    }

    fn dag(tasks: &[(&str, &[&str])]) -> TaskDag {
        let mut dag = TaskDag::new();
        for (id, deps) in tasks {
            dag.add_task(sample_task(id, deps.to_vec())).unwrap();
        }
        dag
    }

    #[test]
    fn ready_tasks_respect_dependencies() {
        let mut dag = dag(&[("t1", &[]), ("t2", &["t1"])]);
        dag.validate().unwrap();

        assert_eq!(dag.ready_tasks().len(), 1);
        assert_eq!(dag.ready_tasks()[0].id, "t1");

        dag.set_status("t1", TaskStatus::Completed);
        assert_eq!(dag.ready_tasks().len(), 1);
        assert_eq!(dag.ready_tasks()[0].id, "t2");
    }

    #[test]
    fn detects_cycles_and_self_dependencies() {
        assert!(matches!(
            dag(&[("a", &["b"]), ("b", &["a"])]).validate(),
            Err(DagError::CycleDetected(_))
        ));
        assert!(matches!(
            dag(&[("a", &["a"])]).validate(),
            Err(DagError::CycleDetected(id)) if id == "a"
        ));
        // A DAG with a tail cycle names only the unresolved nodes.
        assert!(matches!(
            dag(&[("root", &[]), ("a", &["root", "b"]), ("b", &["a"])]).validate(),
            Err(DagError::CycleDetected(_))
        ));
    }

    #[test]
    fn detects_unknown_dependencies_and_duplicates() {
        let mut d = dag(&[("a", &["missing"])]);
        assert!(matches!(
            d.validate(),
            Err(DagError::UnknownDependency(_, _))
        ));

        assert!(matches!(
            d.add_task(sample_task("a", vec![])),
            Err(DagError::DuplicateTask(_))
        ));
    }

    #[test]
    fn topological_order_is_deterministic() {
        let d = dag(&[("c", &["a", "b"]), ("b", &["a"]), ("a", &[]), ("d", &[])]);
        assert_eq!(d.topological_order().unwrap(), vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn duplicate_dependency_edges_are_counted_once() {
        let d = dag(&[("a", &[]), ("b", &["a", "a"])]);
        assert_eq!(d.topological_order().unwrap(), vec!["a", "b"]);
        assert!(d.validate().is_ok());
    }

    #[test]
    fn unreachable_dependents_are_skipped_transitively() {
        let mut d = dag(&[
            ("a", &[]),
            ("b", &["a"]),
            ("c", &["b"]),
            ("independent", &[]),
        ]);
        d.set_status("a", TaskStatus::Failed);
        assert_eq!(d.skip_unreachable(), 2);
        assert_eq!(d.get("b").unwrap().status, TaskStatus::Skipped);
        assert_eq!(d.get("c").unwrap().status, TaskStatus::Skipped);
        assert_eq!(d.get("independent").unwrap().status, TaskStatus::Pending);
        // Idempotent.
        assert_eq!(d.skip_unreachable(), 0);
    }

    #[test]
    fn status_counts_and_terminals() {
        let mut d = dag(&[("a", &[]), ("b", &[])]);
        d.set_status("a", TaskStatus::Completed);
        let counts = d.status_counts();
        assert_eq!(counts.get("completed"), Some(&1));
        assert_eq!(counts.get("pending"), Some(&1));
        assert!(TaskStatus::Skipped.is_terminal());
        assert!(!TaskStatus::Running.is_terminal());
        assert_eq!(d.len(), 2);
        assert!(!d.is_empty());
        assert!(!d.set_status("unknown", TaskStatus::Failed));
    }
}
