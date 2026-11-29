// Copyright (C) 2026 huangdihd
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

use async_openai::types::responses::Tool;
use regex::Regex;
use serde::Deserialize;
use serde_json::json;
use std::io::{BufRead, BufReader};

use super::function_tool;
use super::search_budget::SearchBudget;
use crate::security::{AccessKind, SecurityManager};
use std::sync::Arc;

pub const NAME: &str = "grep";

pub fn tool() -> Tool {
    function_tool(
        NAME,
        "Search for a regex pattern across files in a directory tree. Returns matching \
         file paths, line numbers, and line contents until the search result or traversal \
         budget is reached. Useful for finding definitions, usages, or patterns in the codebase.",
        json!({
            "pattern": {
                "type": "string",
                "description": "The regex pattern to search for (Rust regex syntax)."
            },
            "path": {
                "type": "string",
                "description": "Optional directory or file to search. Default: the project directory."
            },
            "include": {
                "type": "string",
                "description": "Optional file glob pattern to filter included files (e.g. '*.rs', '*.{rs,toml}')."
            }
        }),
        &["pattern"],
    )
}

#[derive(Deserialize)]
struct Args {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    include: Option<String>,
}

pub async fn run(arguments: &str) -> Result<String, String> {
    run_with_security(arguments, Arc::new(SecurityManager::standalone()?)).await
}

pub(crate) async fn run_with_security(
    arguments: &str,
    security: Arc<SecurityManager>,
) -> Result<String, String> {
    let args: Args = match serde_json::from_str(arguments) {
        Ok(args) => args,
        Err(error) => return Err(format!("error: invalid arguments: {error}")),
    };

    let re = match Regex::new(&args.pattern) {
        Ok(re) => re,
        Err(error) => return Err(format!("error: invalid regex: {error}")),
    };

    tokio::task::spawn_blocking(move || run_blocking(args, re, &security))
        .await
        .map_err(|error| format!("error: file search task failed: {error}"))?
}

pub(crate) fn run_with_security_ref(
    arguments: &str,
    security: &SecurityManager,
) -> Result<String, String> {
    let args: Args = serde_json::from_str(arguments)
        .map_err(|error| format!("error: invalid arguments: {error}"))?;
    let re = Regex::new(&args.pattern).map_err(|error| format!("error: invalid regex: {error}"))?;
    run_blocking(args, re, security)
}

fn run_blocking(args: Args, re: Regex, security: &SecurityManager) -> Result<String, String> {
    let root = security.authorize_path(
        AccessKind::Read,
        args.path
            .as_deref()
            .map(std::path::Path::new)
            .unwrap_or(&security.workspace_path()),
    )?;
    let root = root.to_string_lossy();

    let mut results = Vec::new();
    let mut budget = SearchBudget::default();

    if let Err(error) = search(
        &root,
        &re,
        &args.include,
        &mut results,
        &mut budget,
        security,
    ) {
        return Err(format!("error: {error}"));
    }

    if results.is_empty() {
        results.push(format!("no matches found for pattern '{}'", args.pattern));
    }
    if let Some(notice) = budget.notice() {
        results.push(notice);
    }

    Ok(results.join("\n"))
}

fn search(
    root: &str,
    re: &Regex,
    include: &Option<String>,
    results: &mut Vec<String>,
    budget: &mut SearchBudget,
    security: &SecurityManager,
) -> Result<(), String> {
    security.authorize_path(AccessKind::Read, root)?;
    let metadata = std::fs::metadata(root).map_err(|e| format!("cannot access {root}: {e}"))?;

    if metadata.is_file() {
        search_file(root, re, results, budget);
        return Ok(());
    }

    let entries =
        std::fs::read_dir(root).map_err(|e| format!("cannot read directory {root}: {e}"))?;

    for entry in entries {
        if budget.is_exhausted() || !budget.try_visit_entry() {
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if security.authorize_path(AccessKind::Read, &path).is_err() {
            continue;
        }
        let path_str = path.to_string_lossy();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };

        // Skip hidden directories and common non-source dirs.
        if file_type.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && (name.starts_with('.') || name == "target" || name == "node_modules")
            {
                continue;
            }
            // Recursively search subdirectories
            if search(&path_str, re, include, results, budget, security).is_err() {
                continue;
            }
        } else if file_type.is_file() {
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if should_skip_file(file_name, include) {
                continue;
            }
            search_file(&path_str, re, results, budget);
        }
    }
    Ok(())
}

fn should_skip_file(file_name: &str, include: &Option<String>) -> bool {
    if let Some(glob) = include {
        return !simple_glob_match(glob, file_name);
    }
    // Skip binary-looking files by extension.
    matches!(
        std::path::Path::new(file_name)
            .extension()
            .and_then(|e| e.to_str()),
        Some(
            "o" | "a"
                | "so"
                | "dylib"
                | "dll"
                | "exe"
                | "bin"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "ico"
                | "svg"
                | "mp3"
                | "mp4"
                | "avi"
                | "mov"
                | "pdf"
                | "zip"
                | "tar"
                | "gz"
                | "bz2"
                | "xz"
                | "7z"
                | "ttf"
                | "otf"
                | "woff"
                | "woff2"
                | "wasm"
                | "class"
                | "pyc"
                | "pyo"
        )
    )
}

/// Simple glob matching that supports `*` wildcards and `{a,b}` alternation.
/// Shared with the `blob` tool, which matches file names by glob.
pub(crate) fn simple_glob_match(pattern: &str, name: &str) -> bool {
    // Handle {a,b} alternation by trying each alternative.
    if let Some(start) = pattern.find('{')
        && let Some(end) = pattern[start..].find('}')
    {
        let end = start + end;
        let prefix = &pattern[..start];
        let alts = &pattern[start + 1..end];
        let suffix = &pattern[end + 1..];
        for alt in alts.split(',') {
            let candidate = format!("{prefix}{alt}{suffix}");
            if simple_glob_match(&candidate, name) {
                return true;
            }
        }
        return false;
    }
    // Simple wildcard matching: * matches anything.
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') {
        return pattern == name;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    // Handle leading/trailing wildcards.
    if parts.len() == 1 {
        return name == parts[0];
    }
    let mut remaining = name;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            // Must start with this prefix.
            if !remaining.starts_with(part) {
                return false;
            }
            remaining = &remaining[part.len()..];
        } else if i == parts.len() - 1 {
            // Must end with this suffix.
            if !remaining.ends_with(part) {
                return false;
            }
        } else {
            // Find the part somewhere in remaining.
            match remaining.find(part) {
                Some(pos) => remaining = &remaining[pos + part.len()..],
                None => return false,
            }
        }
    }
    true
}

fn search_file(path: &str, re: &Regex, results: &mut Vec<String>, budget: &mut SearchBudget) {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return,
    };

    for (line_num, line) in BufReader::new(file).lines().enumerate() {
        if budget.is_exhausted() {
            return;
        }
        let Ok(line) = line else {
            return;
        };
        if re.is_match(&line) && budget.try_record_match() {
            let trimmed = line.trim();
            results.push(format!("{}:{}: {}", path, line_num + 1, trimmed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn secure_search_uses_workspace_and_hides_denied_entries() {
        use crate::security::SecurityConfig;
        use crate::security::policy::{PermissionEffect, PermissionRule};
        let directory =
            std::env::temp_dir().join(format!("secure-search-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(directory.join("private")).unwrap();
        std::fs::write(directory.join("visible.rs"), "needle").unwrap();
        std::fs::write(directory.join("secret.rs"), "needle secret contents").unwrap();
        std::fs::write(directory.join("private/hidden.rs"), "needle").unwrap();
        let configuration = SecurityConfig {
            protect_file_changes: false,
            rules: vec![
                PermissionRule {
                    operation: AccessKind::Read,
                    effect: PermissionEffect::Deny,
                    pattern: "**/secret.rs".into(),
                },
                PermissionRule {
                    operation: AccessKind::Read,
                    effect: PermissionEffect::Deny,
                    pattern: "**/private".into(),
                },
            ],
            ..SecurityConfig::default()
        };
        let security = Arc::new(SecurityManager::new(configuration, directory.clone()).unwrap());
        let output = run_with_security(r#"{"pattern":"needle"}"#, security.clone())
            .await
            .unwrap();
        assert!(output.contains("visible.rs"), "{output}");
        assert!(!output.contains("secret"), "{output}");
        assert!(!output.contains("hidden"), "{output}");
        let denied =
            run_with_security(r#"{"pattern":"needle","path":"secret.rs"}"#, security).await;
        assert!(denied.is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn simple_glob_basic() {
        assert!(simple_glob_match("*.rs", "foo.rs"));
        assert!(!simple_glob_match("*.rs", "foo.toml"));
        assert!(simple_glob_match("*.{rs,toml}", "foo.rs"));
        assert!(simple_glob_match("*.{rs,toml}", "foo.toml"));
        assert!(!simple_glob_match("*.{rs,toml}", "foo.py"));
        assert!(simple_glob_match("*", "anything"));
        assert!(simple_glob_match("main.*", "main.rs"));
    }

    #[tokio::test]
    async fn grep_finds_matches() {
        let dir = std::env::temp_dir().join(format!("programmer_grep_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        let file_a = dir.join("a.rs");
        let file_b = dir.join("b.txt");
        std::fs::write(&file_a, "fn hello() {\n    println!(\"world\");\n}\n").unwrap();
        std::fs::write(&file_b, "hello from b\n").unwrap();

        let json_path = dir.to_string_lossy().replace('\\', "\\\\");

        let out = run(&format!(r#"{{"pattern":"hello","path":"{json_path}"}}"#))
            .await
            .expect("grep should succeed");
        assert!(out.contains("a.rs:1:"), "got: {out}");
        assert!(out.contains("b.txt:1:"), "got: {out}");

        let out_filtered = run(&format!(
            r#"{{"pattern":"hello","path":"{json_path}","include":"*.rs"}}"#
        ))
        .await
        .expect("grep should succeed");
        assert!(out_filtered.contains("a.rs"), "got: {out_filtered}");
        assert!(!out_filtered.contains("b.txt"), "got: {out_filtered}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_reports_no_matches() {
        let dir =
            std::env::temp_dir().join(format!("programmer_grep_empty_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let json_path = dir.to_string_lossy().replace('\\', "\\\\");

        let out = run(&format!(
            r#"{{"pattern":"zzz_nonexistent_xyz","path":"{json_path}"}}"#
        ))
        .await
        .expect("grep should succeed with no matches");
        assert!(out.starts_with("no matches found"), "got: {out}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_rejects_invalid_regex() {
        let out = run(r#"{"pattern":"[invalid"}"#)
            .await
            .expect_err("invalid regex should fail");
        assert!(out.starts_with("error: invalid regex"), "got: {out}");
    }

    #[tokio::test]
    async fn grep_stops_after_the_result_budget() {
        let dir =
            std::env::temp_dir().join(format!("programmer_grep_limit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let matches = (0..250)
            .map(|index| format!("match {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.join("many.txt"), matches).unwrap();
        let json_path = dir.to_string_lossy().replace('\\', "\\\\");

        let out = run(&format!(r#"{{"pattern":"match","path":"{json_path}"}}"#))
            .await
            .expect("grep should stop cleanly");

        assert_eq!(out.lines().count(), 201, "got: {out}");
        assert!(out.contains("[truncated: showing the first 200 matches"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
