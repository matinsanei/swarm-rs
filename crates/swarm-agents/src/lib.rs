//! Deterministic multi-agent orchestration for GitHub engineering tasks.
//!
//! The orchestrator schedules a DAG of tasks with scope leases; the pipeline
//! runner executes each task in an isolated worktree and only produces a PR
//! after a real Red/Green test cycle and an independent adversarial review.
pub mod pipeline;
pub mod planner;
pub mod roles;
pub mod util;

pub use pipeline::{PipelineTaskRunner, RunSummary, SwarmOrchestrator, TaskOutcome, TaskRunner};
pub use planner::{PlanError, TaskPlanner};
pub use roles::{AgentRole, CoderOutput, FileEdit, ReviewDecision, ReviewVerdict};
pub use util::{extract_json, truncate_chars};
