//! Small parsing helpers for untrusted model output.
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum JsonExtractError {
    #[error("model output contains no JSON object")]
    NoJson,
    #[error("model output has an unbalanced JSON object")]
    Unbalanced,
}

/// Extract a JSON object from model output that may be wrapped in Markdown
/// fences or surrounded by prose.
pub fn extract_json(text: &str) -> Result<&str, JsonExtractError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(JsonExtractError::NoJson);
    }

    if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest)
            .trim_start();
        if let Some(end) = rest.rfind("```") {
            return extract_json(rest[..end].trim());
        }
        return extract_json(rest);
    }

    let start = trimmed.find('{').ok_or(JsonExtractError::NoJson)?;
    let end = trimmed.rfind('}').ok_or(JsonExtractError::Unbalanced)?;
    if end <= start {
        return Err(JsonExtractError::Unbalanced);
    }
    Ok(&trimmed[start..=end])
}

/// Bound a string to `max_chars`, appending a marker when truncated.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n…[truncated]");
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn extracts_plain_json() {
        assert_eq!(extract_json(r#"{"a": 1}"#).unwrap(), r#"{"a": 1}"#);
    }

    #[test]
    fn extracts_fenced_json() {
        let text = "```json\n{\"decision\": \"APPROVE\"}\n```";
        assert_eq!(extract_json(text).unwrap(), "{\"decision\": \"APPROVE\"}");
        let unlabelled = "```\n{\"a\": 1}\n```";
        assert_eq!(extract_json(unlabelled).unwrap(), "{\"a\": 1}");
    }

    #[test]
    fn extracts_json_from_prose() {
        let text = "Here is my answer:\n{\"a\": {\"b\": 2}}\nThanks!";
        assert_eq!(extract_json(text).unwrap(), "{\"a\": {\"b\": 2}}");
    }

    #[test]
    fn rejects_output_without_an_object() {
        assert_eq!(extract_json("no json here"), Err(JsonExtractError::NoJson));
        assert_eq!(extract_json(""), Err(JsonExtractError::NoJson));
        assert_eq!(extract_json("}"), Err(JsonExtractError::NoJson));
    }

    #[test]
    fn truncation_is_char_safe() {
        assert_eq!(truncate_chars("short", 10), "short");
        let truncated = truncate_chars("😀😀😀😀", 2);
        assert!(truncated.starts_with("😀😀"));
        assert!(truncated.ends_with("[truncated]"));
    }
}
