//! Path policy: normalization, scope checks, forbidden-prefix denial and
//! symlink-safe writes.
//!
//! Every path that comes from a model, an issue body or a config file is
//! untrusted. This module is the single choke point that converts such a path
//! into a file system location, or rejects it.
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Paths that an agent may never modify, regardless of its declared scope.
///
/// `.git` would let a task rewrite history; `.swarm` holds leases and audit
/// logs; `.github/workflows` would allow exfiltration of repository secrets;
/// `.cargo/config*` can execute arbitrary linkers/runners on the next build;
/// `.gitmodules` can redirect submodules to attacker-controlled repositories.
pub const DEFAULT_FORBIDDEN_PREFIXES: &[&str] = &[
    ".git",
    ".swarm",
    ".github/workflows",
    ".cargo/config",
    ".cargo/config.toml",
    ".gitmodules",
];

/// Patterns used to recognise test files for the Red/Green check.
///
/// Plain entries match a directory component (e.g. `tests/`); entries ending
/// in `_` match file prefixes; entries starting with `_` or `.` match file
/// suffixes/substrings (e.g. `.test.` in `app.test.ts`).
pub const DEFAULT_TEST_PATH_PATTERNS: &[&str] = &[
    "tests",
    "test",
    "test_",
    "_test.rs",
    "_tests.rs",
    ".test.",
    ".spec.",
];

#[derive(Debug, Error)]
pub enum PathPolicyError {
    #[error("path is empty")]
    Empty,
    #[error("absolute paths are not allowed: {0}")]
    Absolute(String),
    #[error("parent-directory traversal is not allowed: {0}")]
    Traversal(String),
    #[error("path contains a forbidden character: {0}")]
    InvalidCharacter(String),
    #[error("path '{path}' is forbidden by policy prefix '{prefix}'")]
    Forbidden { path: String, prefix: String },
    #[error("path '{path}' is outside the task scope {scopes:?}")]
    OutOfScope { path: String, scopes: Vec<String> },
    #[error("path '{0}' escapes the workspace root")]
    EscapesRoot(String),
    #[error("path '{0}' is a symlink; refusing to write through it")]
    Symlink(String),
    #[error("i/o error for '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

/// Normalize an untrusted relative path to a canonical `a/b/c` form.
///
/// Rejects absolute paths, `..` traversal, Windows drive prefixes, NUL and
/// control characters. `.` and empty components are removed.
pub fn normalize_relative(input: &str) -> Result<String, PathPolicyError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(PathPolicyError::Empty);
    }
    if trimmed.contains('\0')
        || trimmed
            .chars()
            .any(|c| c.is_control() || c == ':' || c == '\u{7f}')
    {
        return Err(PathPolicyError::InvalidCharacter(trimmed.to_string()));
    }

    let unified = trimmed.replace('\\', "/");
    if unified.starts_with('/') || Path::new(trimmed).is_absolute() {
        return Err(PathPolicyError::Absolute(trimmed.to_string()));
    }

    let mut components = Vec::new();
    for component in unified.split('/') {
        match component {
            "" | "." => continue,
            ".." => return Err(PathPolicyError::Traversal(trimmed.to_string())),
            other => components.push(other),
        }
    }

    if components.is_empty() {
        return Err(PathPolicyError::Empty);
    }
    Ok(components.join("/"))
}

/// Normalize a scope path. `.` (or an empty scope after normalization) means
/// the repository root, which overlaps every other scope.
pub fn normalize_scope(input: &str) -> Result<String, PathPolicyError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(PathPolicyError::Empty);
    }
    if trimmed == "." || trimmed == "./" {
        return Ok(String::new());
    }
    if trimmed.contains('*') || trimmed.contains('?') {
        return Err(PathPolicyError::InvalidCharacter(trimmed.to_string()));
    }
    normalize_relative(trimmed)
}

/// Returns true when `path` is equal to `scope` or lies underneath it.
/// A root scope (empty string) allows every path.
pub fn scope_allows(scope: &str, path: &str) -> bool {
    let Ok(scope) = normalize_scope(scope) else {
        return false;
    };
    let Ok(path) = normalize_relative(path) else {
        return false;
    };
    scope.is_empty() || path == scope || path.starts_with(&format!("{scope}/"))
}

/// Symmetric overlap test used by the lease manager.
///
/// Invalid paths conservatively report `true` (conflict) so that malformed
/// input can never silently disable locking.
pub fn scopes_overlap(a: &str, b: &str) -> bool {
    match (normalize_scope(a), normalize_scope(b)) {
        (Ok(a), Ok(b)) => {
            a.is_empty()
                || b.is_empty()
                || a == b
                || a.starts_with(&format!("{b}/"))
                || b.starts_with(&format!("{a}/"))
        }
        _ => true,
    }
}

fn prefix_matches(path: &str, prefix: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let prefix = prefix.to_ascii_lowercase();
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

/// Check a write path against an allow-list of scopes and a deny-list of
/// forbidden prefixes. Returns the normalized path on success.
pub fn check_write_path(
    path: &str,
    scopes: &[String],
    forbidden_prefixes: &[String],
) -> Result<String, PathPolicyError> {
    let normalized = normalize_relative(path)?;

    for prefix in forbidden_prefixes {
        let Ok(prefix) = normalize_scope(prefix) else {
            // A malformed deny-list entry must fail closed.
            return Err(PathPolicyError::Forbidden {
                path: normalized,
                prefix: prefix.clone(),
            });
        };
        if prefix_matches(&normalized, &prefix) {
            return Err(PathPolicyError::Forbidden {
                path: normalized,
                prefix,
            });
        }
    }

    if !scopes.iter().any(|scope| scope_allows(scope, &normalized)) {
        return Err(PathPolicyError::OutOfScope {
            path: normalized,
            scopes: scopes.to_vec(),
        });
    }

    Ok(normalized)
}

/// Resolve `relative` inside `root`, refusing to follow symlinks out of the
/// tree.
///
/// The nearest existing ancestor is canonicalized; the resolved ancestor must
/// remain inside the canonicalized root. This catches `..` after symlinks,
/// absolute symlink targets and symlinked intermediate directories.
pub fn resolve_within_root(root: &Path, relative: &str) -> Result<PathBuf, PathPolicyError> {
    let normalized = normalize_relative(relative)?;
    let root_canonical = std::fs::canonicalize(root).map_err(|source| PathPolicyError::Io {
        path: root.display().to_string(),
        source,
    })?;

    let candidate = root_canonical.join(&normalized);

    // Walk up to the nearest existing ancestor, remember the missing suffix.
    let mut probe = candidate.as_path();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    while !probe.exists() {
        let Some(name) = probe.file_name() else {
            return Err(PathPolicyError::EscapesRoot(normalized));
        };
        missing.push(name.to_os_string());
        probe = probe
            .parent()
            .ok_or_else(|| PathPolicyError::EscapesRoot(normalized.clone()))?;
    }

    let canonical_ancestor =
        std::fs::canonicalize(probe).map_err(|source| PathPolicyError::Io {
            path: probe.display().to_string(),
            source,
        })?;
    if !canonical_ancestor.starts_with(&root_canonical) {
        return Err(PathPolicyError::EscapesRoot(normalized));
    }

    // If the target itself exists and is a symlink, reject it even when the
    // link points inside the root: writing through links is never required by
    // the pipeline and complicates the safety argument.
    if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
        if meta.file_type().is_symlink() {
            return Err(PathPolicyError::Symlink(normalized));
        }
    }

    let mut resolved = canonical_ancestor;
    for component in missing.iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

/// Atomically create/overwrite a file inside `root` without following a final
/// symlink component.
pub fn write_file_secure(
    root: &Path,
    relative: &str,
    content: &str,
) -> Result<PathBuf, PathPolicyError> {
    let target = resolve_within_root(root, relative)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|source| PathPolicyError::Io {
            path: parent.display().to_string(),
            source,
        })?;
    }

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }

    let mut file = options.open(&target).map_err(|source| {
        #[cfg(unix)]
        if source.raw_os_error() == Some(libc::ELOOP) {
            return PathPolicyError::Symlink(relative.to_string());
        }
        PathPolicyError::Io {
            path: target.display().to_string(),
            source,
        }
    })?;
    file.write_all(content.as_bytes())
        .map_err(|source| PathPolicyError::Io {
            path: target.display().to_string(),
            source,
        })?;
    Ok(target)
}

/// Heuristic test-file detection used by Red/Green verification.
pub fn is_test_path(path: &str, patterns: &[String]) -> bool {
    let unified = path.replace('\\', "/");
    let components: Vec<&str> = unified.split('/').filter(|part| !part.is_empty()).collect();
    let Some(file) = components.last().copied() else {
        return false;
    };
    let directories = &components[..components.len().saturating_sub(1)];

    patterns.iter().any(|pattern| {
        let pattern = pattern.trim().trim_matches('/');
        if pattern.is_empty() {
            return false;
        }
        if pattern.ends_with('_') {
            // Rust integration-test convention: `test_foo.rs`.
            return file.starts_with(pattern);
        }
        if pattern.starts_with('_') || pattern.starts_with('.') {
            // `parser_test.rs`, `parser_tests.rs`, `app.test.ts`.
            return file.ends_with(pattern) || file.contains(pattern);
        }
        // A directory named `tests`/`test`, or a file literally named
        // `tests.rs`/`test.rs`. Component equality avoids matching `contest/`.
        directories.contains(&pattern) || file == pattern || file == format!("{pattern}.rs")
    })
}

/// Build a deny-list from the config, honouring `allow_workflow_edits`.
pub fn effective_forbidden_prefixes(
    configured: &[String],
    allow_workflow_edits: bool,
) -> Vec<String> {
    let mut prefixes = configured.to_vec();
    if allow_workflow_edits {
        prefixes.retain(|prefix| {
            normalize_scope(prefix)
                .map(|normalized| normalized != ".github/workflows")
                .unwrap_or(true)
        });
    }
    prefixes
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn normalizes_valid_paths() {
        assert_eq!(normalize_relative("src/lib.rs").unwrap(), "src/lib.rs");
        assert_eq!(normalize_relative("./src//lib.rs").unwrap(), "src/lib.rs");
        assert_eq!(
            normalize_relative("src\\nested\\file.rs").unwrap(),
            "src/nested/file.rs"
        );
        assert_eq!(normalize_relative("  a/b  ").unwrap(), "a/b");
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        assert!(matches!(
            normalize_relative("../etc/passwd"),
            Err(PathPolicyError::Traversal(_))
        ));
        assert!(matches!(
            normalize_relative("src/../../etc/passwd"),
            Err(PathPolicyError::Traversal(_))
        ));
        assert!(matches!(
            normalize_relative("/etc/passwd"),
            Err(PathPolicyError::Absolute(_))
        ));
        assert!(matches!(
            normalize_relative("C:\\Windows\\system32"),
            Err(PathPolicyError::InvalidCharacter(_))
        ));
        assert!(matches!(
            normalize_relative("\\\\server\\share"),
            Err(PathPolicyError::Absolute(_))
        ));
        assert!(matches!(
            normalize_relative("a\0b"),
            Err(PathPolicyError::InvalidCharacter(_))
        ));
        assert!(matches!(
            normalize_relative("."),
            Err(PathPolicyError::Empty)
        ));
    }

    #[test]
    fn scope_matching_is_prefix_aware() {
        assert!(scope_allows("src", "src/main.rs"));
        assert!(scope_allows("src", "src"));
        assert!(scope_allows("src", "src/nested/deep.rs"));
        assert!(!scope_allows("src", "srcs/main.rs"));
        assert!(!scope_allows("src", "../src/main.rs"));
        assert!(scope_allows(".", "anything/at/all"));
    }

    #[test]
    fn scopes_overlap_is_symmetric_and_fails_closed() {
        assert!(scopes_overlap("src", "src/lib.rs"));
        assert!(scopes_overlap("src/lib.rs", "src"));
        assert!(!scopes_overlap("src", "crates/core"));
        assert!(!scopes_overlap("src", "srcs"));
        // Malformed input is treated as overlapping.
        assert!(scopes_overlap("../etc", "src"));
        assert!(scopes_overlap("src", "/absolute"));
    }

    #[test]
    fn write_path_policy_enforces_scopes_and_deny_list() {
        let forbidden = vec![".git".to_string(), ".github/workflows".to_string()];
        let scopes = vec!["src".to_string()];

        assert_eq!(
            check_write_path("src/lib.rs", &scopes, &forbidden).unwrap(),
            "src/lib.rs"
        );
        assert!(matches!(
            check_write_path("crates/other/src/lib.rs", &scopes, &forbidden),
            Err(PathPolicyError::OutOfScope { .. })
        ));
        assert!(matches!(
            check_write_path("src/../.git/config", &scopes, &forbidden),
            Err(PathPolicyError::Traversal(_))
        ));
        assert!(matches!(
            check_write_path(".git/config", &[String::new()], &forbidden),
            Err(PathPolicyError::Forbidden { .. })
        ));
        // Case-insensitive deny matching protects case-insensitive file systems.
        assert!(matches!(
            check_write_path(".GIT/config", &[String::new()], &forbidden),
            Err(PathPolicyError::Forbidden { .. })
        ));
        assert!(matches!(
            check_write_path(".github/workflows/ci.yml", &[String::new()], &forbidden),
            Err(PathPolicyError::Forbidden { .. })
        ));
        // A malformed deny entry fails closed.
        assert!(matches!(
            check_write_path("src/lib.rs", &scopes, &["../x".to_string()]),
            Err(PathPolicyError::Forbidden { .. })
        ));
    }

    #[test]
    fn workflow_edits_can_be_enabled_explicitly() {
        let configured = vec![".github/workflows".to_string(), ".git".to_string()];
        let prefixes = effective_forbidden_prefixes(&configured, true);
        assert_eq!(prefixes, vec![".git".to_string()]);
        let prefixes = effective_forbidden_prefixes(&configured, false);
        assert_eq!(prefixes.len(), 2);
    }

    #[test]
    fn resolve_within_root_blocks_symlink_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("src")).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();

        fs::write(root.join("src/lib.rs"), "ok").unwrap();
        let resolved = resolve_within_root(&root, "src/lib.rs").unwrap();
        assert!(resolved.starts_with(fs::canonicalize(&root).unwrap()));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
            let escaped = resolve_within_root(&root, "link/pwned.rs");
            assert!(matches!(escaped, Err(PathPolicyError::EscapesRoot(_))));

            std::os::unix::fs::symlink(outside.join("target.rs"), root.join("direct.rs")).unwrap();
            let direct = resolve_within_root(&root, "direct.rs");
            assert!(matches!(
                direct,
                Err(PathPolicyError::Symlink(_)) | Err(PathPolicyError::EscapesRoot(_))
            ));
        }
    }

    #[test]
    fn write_file_secure_writes_inside_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = write_file_secure(root, "a/b/c.txt", "hello").unwrap();
        assert!(path.starts_with(fs::canonicalize(root).unwrap()));
        assert_eq!(fs::read_to_string(path).unwrap(), "hello");
        // Overwrite works.
        write_file_secure(root, "a/b/c.txt", "world").unwrap();
        assert_eq!(fs::read_to_string(root.join("a/b/c.txt")).unwrap(), "world");
    }

    #[cfg(unix)]
    #[test]
    fn write_file_secure_refuses_final_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();

        let result = write_file_secure(&root, "link.txt", "pwned");
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(outside).unwrap(), "outside");
    }

    #[test]
    fn test_path_detection() {
        let patterns: Vec<String> = DEFAULT_TEST_PATH_PATTERNS
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert!(is_test_path("crates/core/tests/dag.rs", &patterns));
        assert!(is_test_path("tests/integration.rs", &patterns));
        assert!(is_test_path("src/parser_test.rs", &patterns));
        assert!(is_test_path("web/app.test.ts", &patterns));
        assert!(!is_test_path("src/lib.rs", &patterns));
        assert!(!is_test_path("contest/main.rs", &patterns));
    }
}
