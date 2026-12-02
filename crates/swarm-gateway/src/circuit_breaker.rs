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
            failure_threshold,
            cooldown: Duration::from_secs(cooldown_secs),
            models: Mutex::new(HashMap::new()),
        }
    }

    pub fn state(&self, model: &str) -> CircuitState {
        let guard = match self.models.lock() {
            Ok(g) => g,
            Err(_) => return CircuitState::Closed,
        };
        let Some(entry) = guard.get(model) else {
            return CircuitState::Closed;
        };
        if let Some(opened_at) = entry.opened_at {
            if opened_at.elapsed() >= self.cooldown {
                CircuitState::HalfOpen
            } else {
                CircuitState::Open
            }
        } else {
            CircuitState::Closed
        }
    }

    pub fn allow_request(&self, model: &str) -> bool {
        self.state(model) != CircuitState::Open
    }

    pub fn record_success(&self, model: &str) {
        if let Ok(mut guard) = self.models.lock() {
            guard.insert(
                model.to_string(),
                ModelHealth {
                    failures: 0,
                    opened_at: None,
                },
            );
        }
    }

    pub fn record_failure(&self, model: &str) {
        if let Ok(mut guard) = self.models.lock() {
            let entry = guard.entry(model.to_string()).or_insert(ModelHealth {
                failures: 0,
                opened_at: None,
            });
            entry.failures += 1;
            if entry.failures >= self.failure_threshold {
                entry.opened_at = Some(Instant::now());
            }
        }
    }
}

#[cfg(test)]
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
        cb.record_success("m1");
        assert!(cb.allow_request("m1"));
    }
}
