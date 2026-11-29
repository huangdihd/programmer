use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use super::{AccessKind, SecurityManager};

/// Omitted operations inherit the parent boundary; an empty list permits nothing.
/// Writes imply local reads, but never bypass the parent's read policy.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct FilesystemScope {
    pub read: Option<Vec<String>>,
    pub write: Option<Vec<String>>,
}

pub(super) struct CompiledScope {
    pub description: FilesystemScope,
    read: Option<Vec<ScopePath>>,
    write: Option<Vec<ScopePath>>,
}

struct ScopePath {
    root: PathBuf,
    matcher: Option<GlobMatcher>,
    recursive: bool,
}

/// Canonical Windows paths start with `\\?\`, whose `?` is not a wildcard.
fn strip_verbatim_prefix(pattern: &str) -> String {
    if cfg!(windows) {
        if let Some(rest) = pattern.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = pattern.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    pattern.to_string()
}

impl CompiledScope {
    pub fn compile(
        scope: FilesystemScope,
        local: &SecurityManager,
        parent: &SecurityManager,
    ) -> Result<Self, String> {
        let mut failures = Vec::new();
        let mut compile = |patterns: &Option<Vec<String>>, operation: AccessKind| {
            patterns.as_ref().map(|patterns| {
                patterns
                    .iter()
                    .map(|pattern| {
                        if pattern.is_empty() {
                            return Err("filesystem scope paths must not be empty".to_string());
                        }
                        let pattern = strip_verbatim_prefix(pattern);
                        let pattern = pattern.as_str();
                        let wildcard = pattern.find(['*', '?', '[', '{']);
                        let (root, matcher, recursive) = if let Some(index) = wildcard {
                            let prefix = &pattern[..index];
                            let directory = prefix
                                .rfind(std::path::is_separator)
                                .map(|separator| {
                                    // Keep the separator for a root such as `/` or `C:\`.
                                    if separator == 0 || prefix[..separator].ends_with(':') {
                                        &prefix[..=separator]
                                    } else {
                                        &prefix[..separator]
                                    }
                                })
                                .unwrap_or(".");
                            let root = local.resolve_path(directory)?;
                            let suffix = &pattern[directory.len().min(pattern.len())..];
                            let expanded = if directory == "." && !pattern.starts_with("./") {
                                root.join(pattern)
                            } else {
                                root.join(suffix.trim_start_matches(std::path::is_separator))
                            };
                            let matcher = GlobBuilder::new(&expanded.to_string_lossy())
                                .literal_separator(true)
                                .build()
                                .map_err(|error| {
                                    format!("invalid filesystem scope glob '{pattern}': {error}")
                                })?
                                .compile_matcher();
                            if pattern.ends_with("**")
                                && pattern[..pattern.len() - 2].ends_with(std::path::is_separator)
                                && wildcard == Some(pattern.len() - 2)
                            {
                                (root, None, true)
                            } else {
                                (root, Some(matcher), true)
                            }
                        } else {
                            let root = local.resolve_path(pattern)?;
                            let recursive = root.is_dir();
                            (root, None, recursive)
                        };
                        parent.authorize_path(operation, &root)?;
                        if recursive {
                            parent.authorize_subtree(operation, &root)?;
                        }
                        if operation == AccessKind::Write {
                            parent.authorize_path(AccessKind::Read, &root)?;
                            if recursive {
                                parent.authorize_subtree(AccessKind::Read, &root)?;
                            }
                        }
                        Ok(ScopePath {
                            root,
                            matcher,
                            recursive,
                        })
                    })
                    .enumerate()
                    .filter_map(|(index, result)| match result {
                        Ok(path) => Some(path),
                        Err(error) => {
                            failures.push(format!(
                                "filesystem.{}[{index}] '{}': {error}",
                                operation.label(),
                                patterns[index]
                            ));
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            })
        };
        let read = compile(&scope.read, AccessKind::Read);
        let write = compile(&scope.write, AccessKind::Write);
        if !failures.is_empty() {
            return Err(failures.join("\n"));
        }
        Ok(Self {
            read,
            write,
            description: scope,
        })
    }

    pub fn is_provable_superset_of(&self, previous: &Self) -> bool {
        let covers = |next: &Option<Vec<ScopePath>>, old: &Option<Vec<ScopePath>>| {
            next.as_ref().is_none_or(|next| {
                old.as_ref().is_some_and(|old| {
                    old.iter().all(|old| {
                        next.iter().any(|next| {
                            next.matcher.is_none()
                                && next.recursive
                                && old.root.starts_with(&next.root)
                                || next.root == old.root
                                    && next.recursive == old.recursive
                                    && next.matcher.as_ref().map(|matcher| matcher.glob())
                                        == old.matcher.as_ref().map(|matcher| matcher.glob())
                        })
                    })
                })
            })
        };
        // Read also controls Execute, which does not inherit write-implied
        // reads. A larger write scope therefore cannot prove a smaller read
        // scope preserves every capability.
        covers(&self.read, &previous.read) && covers(&self.write, &previous.write)
    }

    pub fn allows(&self, operation: AccessKind, path: &Path) -> bool {
        let matches = |entries: &Option<Vec<ScopePath>>| {
            entries
                .as_ref()
                .is_none_or(|entries| entries.iter().any(|entry| entry.matches(path)))
        };
        match operation {
            AccessKind::Read => {
                matches(&self.read)
                    || self
                        .write
                        .as_ref()
                        .is_some_and(|entries| entries.iter().any(|entry| entry.matches(path)))
            }
            AccessKind::Write => matches(&self.write),
            AccessKind::Execute => matches(&self.read),
            AccessKind::Network => false,
        }
    }

    pub fn covers(&self, operation: AccessKind, path: &Path) -> bool {
        let covers = |entries: &Option<Vec<ScopePath>>| {
            entries.as_ref().is_none_or(|entries| {
                entries.iter().any(|entry| {
                    entry.matcher.is_none() && entry.recursive && path.starts_with(&entry.root)
                })
            })
        };
        match operation {
            AccessKind::Read => {
                covers(&self.read)
                    || self.write.as_ref().is_some_and(|entries| {
                        entries.iter().any(|entry| {
                            entry.matcher.is_none()
                                && entry.recursive
                                && path.starts_with(&entry.root)
                        })
                    })
            }
            AccessKind::Write => covers(&self.write),
            _ => false,
        }
    }

    pub fn sandbox_roots(&self, operation: AccessKind) -> Result<Option<Vec<PathBuf>>, String> {
        let entries = match operation {
            AccessKind::Read => &self.read,
            _ => &self.write,
        };
        let Some(entries) = entries else {
            return Ok(None);
        };
        let mut roots = Vec::new();
        for entry in entries.iter().chain(if operation == AccessKind::Read {
            self.write.as_deref().unwrap_or_default()
        } else {
            &[]
        }) {
            if entry.matcher.is_some() || !entry.recursive {
                return Err("child sandbox cannot safely represent glob or exact-file filesystem scopes; ask the parent to use directory scopes or request_permission".to_string());
            }
            if entry.root.canonicalize().ok().as_ref() != Some(&entry.root) {
                return Err(
                    "filesystem scope directory changed; ask the parent to update the scope"
                        .to_string(),
                );
            }
            roots.push(entry.root.clone());
        }
        Ok(Some(roots))
    }
}

impl ScopePath {
    fn matches(&self, path: &Path) -> bool {
        // Canonical candidates cannot escape through symlinks. Re-resolve the
        // stored root as well, so directory replacement never redirects access.
        if self.root.exists() && self.root.canonicalize().ok().as_ref() != Some(&self.root) {
            return false;
        }
        self.matcher.as_ref().map_or_else(
            || path == self.root || self.recursive && path.starts_with(&self.root),
            |matcher| path.starts_with(&self.root) && matcher.is_match(path),
        )
    }
}
