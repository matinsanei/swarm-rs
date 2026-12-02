use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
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

    pub fn validate(&self) -> Result<(), DagError> {
        for node in self.nodes.values() {
            for dep in &node.depends_on {
                if !self.nodes.contains_key(dep) {
                    return Err(DagError::UnknownDependency(node.id.clone(), dep.clone()));
                }
            }
        }

        let mut visiting = HashSet::new();
        let mut visited = HashSet::new();
        for id in self.nodes.keys() {
            self.dfs_cycle(id, &mut visiting, &mut visited)?;
        }
        Ok(())
    }

    fn dfs_cycle(
        &self,
        id: &str,
        visiting: &mut HashSet<String>,
        visited: &mut HashSet<String>,
    ) -> Result<(), DagError> {
        if visited.contains(id) {
            return Ok(());
        }
        if !visiting.insert(id.to_string()) {
            return Err(DagError::CycleDetected(id.to_string()));
        }
        if let Some(node) = self.nodes.get(id) {
            for dep in &node.depends_on {
                self.dfs_cycle(dep, visiting, visited)?;
            }
        }
        visiting.remove(id);
        visited.insert(id.to_string());
        Ok(())
    }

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

    pub fn set_status(&mut self, id: &str, status: TaskStatus) {
        if let Some(node) = self.nodes.get_mut(id) {
            node.status = status;
        }
    }

    pub fn get(&self, id: &str) -> Option<&TaskNode> {
        self.nodes.get(id)
    }

    pub fn all(&self) -> Vec<&TaskNode> {
        let mut items: Vec<&TaskNode> = self.nodes.values().collect();
        items.sort_by(|a, b| a.id.cmp(&b.id));
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task(id: &str, deps: Vec<&str>) -> TaskNode {
        TaskNode {
            id: id.to_string(),
            issue_number: None,
            title: id.to_string(),
            description: String::new(),
            scope_paths: vec![format!("crates/{id}")],
            depends_on: deps.into_iter().map(String::from).collect(),
            status: TaskStatus::Pending,
        }
    }

    #[test]
    fn ready_tasks_respect_dependencies() {
        let mut dag = TaskDag::new();
        dag.add_task(sample_task("t1", vec![])).unwrap();
        dag.add_task(sample_task("t2", vec!["t1"])).unwrap();
        dag.validate().unwrap();

        assert_eq!(dag.ready_tasks().len(), 1);
        assert_eq!(dag.ready_tasks()[0].id, "t1");

        dag.set_status("t1", TaskStatus::Completed);
        assert_eq!(dag.ready_tasks().len(), 1);
        assert_eq!(dag.ready_tasks()[0].id, "t2");
    }

    #[test]
    fn detects_cycles() {
        let mut dag = TaskDag::new();
        dag.add_task(sample_task("a", vec!["b"])).unwrap();
        dag.add_task(sample_task("b", vec!["a"])).unwrap();
        assert!(matches!(dag.validate(), Err(DagError::CycleDetected(_))));
    }
}
