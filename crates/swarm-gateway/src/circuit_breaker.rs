//! Per-model circuit breaker.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug)]
struct ModelHealth {
    failures: u32,
    opened_at: Option<Instant>,
}

pub struct CircuitBreaker {
    failure_threshold: u32,
    cooldown: Duration,
    models: Mutex<HashMap<String, ModelHealth>>,
}

impl CircuitBreaker {
    pub fn new(failure_threshold: u32, cooldown_secs: u64) -> Self {
        Self {
            failure_threshold: failure_threshold.max(1),
            cooldown: Duration::from_secs(cooldown_secs),
            models: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, ModelHealth>> {
        self.models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn state(&self, model: &str) -> CircuitState {
        let guard = self.lock();
        let Some(entry) = guard.get(model) else {
            return CircuitState::Closed;
        };
        match entry.opened_at {
            Some(opened_at) if opened_at.elapsed() >= self.cooldown => CircuitState::HalfOpen,
            Some(_) => CircuitState::Open,
            None => CircuitState::Closed,
        }
    }

    pub fn allow_request(&self, model: &str) -> bool {
        self.state(model) != CircuitState::Open
    }

    pub fn record_success(&self, model: &str) {
        self.lock().remove(model);
    }

    pub fn record_failure(&self, model: &str) {
        let mut guard = self.lock();
        let entry = guard.entry(model.to_string()).or_insert(ModelHealth {
            failures: 0,
            opened_at: None,
        });
        entry.failures = entry.failures.saturating_add(1);
        // Repeated failures while half-open re-open the circuit with a fresh
        // cooldown instead of letting requests through immediately.
        if entry.failures >= self.failure_threshold {
            entry.opened_at = Some(Instant::now());
        }
    }

    pub fn failure_count(&self, model: &str) -> u32 {
        self.lock()
            .get(model)
            .map(|health| health.failures)
            .unwrap_or(0)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn opens_after_threshold_and_resets_on_success() {
        let cb = CircuitBreaker::new(2, 60);
        assert!(cb.allow_request("m1"));
        cb.record_failure("m1");
        assert!(cb.allow_request("m1"));
        cb.record_failure("m1");
        assert!(!cb.allow_request("m1"));
        assert_eq!(cb.state("m1"), CircuitState::Open);
        cb.record_success("m1");
        assert!(cb.allow_request("m1"));
        assert_eq!(cb.failure_count("m1"), 0);
    }

    #[test]
    fn independent_models_have_independent_breakers() {
        let cb = CircuitBreaker::new(1, 60);
        cb.record_failure("m1");
        assert!(!cb.allow_request("m1"));
        assert!(cb.allow_request("m2"));
    }

    #[test]
    fn zero_cooldown_enters_half_open_immediately() {
        let cb = CircuitBreaker::new(1, 0);
        cb.record_failure("m1");
        assert_eq!(cb.state("m1"), CircuitState::HalfOpen);
        assert!(cb.allow_request("m1"));
        // A failure while probing re-opens the breaker.
        cb.record_failure("m1");
        assert_eq!(cb.state("m1"), CircuitState::HalfOpen);
        cb.record_success("m1");
        assert_eq!(cb.state("m1"), CircuitState::Closed);
    }

    #[test]
    fn threshold_zero_is_clamped_to_one() {
        let cb = CircuitBreaker::new(0, 60);
        cb.record_failure("m");
        assert!(!cb.allow_request("m"));
    }
}
