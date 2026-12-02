//! Detection and redaction of credentials in model-produced text.
//!
//! The swarm treats every model output as untrusted. Before an edit is written
//! or a review finding is persisted, callers run it through this scanner so
//! that a hallucinated or exfiltrated credential never reaches the repository,
//! a PR body or the audit log.
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretFinding {
    /// Stable category, e.g. `github_token` or `private_key`.
    pub kind: &'static str,
    /// 1-based line number. The secret value itself is deliberately omitted.
    pub line: usize,
}

struct Pattern {
    kind: &'static str,
    regex: &'static OnceLock<Regex>,
    source: &'static str,
}

static PRIVATE_KEY_RE: OnceLock<Regex> = OnceLock::new();
static GITHUB_TOKEN_RE: OnceLock<Regex> = OnceLock::new();
static GITHUB_FINE_GRAINED_RE: OnceLock<Regex> = OnceLock::new();
static AWS_KEY_RE: OnceLock<Regex> = OnceLock::new();
static SLACK_TOKEN_RE: OnceLock<Regex> = OnceLock::new();
static OPENAI_KEY_RE: OnceLock<Regex> = OnceLock::new();
static GOOGLE_KEY_RE: OnceLock<Regex> = OnceLock::new();
static JWT_RE: OnceLock<Regex> = OnceLock::new();
static GENERIC_ASSIGNMENT_RE: OnceLock<Regex> = OnceLock::new();

fn patterns() -> &'static [Pattern] {
    static PATTERNS: OnceLock<Vec<Pattern>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            Pattern {
                kind: "private_key",
                regex: &PRIVATE_KEY_RE,
                source: r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP )?PRIVATE KEY-----",
            },
            Pattern {
                kind: "github_token",
                regex: &GITHUB_TOKEN_RE,
                source: r"\bgh[pousr]_[A-Za-z0-9]{20,}\b",
            },
            Pattern {
                kind: "github_token",
                regex: &GITHUB_FINE_GRAINED_RE,
                source: r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
            },
            Pattern {
                kind: "aws_access_key",
                regex: &AWS_KEY_RE,
                source: r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            },
            Pattern {
                kind: "slack_token",
                regex: &SLACK_TOKEN_RE,
                source: r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
            },
            Pattern {
                kind: "openai_key",
                regex: &OPENAI_KEY_RE,
                source: r"\bsk-[A-Za-z0-9]{20,}\b",
            },
            Pattern {
                kind: "google_api_key",
                regex: &GOOGLE_KEY_RE,
                source: r"\bAIza[0-9A-Za-z_-]{35}\b",
            },
            Pattern {
                kind: "jwt",
                regex: &JWT_RE,
                source: r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b",
            },
            Pattern {
                kind: "credential_assignment",
                regex: &GENERIC_ASSIGNMENT_RE,
                source: r#"(?i)\b(?:api[_-]?key|secret|password|token)\b\s*[:=]\s*["'][A-Za-z0-9_\-/+.]{20,}["']"#,
            },
        ]
    })
}

fn compiled(pattern: &Pattern) -> &'static Regex {
    pattern
        .regex
        .get_or_init(|| Regex::new(pattern.source).expect("secret patterns are valid regexes"))
}

/// Find credential-like strings line by line. Findings are de-duplicated per
/// `(kind, line)` and contain no secret material.
pub fn find_secrets(text: &str) -> Vec<SecretFinding> {
    let patterns = patterns();
    let mut findings = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for (index, line) in text.lines().enumerate() {
        for pattern in patterns {
            if compiled(pattern).is_match(line) {
                let finding = SecretFinding {
                    kind: pattern.kind,
                    line: index + 1,
                };
                if seen.insert((finding.kind, finding.line)) {
                    findings.push(finding);
                }
            }
        }
        // Highlight the most specific class first; generic assignments on the
        // same line are redundant once a concrete token matched.
        if findings.iter().any(|f| f.line == index + 1) {
            findings.retain(|f| f.line != index + 1 || f.kind != "credential_assignment");
        }
    }

    findings
}

/// Convenience predicate for fast rejection.
pub fn contains_secret(text: &str) -> bool {
    patterns().iter().any(|p| compiled(p).is_match(text))
}

/// Replace every detected credential with `[REDACTED]`.
pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for pattern in patterns() {
        out = compiled(pattern)
            .replace_all(&out, "[REDACTED]")
            .into_owned();
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_credential_formats() {
        let samples = [
            (
                concat!("ghp_", "1234567890abcdefghijklmnopqrstuvwxyz"),
                "github_token",
            ),
            (
                concat!(
                    "github_pat_",
                    "11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz"
                ),
                "github_token",
            ),
            (concat!("AKIA", "IOSFODNN7EXAMPLE"), "aws_access_key"),
            (concat!("xoxb-", "1234567890-abcdefghijkl"), "slack_token"),
            (
                concat!("sk-", "abcdefghijklmnopqrstuvwxyz123456"),
                "openai_key",
            ),
            (
                concat!("AIza", "SyA1234567890abcdefghijklmnopqrstuv"),
                "google_api_key",
            ),
        ];
        for (secret, kind) in samples {
            let text = format!("line one\nconst TOKEN: &str = \"{secret}\";\n");
            let findings = find_secrets(&text);
            assert!(
                findings.iter().any(|f| f.kind == kind && f.line == 2),
                "expected {kind} in {secret}"
            );
        }
    }

    #[test]
    fn detects_private_keys_and_jwts() {
        let key = concat!("-----BEGIN ", "RSA PRIVATE KEY-----");
        assert!(contains_secret(key));

        let jwt = concat!(
            "eyJhbGciOiJIUzI1NiJ9",
            ".",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            ".",
            "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
        );
        assert!(contains_secret(jwt));
    }

    #[test]
    fn ignores_ordinary_code() {
        let text = r#"
fn main() {
    let token = "short";
    let secret = "not-a-real-secret";
    println!("api key configuration is documented in docs/");
}
"#;
        assert!(find_secrets(text).is_empty());
        assert!(!contains_secret(text));
    }

    #[test]
    fn redaction_removes_values_and_preserves_layout() {
        let text = format!(
            "token={}\nsafe line",
            concat!("ghp_", "1234567890abcdefghijklmnopqrstuvwxyz")
        );
        let redacted = redact(&text);
        assert!(!redacted.contains("ghp_"));
        assert!(redacted.contains("[REDACTED]"));
        assert!(redacted.contains("safe line"));
        assert_eq!(redacted.lines().count(), 2);
    }

    #[test]
    fn findings_never_include_the_secret_value() {
        let secret = concat!("ghp_", "1234567890abcdefghijklmnopqrstuvwxyz");
        let findings = find_secrets(secret);
        let serialized = serde_json::to_string(&findings).unwrap();
        assert!(!serialized.contains(secret));
    }
}
