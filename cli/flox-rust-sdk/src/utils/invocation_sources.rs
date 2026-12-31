// SPDX-License-Identifier: MIT OR Apache-2.0
//
// This file is shared with other tools, so it is offered under MIT OR
// Apache-2.0, unlike the rest of this crate. The licence texts are in
// cli/flox-config/LICENSE-MIT and cli/flox-config/LICENSE-APACHE.

use std::collections::HashSet;
use std::env;
use std::sync::LazyLock;

/// Heuristics table for inferring invocation sources from environment
/// Each entry: (env_var_name, expected_value_or_none, invocation_source_tag)
/// Use None for expected_value to check env var presence only
pub const INFERENCE_HEURISTICS: &[(&str, Option<&str>, &str)] = &[
    // CI and containerd contexts. Consumers derive CI / container
    // membership from these tags — renaming them changes what they see.
    ("CI", None, "ci"),
    ("FLOX_CONTAINERD", None, "containerd"),
    // Terminal programs
    ("TERM_PROGRAM", Some("vscode"), "term.vscode"),
    ("TERM_PROGRAM", Some("kiro"), "agentic.kiro"),
    // Claude Code detection
    (
        "CLAUDE_CODE_ENTRYPOINT",
        Some("cli"),
        "agentic.claude-code.cli",
    ),
    ("CLAUDE_CODE_SSE_PORT", None, "agentic.claude-code.plugin"),
    ("CLAUDE_CODE_IS_COWORK", None, "agentic.claude-code.cowork"),
    // Cursor
    ("CURSOR_TRACE_ID", None, "agentic.cursor"),
    ("CURSOR_AGENT", None, "agentic.cursor.cli"),
    // OpenAI Codex
    ("CODEX_SANDBOX", None, "agentic.codex"),
    ("CODEX_CI", None, "agentic.codex"),
    ("CODEX_THREAD_ID", None, "agentic.codex"),
    // Other agentic tools
    ("ANTIGRAVITY_AGENT", None, "agentic.antigravity"),
    ("AUGMENT_AGENT", None, "agentic.augment"),
    ("GEMINI_CLI", None, "agentic.gemini"),
    ("GOOSE_PROVIDER", None, "agentic.goose"),
    ("REPL_ID", None, "agentic.replit"),
    // OpenCode
    ("OPENCODE", None, "agentic.opencode"),
    ("OPENCODE_CALLER", None, "agentic.opencode"),
    ("OPENCODE_CLIENT", None, "agentic.opencode"),
    // GitHub Copilot
    ("COPILOT_MODEL", None, "agentic.github-copilot"),
    ("COPILOT_ALLOW_ALL", None, "agentic.github-copilot"),
    ("COPILOT_GITHUB_TOKEN", None, "agentic.github-copilot"),
];

/// Detect invocation sources from environment heuristics
fn detect_heuristics(var: impl Fn(&str) -> Option<String>) -> impl Iterator<Item = String> {
    INFERENCE_HEURISTICS
        .iter()
        .filter_map(move |(env_var, expected_value, source)| {
            let matches = match expected_value {
                Some(expected) => var(env_var).as_deref() == Some(*expected),
                None => var(env_var).is_some(),
            };
            if matches {
                Some(source.to_string())
            } else {
                None
            }
        })
}

/// Detect all invocation sources for the current CLI invocation
///
/// Returns a deduplicated vector of invocation source identifiers, sorted
/// for deterministic output. Sources are detected from:
/// 1. Explicit FLOX_INVOCATION_SOURCE environment variable (comma-separated)
/// 2. Inference heuristics for CI, containerd, agentic tooling, and other contexts
///
/// Only exact duplicates are removed (via HashSet). The full set of detected
/// sources is preserved — no hierarchical deduplication is applied.
/// Double-counting prevention for aggregation queries is handled in the
/// metrics materialized view using COUNT(DISTINCT uuid).
pub fn detect_invocation_sources() -> Vec<String> {
    detect_invocation_sources_from(|name| env::var(name).ok())
}

/// Like [detect_invocation_sources], for the environment that `var` looks
/// variables up in.
pub fn detect_invocation_sources_from(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut sources = HashSet::new();

    // Explicit sources from FLOX_INVOCATION_SOURCE
    if let Some(explicit) = var("FLOX_INVOCATION_SOURCE") {
        for source in explicit.split(',').map(str::trim) {
            if !source.is_empty() {
                sources.insert(source.to_string());
            }
        }
    }

    // Apply all inference heuristics (CI, containerd, agentic tools, etc.)
    sources.extend(detect_heuristics(&var));

    sorted(sources)
}

/// Detect the invocation sources that the heuristics infer, for the
/// environment that `var` looks variables up in.
///
/// `FLOX_INVOCATION_SOURCE` is not read, so every source returned is a tag of
/// [INFERENCE_HEURISTICS]. Deduplicated and sorted like
/// [detect_invocation_sources].
pub fn infer_invocation_sources_from(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    sorted(detect_heuristics(var).collect())
}

/// Sort for consistent ordering
fn sorted(sources: HashSet<String>) -> Vec<String> {
    let mut result: Vec<String> = sources.into_iter().collect();
    result.sort();
    result
}

/// Detected invocation sources for this CLI run, computed once at startup
pub static INVOCATION_SOURCES: LazyLock<Vec<String>> = LazyLock::new(detect_invocation_sources);

/// Whether an AI agent appears to be running this CLI invocation.
pub fn invoked_by_agent() -> bool {
    INVOCATION_SOURCES
        .iter()
        .any(|source| source.starts_with("agentic."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_invocation_sources_explicit() {
        temp_env::with_var("FLOX_INVOCATION_SOURCE", Some("vscode.terminal"), || {
            let sources = detect_invocation_sources();
            assert!(sources.contains(&"vscode.terminal".to_string()));
        });
    }

    #[test]
    fn test_detect_invocation_sources_multiple_explicit() {
        temp_env::with_var(
            "FLOX_INVOCATION_SOURCE",
            Some("ci.github-actions,agentic.flox-mcp"),
            || {
                let sources = detect_invocation_sources();
                assert!(sources.contains(&"ci.github-actions".to_string()));
                assert!(sources.contains(&"agentic.flox-mcp".to_string()));
            },
        );
    }

    #[test]
    fn test_detect_invocation_sources_from_given_environment() {
        let var = |name: &str| match name {
            "FLOX_INVOCATION_SOURCE" => Some("vscode.terminal".to_string()),
            "TERM_PROGRAM" => Some("kiro".to_string()),
            "CURSOR_AGENT" => Some(String::new()),
            _ => None,
        };
        assert_eq!(detect_invocation_sources_from(var), [
            "agentic.cursor.cli",
            "agentic.kiro",
            "vscode.terminal"
        ]);
    }

    #[test]
    fn test_infer_invocation_sources_leaves_explicit_unread() {
        let var = |name: &str| match name {
            "FLOX_INVOCATION_SOURCE" => Some("vscode.terminal,ci.github-actions".to_string()),
            "CI" => Some("true".to_string()),
            "CODEX_SANDBOX" | "CODEX_CI" => Some("1".to_string()),
            _ => None,
        };
        assert_eq!(infer_invocation_sources_from(var), ["agentic.codex", "ci"]);
    }

    #[test]
    fn test_detect_invocation_sources_ci() {
        temp_env::with_var("CI", Some("true"), || {
            let sources = detect_invocation_sources();
            assert!(sources.contains(&"ci".to_string()));
        });
    }

    #[test]
    fn test_detect_invocation_sources_vscode_terminal() {
        temp_env::with_var("TERM_PROGRAM", Some("vscode"), || {
            let sources = detect_invocation_sources();
            assert!(sources.contains(&"term.vscode".to_string()));
        });
    }

    #[test]
    fn test_detect_invocation_sources_containerd() {
        temp_env::with_var("FLOX_CONTAINERD", Some("1"), || {
            let sources = detect_invocation_sources();
            assert!(sources.contains(&"containerd".to_string()));
        });
    }

    #[test]
    fn test_detect_invocation_sources_agentic_heuristic() {
        temp_env::with_var("CLAUDE_CODE_ENTRYPOINT", Some("cli"), || {
            let sources = detect_invocation_sources();
            assert!(sources.contains(&"agentic.claude-code.cli".to_string()));
        });
    }

    #[test]
    fn test_detect_invocation_sources_deduplication() {
        temp_env::with_vars(
            [("FLOX_INVOCATION_SOURCE", Some("ci")), ("CI", Some("true"))],
            || {
                let sources = detect_invocation_sources();
                // Should only contain "ci" once despite both explicit and inferred
                assert_eq!(sources.iter().filter(|s| *s == "ci").count(), 1);
            },
        );
    }

    #[test]
    fn test_detect_invocation_sources_nested() {
        temp_env::with_vars(
            [
                ("FLOX_INVOCATION_SOURCE", Some("vscode.terminal")),
                ("CLAUDE_CODE_SSE_PORT", Some("12345")),
            ],
            || {
                let sources = detect_invocation_sources();
                assert!(sources.contains(&"vscode.terminal".to_string()));
                assert!(sources.contains(&"agentic.claude-code.plugin".to_string()));
            },
        );
    }

    #[test]
    fn test_detect_invocation_sources_sorted() {
        temp_env::with_var("FLOX_INVOCATION_SOURCE", Some("zebra,apple,middle"), || {
            let sources = detect_invocation_sources();
            let sorted_sources = {
                let mut s = sources.clone();
                s.sort();
                s
            };
            assert_eq!(sources, sorted_sources);
        });
    }

    #[test]
    fn test_detect_invocation_sources_preserves_all_hierarchy_levels() {
        // Both "ci" (inferred from CI env var) and "ci.github-actions" (explicit)
        // should be preserved — no hierarchical deduplication.
        // Double-counting prevention is handled in the metrics materialized view.
        temp_env::with_vars(
            [
                ("FLOX_INVOCATION_SOURCE", Some("ci.github-actions")),
                ("CI", Some("true")),
            ],
            || {
                let sources = detect_invocation_sources();
                assert!(
                    sources.contains(&"ci".to_string()),
                    "Generic 'ci' should be preserved"
                );
                assert!(
                    sources.contains(&"ci.github-actions".to_string()),
                    "Specific 'ci.github-actions' should be preserved"
                );
            },
        );
    }

    #[test]
    fn test_detect_invocation_sources_preserves_multiple_levels() {
        // All hierarchy levels should be preserved in the output
        temp_env::with_var(
            "FLOX_INVOCATION_SOURCE",
            Some("ci,ci.github,ci.github.actions"),
            || {
                let sources = detect_invocation_sources();
                assert!(sources.contains(&"ci".to_string()));
                assert!(sources.contains(&"ci.github".to_string()));
                assert!(sources.contains(&"ci.github.actions".to_string()));
            },
        );
    }

    #[test]
    fn test_detect_invocation_sources_multiple_roots() {
        // Sources from different hierarchies are all preserved
        temp_env::with_vars(
            [("CI", Some("true")), ("FLOX_CONTAINERD", Some("1"))],
            || {
                let sources = detect_invocation_sources();
                assert!(sources.contains(&"ci".to_string()));
                assert!(sources.contains(&"containerd".to_string()));
                assert!(
                    sources.len() >= 2,
                    "Should contain at least ci and containerd"
                );
            },
        );
    }

    #[test]
    fn test_detect_invocation_sources_agentic_chain() {
        // Agentic call chain: Claude Code calling MCP server
        // All sources preserved for full context
        temp_env::with_vars(
            [
                ("FLOX_INVOCATION_SOURCE", Some("agentic.flox-mcp")),
                ("CLAUDE_CODE_SSE_PORT", Some("12345")),
            ],
            || {
                let sources = detect_invocation_sources();
                assert!(sources.contains(&"agentic.flox-mcp".to_string()));
                assert!(sources.contains(&"agentic.claude-code.plugin".to_string()));
            },
        );
    }

    #[test]
    fn test_detect_invocation_sources_mixed_contexts() {
        // CI + containerd + agentic — all preserved
        temp_env::with_vars(
            [
                ("FLOX_INVOCATION_SOURCE", Some("ci.github-actions")),
                ("CI", Some("true")),
                ("FLOX_CONTAINERD", Some("1")),
                ("CLAUDE_CODE_SSE_PORT", Some("12345")),
            ],
            || {
                let sources = detect_invocation_sources();
                assert!(sources.contains(&"ci".to_string()));
                assert!(sources.contains(&"ci.github-actions".to_string()));
                assert!(sources.contains(&"containerd".to_string()));
                assert!(sources.contains(&"agentic.claude-code.plugin".to_string()));
            },
        );
    }
}
