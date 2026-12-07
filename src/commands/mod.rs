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

use crate::diagnostics::{Diagnostic, Severity};
use crate::providers::ProviderManager;
use async_openai::types::responses::{ImageDetail, InputImageContent};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use tokio::io::AsyncReadExt;

// ---------------------------------------------------------------------------
// Command parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Quit,
    Clear,
    New,
    Model(String),
    /// `/providers <subcommand>` — carries the raw argument string
    /// ("show", "manage", or anything else for the usage hint).
    Providers(String),
    /// `/mode <manual|auto|plan|yolo>` — cycle/set work mode.
    Mode(String),
    /// `/classifier [provider/model | logprobs <0-20>]` — set or show the
    /// Auto-mode classifier settings. Empty argument shows the current
    /// settings; "clear"/"default" resets the model to the chat model.
    Classifier(String),
    /// `/init` — have the agent explore the project, write `PROGRAMMER.md`, and
    /// configure the diagnostics profile.
    Init,
    Help,
    Session(String),
    /// `/title [text]` — regenerate the current session title, or set it manually.
    Title(String),
    Usage,
    Rewind,
    Todo,
    /// `/memory` — inspect or manage persistent global/project memories.
    Memory(String),
    /// `/skill <name|list|off>` — activate, list, or clear skills.
    Skill(String),
    /// `/mcp <show|manage>` — list or manage MCP servers.
    Mcp(String),
    /// `/diagnostics <manage|update>` — edit the project diagnostics profile
    /// or immediately refresh its current findings.
    Diagnostics(String),
    /// `/plan <approve|cancel>` — plan mode control.
    Plan(String),
    /// `/terminal [id|clear]` — open a task or clear finished tasks.
    Terminal(String),
    /// `/compact` compacts immediately; `show` and `set` inspect or change the
    /// current session's compaction settings.
    Compact(String),
    /// `/thinking [level]` — set or show the reasoning effort used by the main
    /// conversation and `/compact`.
    Thinking(String),
    /// `/keepretry [exponential|fixed <duration>]` — immediately retry the
    /// previous model request until success or Escape.
    KeepRetry(String),
    /// `/vision <on|off> [global|session]` — control image attachments for this
    /// session and optionally persist the default for new sessions.
    Vision(String),
    /// `/select [on|off]` — toggle native terminal text selection and copying.
    Select(String),
    /// `/theme [auto|light|dark]` — show or persist the UI theme.
    Theme(String),
    /// `/permission` (or `/sandbox`) — inspect or configure mandatory
    /// filesystem and process isolation.
    Permission(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandKind {
    Quit,
    Clear,
    New,
    Model,
    Providers,
    Mode,
    Classifier,
    Init,
    Help,
    Session,
    Title,
    Usage,
    Rewind,
    Todo,
    Memory,
    Skill,
    Mcp,
    Diagnostics,
    Plan,
    Terminal,
    Compact,
    Thinking,
    KeepRetry,
    Vision,
    Select,
    Theme,
    Permission,
}

#[derive(Debug, Clone, Copy)]
enum CompletionKind {
    None,
    Model,
    Classifier,
    Compact,
    Fixed(&'static [&'static str]),
    Providers,
    Skill,
    Terminal,
    Permission,
}

pub(crate) const PROVIDERS_SUBCOMMANDS: &[&str] = &["show", "manage", "refresh"];

pub(crate) const PERMISSION_BOOLEAN_SETTINGS: &[&str] = &[
    "filesystem",
    "sandbox",
    "network",
    "system-read",
    "temp-write",
    "fail-closed",
    "file-protection",
    "outside-read",
];
pub(crate) const PERMISSION_COLLECTION_KINDS: &[&str] = &["read", "write", "deny-read", "deny-env"];
const PERMISSION_ACTIONS: &[&str] = &[
    "show", "manage", "profile", "mode", "reset", "add", "remove",
];
const PERMISSION_PROFILE_ACTIONS: &[&str] = &["list", "use", "create", "clone", "rename", "delete"];

#[derive(Debug, Clone, Copy)]
struct HelpEntry {
    order: u8,
    usage: &'static str,
    description: &'static str,
}

#[derive(Debug, Clone, Copy)]
struct CommandSpec {
    kind: CommandKind,
    name: &'static str,
    aliases: &'static [&'static str],
    completion: CompletionKind,
    help: &'static [HelpEntry],
}

impl CommandKind {
    fn command(self, args: String) -> Command {
        match self {
            Self::Quit => Command::Quit,
            Self::Clear => Command::Clear,
            Self::New => Command::New,
            Self::Model => Command::Model(args),
            Self::Providers => Command::Providers(args),
            Self::Mode => Command::Mode(args),
            Self::Classifier => Command::Classifier(args),
            Self::Init => Command::Init,
            Self::Help => Command::Help,
            Self::Session => Command::Session(args),
            Self::Title => Command::Title(args),
            Self::Usage => Command::Usage,
            Self::Rewind => Command::Rewind,
            Self::Todo => Command::Todo,
            Self::Memory => Command::Memory(args),
            Self::Skill => Command::Skill(args),
            Self::Mcp => Command::Mcp(args),
            Self::Diagnostics => Command::Diagnostics(args),
            Self::Plan => Command::Plan(args),
            Self::Terminal => Command::Terminal(args),
            Self::Compact => Command::Compact(args),
            Self::Thinking => Command::Thinking(args),
            Self::KeepRetry => Command::KeepRetry(args),
            Self::Vision => Command::Vision(args),
            Self::Select => Command::Select(args),
            Self::Theme => Command::Theme(args),
            Self::Permission => Command::Permission(args),
        }
    }
}

impl CommandSpec {
    fn matches(&self, name: &str) -> bool {
        self.name == name || self.aliases.contains(&name)
    }
}

const COMMAND_SPECS: &[CommandSpec] = &[
    CommandSpec {
        kind: CommandKind::Theme,
        name: "theme",
        aliases: &[],
        completion: CompletionKind::Fixed(&["auto", "light", "dark"]),
        help: &[HelpEntry {
            order: 35,
            usage: "/theme [auto|light|dark]",
            description: "Show or persist the UI theme (auto follows terminal background)",
        }],
    },
    CommandSpec {
        kind: CommandKind::Model,
        name: "model",
        aliases: &["m"],
        completion: CompletionKind::Model,
        help: &[HelpEntry {
            order: 0,
            usage: "/model [provider/model]",
            description: "Open the searchable model picker, or switch directly",
        }],
    },
    CommandSpec {
        kind: CommandKind::New,
        name: "new",
        aliases: &["n"],
        completion: CompletionKind::None,
        help: &[HelpEntry {
            order: 23,
            usage: "/new | /n",
            description: "Start a new session (saves current)",
        }],
    },
    CommandSpec {
        kind: CommandKind::Providers,
        name: "providers",
        aliases: &[],
        completion: CompletionKind::Providers,
        help: &[
            HelpEntry {
                order: 24,
                usage: "/providers show",
                description: "List all configured providers and models",
            },
            HelpEntry {
                order: 25,
                usage: "/providers manage",
                description: "Open the provider management panel",
            },
            HelpEntry {
                order: 26,
                usage: "/providers refresh [provider]",
                description: "Refetch auto-discovered provider models",
            },
        ],
    },
    CommandSpec {
        kind: CommandKind::Session,
        name: "session",
        aliases: &["s"],
        completion: CompletionKind::Fixed(&["graph"]),
        help: &[HelpEntry {
            order: 27,
            usage: "/session [graph] | /s",
            description: "Show session info or cross-session activity graph",
        }],
    },
    CommandSpec {
        kind: CommandKind::Title,
        name: "title",
        aliases: &[],
        completion: CompletionKind::None,
        help: &[HelpEntry {
            order: 28,
            usage: "/title [text]",
            description: "Regenerate the session title, or set it manually",
        }],
    },
    CommandSpec {
        kind: CommandKind::Usage,
        name: "usage",
        aliases: &[],
        completion: CompletionKind::None,
        help: &[HelpEntry {
            order: 29,
            usage: "/usage",
            description: "Show token usage for the current session",
        }],
    },
    CommandSpec {
        kind: CommandKind::Rewind,
        name: "rewind",
        aliases: &[],
        completion: CompletionKind::None,
        help: &[HelpEntry {
            order: 30,
            usage: "/rewind",
            description: "Restore conversation and built-in file edits to a user prompt",
        }],
    },
    CommandSpec {
        kind: CommandKind::Mode,
        name: "mode",
        aliases: &[],
        completion: CompletionKind::Fixed(&["manual", "auto", "plan", "yolo"]),
        help: &[HelpEntry {
            order: 1,
            usage: "/mode <manual|auto|plan|yolo>",
            description: "Set work mode (or cycle with Ctrl+T)",
        }],
    },
    CommandSpec {
        kind: CommandKind::Classifier,
        name: "classifier",
        aliases: &[],
        completion: CompletionKind::Classifier,
        help: &[HelpEntry {
            order: 2,
            usage: "/classifier [show | provider/model | current | default | logprobs <0-20|default>]",
            description: "Set/show the Auto-mode classifier settings",
        }],
    },
    CommandSpec {
        kind: CommandKind::Init,
        name: "init",
        aliases: &[],
        completion: CompletionKind::None,
        help: &[HelpEntry {
            order: 3,
            usage: "/init",
            description: "Explore the project, write PROGRAMMER.md, set up diagnostics",
        }],
    },
    CommandSpec {
        kind: CommandKind::Todo,
        name: "todo",
        aliases: &["t"],
        completion: CompletionKind::None,
        help: &[HelpEntry {
            order: 22,
            usage: "/todo | /t",
            description: "Open the todo list panel",
        }],
    },
    CommandSpec {
        kind: CommandKind::Memory,
        name: "memory",
        aliases: &[],
        completion: CompletionKind::Fixed(&[
            "list",
            "recall",
            "remember",
            "update",
            "forget",
            "dream",
            "on",
            "off",
            "dream status",
            "dream preview",
            "dream apply",
            "dream history",
            "dream history session",
            "dream recover",
        ]),
        help: &[HelpEntry {
            order: 34,
            usage: "/memory <list|recall|remember|update|forget|dream|on|off>",
            description: "Inspect, consolidate, or manage persistent memory",
        }],
    },
    CommandSpec {
        kind: CommandKind::Skill,
        name: "skill",
        aliases: &[],
        completion: CompletionKind::Skill,
        help: &[
            HelpEntry {
                order: 6,
                usage: "/skill <name|list|off>",
                description: "Activate, list, or clear agent skills",
            },
            HelpEntry {
                order: 7,
                usage: "/skill manage",
                description: "Open the skills management panel",
            },
        ],
    },
    CommandSpec {
        kind: CommandKind::Mcp,
        name: "mcp",
        aliases: &[],
        completion: CompletionKind::Fixed(&["show", "manage"]),
        help: &[
            HelpEntry {
                order: 8,
                usage: "/mcp show",
                description: "List configured MCP servers and their status",
            },
            HelpEntry {
                order: 9,
                usage: "/mcp manage",
                description: "Open the MCP server management panel",
            },
        ],
    },
    CommandSpec {
        kind: CommandKind::Diagnostics,
        name: "diagnostics",
        aliases: &["diag"],
        completion: CompletionKind::Fixed(&["manage", "update"]),
        help: &[
            HelpEntry {
                order: 10,
                usage: "/diagnostics manage",
                description: "Open the project diagnostics management panel",
            },
            HelpEntry {
                order: 11,
                usage: "/diagnostics update",
                description: "Re-run configured checkers and refresh current diagnostics",
            },
        ],
    },
    CommandSpec {
        kind: CommandKind::Plan,
        name: "plan",
        aliases: &[],
        completion: CompletionKind::Fixed(&["approve", "cancel"]),
        help: &[
            HelpEntry {
                order: 4,
                usage: "/plan approve",
                description: "Approve the current plan (Plan mode)",
            },
            HelpEntry {
                order: 5,
                usage: "/plan cancel",
                description: "Cancel plan and return to Auto mode",
            },
        ],
    },
    CommandSpec {
        kind: CommandKind::Terminal,
        name: "terminal",
        aliases: &["term"],
        completion: CompletionKind::Terminal,
        help: &[
            HelpEntry {
                order: 12,
                usage: "/terminal [id]",
                description: "Open the terminal viewer for a task",
            },
            HelpEntry {
                order: 13,
                usage: "/terminal clear",
                description: "Clear completed, failed, and killed tasks",
            },
        ],
    },
    CommandSpec {
        kind: CommandKind::Compact,
        name: "compact",
        aliases: &[],
        completion: CompletionKind::Compact,
        help: &[HelpEntry {
            order: 14,
            usage: "/compact [show | set model|tokens|keep ...]",
            description: "Summarize older history to shrink the model's context",
        }],
    },
    CommandSpec {
        kind: CommandKind::Thinking,
        name: "thinking",
        aliases: &[],
        completion: CompletionKind::Fixed(crate::thinking::ThinkingLevel::COMPLETIONS),
        help: &[HelpEntry {
            order: 15,
            usage: "/thinking [auto|none|minimal|low|medium|high|xhigh]",
            description: "Set/show reasoning effort for chat and compaction",
        }],
    },
    CommandSpec {
        kind: CommandKind::KeepRetry,
        name: "keepretry",
        aliases: &[],
        completion: CompletionKind::Fixed(&["exponential", "fixed"]),
        help: &[HelpEntry {
            order: 16,
            usage: "/keepretry [exponential | fixed <duration>]",
            description: "Retry the previous model request until success; Esc cancels",
        }],
    },
    CommandSpec {
        kind: CommandKind::Vision,
        name: "vision",
        aliases: &[],
        completion: CompletionKind::Fixed(&["on", "off", "global", "session"]),
        help: &[HelpEntry {
            order: 17,
            usage: "/vision <on|off> [global|session]",
            description: "Control image attachments for this session or globally",
        }],
    },
    CommandSpec {
        kind: CommandKind::Select,
        name: "select",
        aliases: &[],
        completion: CompletionKind::Fixed(&["on", "off"]),
        help: &[HelpEntry {
            order: 18,
            usage: "/select [on|off]",
            description: "Toggle native terminal text selection and copying",
        }],
    },
    CommandSpec {
        kind: CommandKind::Permission,
        name: "permission",
        aliases: &["sandbox"],
        completion: CompletionKind::Permission,
        help: &[
            HelpEntry {
                order: 19,
                usage: "/permission show | manage",
                description: "Show security status or open the profile management panel",
            },
            HelpEntry {
                order: 20,
                usage: "/permission profile <list|use|create|rename|delete>",
                description: "List, switch, or manage named security profiles",
            },
            HelpEntry {
                order: 21,
                usage: "/permission mode <restricted|network|off> | <setting> <on|off>",
                description: "Configure the active profile mode, settings, paths, and environment",
            },
        ],
    },
    CommandSpec {
        kind: CommandKind::Clear,
        name: "clear",
        aliases: &["c"],
        completion: CompletionKind::None,
        help: &[HelpEntry {
            order: 31,
            usage: "/clear | /c",
            description: "Delete this session; reset chat, todos, images, and diagnostics",
        }],
    },
    CommandSpec {
        kind: CommandKind::Quit,
        name: "quit",
        aliases: &["q", "exit"],
        completion: CompletionKind::None,
        help: &[HelpEntry {
            order: 32,
            usage: "/quit | /q",
            description: "Exit the application",
        }],
    },
    CommandSpec {
        kind: CommandKind::Help,
        name: "help",
        aliases: &["?"],
        completion: CompletionKind::None,
        help: &[HelpEntry {
            order: 33,
            usage: "/help | /?",
            description: "Show this help",
        }],
    },
];

impl Command {
    /// Parse a slash-command from user input. Returns `None` if the input does
    /// not start with `/` or if the command name is not recognised (in which
    /// case the caller may choose to forward it to the AI as a normal message).
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim();
        if !input.starts_with('/') {
            return None;
        }

        let (cmd, args) = if let Some((cmd, rest)) = input[1..].split_once(char::is_whitespace) {
            (cmd, rest.trim().to_string())
        } else {
            (&input[1..], String::new())
        };

        COMMAND_SPECS
            .iter()
            .find(|spec| spec.matches(cmd))
            .map(|spec| spec.kind.command(args))
    }

    /// All canonical command names without the leading `/`.
    pub fn all_commands() -> impl Iterator<Item = &'static str> {
        COMMAND_SPECS.iter().map(|spec| spec.name)
    }

    /// Canonical command names followed by aliases in catalog order.
    fn completion_names() -> impl Iterator<Item = &'static str> {
        Self::all_commands().chain(
            COMMAND_SPECS
                .iter()
                .flat_map(|spec| spec.aliases.iter().copied()),
        )
    }

    /// Human-readable descriptions for the help text.
    pub fn descriptions() -> Vec<(&'static str, &'static str)> {
        let mut entries: Vec<_> = COMMAND_SPECS.iter().flat_map(|spec| spec.help).collect();
        entries.sort_by_key(|entry| entry.order);
        entries
            .into_iter()
            .map(|entry| (entry.usage, entry.description))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Completion engine
// ---------------------------------------------------------------------------

/// Snapshot of the current completion candidates and selection.
#[derive(Debug, Clone)]
pub struct CompletionState {
    /// Input text before the token being completed; accepting candidate `i`
    /// produces `prefix + candidates[i].value`.
    pub prefix: String,
    /// Candidates for the current token.
    pub candidates: Vec<CompletionCandidate>,
    /// Index of the currently-highlighted candidate.
    pub selected: usize,
    /// Whether the popup is visible (first Tab shows it).
    pub visible: bool,
    /// Scroll offset for the popup (how many items are scrolled off the top).
    pub scroll_offset: usize,
}

/// One completion choice. `label` is rendered in the popup while `value` is
/// inserted into the input, allowing descriptive diagnostic candidates without
/// putting their messages into the user's prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionCandidate {
    pub value: String,
    pub label: String,
}

impl CompletionCandidate {
    fn plain(value: String) -> Self {
        Self {
            label: value.clone(),
            value,
        }
    }

    fn labeled(value: String, label: String) -> Self {
        Self { value, label }
    }
}

impl CompletionState {
    fn new(prefix: String, candidates: Vec<String>) -> Option<Self> {
        Self::with_candidates(
            prefix,
            candidates
                .into_iter()
                .map(CompletionCandidate::plain)
                .collect(),
        )
    }

    fn with_candidates(prefix: String, candidates: Vec<CompletionCandidate>) -> Option<Self> {
        if candidates.is_empty() {
            return None;
        }
        Some(CompletionState {
            prefix,
            candidates,
            selected: 0,
            visible: true,
            scroll_offset: 0,
        })
    }

    /// The full input line that accepting candidate `i` produces.
    pub fn line(&self, i: usize) -> String {
        format!("{}{}", self.prefix, self.candidates[i].value)
    }
}

/// Stateless engine that computes tab-completion candidates from the current
/// input and the provider registry.
pub struct CompletionEngine;

impl CompletionEngine {
    /// Compute completion candidates from the current input line.
    ///
    /// Returns `None` when the input does not trigger completions (e.g. doesn't
    /// start with `/`) or when no candidates match.
    pub(crate) fn complete(
        tasks: &crate::tasks::TaskManager,
        input: &str,
        pm: &ProviderManager,
        skill_registry: &crate::skills::SkillRegistry,
    ) -> Option<CompletionState> {
        if !input.starts_with('/') {
            return None;
        }

        let text = &input[1..]; // strip leading '/'
        let parts: Vec<&str> = text.split_whitespace().collect();

        if parts.is_empty() || (parts.len() == 1 && !text.ends_with(char::is_whitespace)) {
            // Completing the command name itself.
            let typed = parts.first().copied().unwrap_or("");
            let candidates: Vec<String> = Command::completion_names()
                .filter(|c| c.starts_with(typed))
                .map(|c| format!("/{}", c))
                .collect();
            return CompletionState::new(String::new(), candidates);
        }

        let cmd = parts[0];
        let spec = COMMAND_SPECS.iter().find(|spec| spec.matches(cmd))?;
        match spec.completion {
            CompletionKind::None => None,
            CompletionKind::Model => Self::complete_model(text, cmd, pm),
            CompletionKind::Classifier => Self::complete_classifier(text, cmd, pm),
            CompletionKind::Compact => Self::complete_compact(text, cmd, pm),
            CompletionKind::Fixed(values) => Self::complete_subcommand(text, cmd, values),
            CompletionKind::Providers => Self::complete_providers(text, cmd, pm),
            CompletionKind::Skill => Self::complete_skill(text, cmd, skill_registry),
            CompletionKind::Terminal => Self::complete_terminal(tasks, text, cmd),
            CompletionKind::Permission => Self::complete_permission(text, cmd),
        }
    }

    fn complete_permission(text: &str, cmd: &str) -> Option<CompletionState> {
        let after_cmd = text[cmd.len()..].trim_start();
        let trailing_space = after_cmd.ends_with(char::is_whitespace);
        let parts = after_cmd.split_whitespace().collect::<Vec<_>>();

        if parts.is_empty() || (parts.len() == 1 && !trailing_space) {
            let typed = parts.first().copied().unwrap_or("");
            let candidates = PERMISSION_ACTIONS
                .iter()
                .chain(PERMISSION_BOOLEAN_SETTINGS)
                .filter(|candidate| candidate.starts_with(typed))
                .map(|candidate| (*candidate).to_string())
                .collect();
            return CompletionState::new(format!("/{cmd} "), candidates);
        }

        let action = parts[0];
        if matches!(action, "profile" | "profiles") {
            if parts.len() == 1 || (parts.len() == 2 && !trailing_space) {
                let typed = parts.get(1).copied().unwrap_or("");
                let candidates = PERMISSION_PROFILE_ACTIONS
                    .iter()
                    .filter(|candidate| candidate.starts_with(typed))
                    .map(|candidate| (*candidate).to_string())
                    .collect();
                return CompletionState::new(format!("/{cmd} profile "), candidates);
            }
            return None;
        }

        if action == "mode" {
            let typed = parts
                .get(1)
                .copied()
                .filter(|_| !trailing_space)
                .unwrap_or("");
            if parts.len() > 2 || (parts.len() == 2 && trailing_space) {
                return None;
            }
            let candidates = crate::security::SandboxMode::VALUES
                .iter()
                .filter(|candidate| candidate.starts_with(typed))
                .map(|candidate| (*candidate).to_string())
                .collect();
            return CompletionState::new(format!("/{cmd} mode "), candidates);
        }

        if PERMISSION_BOOLEAN_SETTINGS.contains(&action) {
            let typed = parts
                .get(1)
                .copied()
                .filter(|_| !trailing_space)
                .unwrap_or("");
            if parts.len() > 2 || (parts.len() == 2 && trailing_space) {
                return None;
            }
            let candidates = ["on", "off"]
                .into_iter()
                .filter(|candidate| candidate.starts_with(typed))
                .map(str::to_string)
                .collect();
            return CompletionState::new(format!("/{cmd} {action} "), candidates);
        }

        if matches!(action, "add" | "remove") {
            if parts.len() == 1 || (parts.len() == 2 && !trailing_space) {
                let typed = parts.get(1).copied().unwrap_or("");
                let candidates = PERMISSION_COLLECTION_KINDS
                    .iter()
                    .filter(|candidate| candidate.starts_with(typed))
                    .map(|candidate| (*candidate).to_string())
                    .collect();
                return CompletionState::new(format!("/{cmd} {action} "), candidates);
            }

            let kind = parts[1];
            if !PERMISSION_COLLECTION_KINDS.contains(&kind) || kind == "deny-env" {
                return None;
            }
            let value = parts
                .get(2)
                .copied()
                .filter(|_| !trailing_space)
                .unwrap_or("");
            if parts.len() > 3 || (parts.len() == 3 && trailing_space) {
                return None;
            }
            return CompletionState::new(
                format!("/{cmd} {action} {kind} "),
                list_path_candidates(value),
            );
        }

        None
    }

    /// Complete a `/terminal` task id from all running tasks. Each candidate is
    /// `"<id>  <name>"`; the id is the first token so it still parses when
    /// accepted with the name appended.
    fn complete_terminal(
        tasks: &crate::tasks::TaskManager,
        text: &str,
        cmd: &str,
    ) -> Option<CompletionState> {
        let after_cmd = text[cmd.len()..].trim_start();
        let prefix = format!("/{} ", cmd);
        let mut candidates = vec!["clear".to_string()];
        candidates.extend(
            tasks
                .snapshot_all()
                .iter()
                .filter(|t| t.status == crate::tasks::TaskStatus::Running)
                .map(|t| format!("{}  {}", t.id, t.name)),
        );
        candidates.retain(|candidate| candidate.starts_with(after_cmd));
        CompletionState::new(prefix, candidates)
    }

    /// Complete an `@` reference from current diagnostics and local paths.
    pub(crate) fn complete_reference(
        content: &str,
        diagnostics: &[Diagnostic],
    ) -> Option<CompletionState> {
        let (prefix, partial) = active_at_token(content)?;
        let mut candidates = diagnostic_candidates(diagnostics)
            .into_iter()
            .filter(|candidate| candidate.value.starts_with(&partial))
            .collect::<Vec<_>>();
        candidates.extend(
            list_path_candidates(&partial)
                .into_iter()
                .map(CompletionCandidate::plain),
        );
        candidates.truncate(MAX_COMPLETION_CANDIDATES);
        CompletionState::with_candidates(prefix, candidates)
    }

    /// Complete a `!command` line, shell-style: the first word completes
    /// against the executables on `PATH` (or as a path when it contains `/`),
    /// later words complete as file paths.
    pub(crate) fn complete_bang(content: &str) -> Option<CompletionState> {
        let after = content.strip_prefix('!')?;
        let token_start = after.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
        let token = &after[token_start..];
        let prefix = format!("!{}", &after[..token_start]);
        let completing_command = token_start == 0;

        let candidates = if completing_command && !token.contains('/') {
            if token.is_empty() {
                // A bare `!` would list every command on PATH — pure noise.
                return None;
            }
            path_executables()
                .iter()
                .filter(|c| c.starts_with(token))
                .take(50)
                .cloned()
                .collect()
        } else {
            list_path_candidates(token)
        };
        CompletionState::new(prefix, candidates)
    }

    /// Complete a fixed set of subcommands for `cmd`.
    fn complete_subcommand(text: &str, cmd: &str, subcommands: &[&str]) -> Option<CompletionState> {
        let after_cmd = text[cmd.len()..].trim_start();
        let prefix = format!("/{} ", cmd);
        let candidates: Vec<String> = subcommands
            .iter()
            .filter(|s| s.starts_with(after_cmd))
            .map(|s| s.to_string())
            .collect();
        CompletionState::new(prefix, candidates)
    }

    /// Complete `/providers <subcommand> [provider]`: the subcommand comes
    /// from a fixed set, and after `refresh` the provider name is completed
    /// from the configured providers.
    fn complete_providers(text: &str, cmd: &str, pm: &ProviderManager) -> Option<CompletionState> {
        let after_cmd = text[cmd.len()..].trim_start();
        let trailing_space = after_cmd.ends_with(char::is_whitespace);
        let parts = after_cmd.split_whitespace().collect::<Vec<_>>();

        // Completing the subcommand token.
        if parts.is_empty() || (parts.len() == 1 && !trailing_space) {
            let typed = parts.first().copied().unwrap_or("");
            let candidates: Vec<String> = PROVIDERS_SUBCOMMANDS
                .iter()
                .filter(|s| s.starts_with(typed))
                .map(|s| (*s).to_string())
                .collect();
            return CompletionState::new(format!("/{cmd} "), candidates);
        }

        // After `refresh`, complete the provider name.
        if parts[0] == "refresh" {
            let typed = parts
                .get(1)
                .copied()
                .filter(|_| !trailing_space)
                .unwrap_or("");
            if parts.len() > 2 || (parts.len() == 2 && trailing_space) {
                return None;
            }
            let candidates: Vec<String> = pm
                .provider_names()
                .iter()
                .filter(|p| p.starts_with(typed))
                .map(|p| p.to_string())
                .collect();
            return CompletionState::new(format!("/{cmd} refresh "), candidates);
        }

        None
    }

    fn complete_model(text: &str, cmd: &str, pm: &ProviderManager) -> Option<CompletionState> {
        let after_cmd = text[cmd.len()..].trim_start();
        // Everything before the argument token stays in the input untouched.
        let prefix = format!("/{} ", cmd);

        // Nothing typed yet after /model — show all models from all providers.
        if after_cmd.is_empty() {
            let mut models: Vec<String> = Vec::new();
            for prov in pm.provider_names() {
                for model in pm.models_for(prov) {
                    models.push(format!("{}/{}", prov, model));
                }
            }
            return CompletionState::new(prefix, models);
        }

        // User typed something after /model. Could be "openai" or "openai/gpt-4o".
        if let Some((prov, partial_model)) = after_cmd.split_once('/') {
            // Already past the / — complete model names.
            let candidates: Vec<String> = pm
                .models_for(prov)
                .iter()
                .filter(|m| m.starts_with(partial_model))
                .map(|m| format!("{}/{}", prov, m))
                .collect();
            return CompletionState::new(prefix, candidates);
        }

        // User is typing a provider name (no '/' yet).
        let providers: Vec<String> = pm
            .provider_names()
            .iter()
            .filter(|p| p.starts_with(after_cmd))
            .map(|p| format!("{}/", p))
            .collect();
        CompletionState::new(prefix, providers)
    }

    fn complete_classifier(text: &str, cmd: &str, pm: &ProviderManager) -> Option<CompletionState> {
        let after_cmd = text[cmd.len()..].trim_start();
        if after_cmd.split_whitespace().count() > 1 || after_cmd.ends_with(char::is_whitespace) {
            return None;
        }

        let mut candidates = ["show", "current", "default", "logprobs"]
            .into_iter()
            .filter(|candidate| candidate.starts_with(after_cmd))
            .map(str::to_string)
            .collect::<Vec<_>>();
        if let Some(state) = Self::complete_model(text, cmd, pm) {
            candidates.extend(
                state
                    .candidates
                    .into_iter()
                    .map(|candidate| candidate.value),
            );
        }
        CompletionState::new(format!("/{cmd} "), candidates)
    }

    fn complete_compact(text: &str, cmd: &str, pm: &ProviderManager) -> Option<CompletionState> {
        let after_cmd = text[cmd.len()..].trim_start();
        let trailing_space = after_cmd.ends_with(char::is_whitespace);
        let parts = after_cmd.split_whitespace().collect::<Vec<_>>();
        if parts.is_empty() || (parts.len() == 1 && !trailing_space) {
            let typed = parts.first().copied().unwrap_or("");
            return CompletionState::new(
                format!("/{cmd} "),
                ["show", "set"]
                    .into_iter()
                    .filter(|value| value.starts_with(typed))
                    .map(str::to_string)
                    .collect(),
            );
        }
        if parts.first() != Some(&"set") {
            return None;
        }
        if parts.len() == 1 || (parts.len() == 2 && !trailing_space) {
            let typed = parts.get(1).copied().unwrap_or("");
            return CompletionState::new(
                format!("/{cmd} set "),
                ["model", "tokens", "keep"]
                    .into_iter()
                    .filter(|value| value.starts_with(typed))
                    .map(str::to_string)
                    .collect(),
            );
        }
        let setting = parts[1];
        let typed = parts
            .get(2)
            .copied()
            .filter(|_| !trailing_space)
            .unwrap_or("");
        if parts.len() > 3 || (parts.len() == 3 && trailing_space) {
            return None;
        }
        let mut candidates = match setting {
            "model" => vec!["current".to_string(), "default".to_string()],
            "tokens" => vec!["off".to_string(), "default".to_string()],
            "keep" => vec!["default".to_string()],
            _ => return None,
        };
        if setting == "model" {
            for provider in pm.provider_names() {
                for model in pm.models_for(provider) {
                    candidates.push(format!("{provider}/{model}"));
                }
            }
        }
        candidates.retain(|value| value.starts_with(typed));
        CompletionState::new(format!("/{cmd} set {setting} "), candidates)
    }

    fn complete_skill(
        text: &str,
        cmd: &str,
        reg: &crate::skills::SkillRegistry,
    ) -> Option<CompletionState> {
        let after_cmd = text[cmd.len()..].trim_start();
        let prefix = format!("/{} ", cmd);
        let builtins = ["list", "off", "manage"];
        if after_cmd.is_empty() {
            let mut candidates: Vec<String> = builtins.iter().map(|s| s.to_string()).collect();
            for name in reg.names() {
                candidates.push(name.clone());
            }
            return CompletionState::new(prefix, candidates);
        }
        let mut candidates: Vec<String> = builtins
            .iter()
            .filter(|s| s.starts_with(after_cmd))
            .map(|s| s.to_string())
            .collect();
        for name in reg.names() {
            if name.starts_with(after_cmd) {
                candidates.push(name.clone());
            }
        }
        CompletionState::new(prefix, candidates)
    }
}

// ---------------------------------------------------------------------------
// `@file` reference completion + expansion
// ---------------------------------------------------------------------------

/// If the whitespace-delimited token at the end of `content` is an `@file`
/// reference, return `(prefix_including_@, partial_path_after_@)`. The prefix
/// is everything up to and including the `@`, so `prefix + candidate`
/// reconstructs the whole input line.
fn active_at_token(content: &str) -> Option<(String, String)> {
    let token_start = content
        .rfind(char::is_whitespace)
        .map(|i| i + 1)
        .unwrap_or(0);
    let token = &content[token_start..];
    let partial = token.strip_prefix('@')?;
    let prefix = format!("{}@", &content[..token_start]);
    Some((prefix, partial.to_string()))
}

/// Directories skipped when the user hasn't started typing a name — they are
/// large and rarely the intended reference.
const NOISE_DIRS: &[&str] = &["target", "node_modules", ".git"];
const MAX_COMPLETION_CANDIDATES: usize = 50;
const MAX_REFERENCED_DIAGNOSTICS: usize = 100;

fn diagnostic_candidates(diagnostics: &[Diagnostic]) -> Vec<CompletionCandidate> {
    if diagnostics.is_empty() {
        return Vec::new();
    }

    let mut candidates = vec![CompletionCandidate::labeled(
        "diagnostics".to_string(),
        format!("All diagnostics ({})", diagnostics.len()),
    )];
    for (value, severity, label) in [
        ("errors", Severity::Error, "Errors"),
        ("warnings", Severity::Warning, "Warnings"),
        ("lints", Severity::Lint, "Lints"),
    ] {
        let count = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == severity)
            .count();
        if count > 0 {
            candidates.push(CompletionCandidate::labeled(
                value.to_string(),
                format!("{label} ({count})"),
            ));
        }
    }

    let mut sorted = diagnostics.iter().collect::<Vec<_>>();
    sorted.sort_by(|a, b| compare_diagnostics(a, b));
    let mut seen_locations = std::collections::HashSet::new();
    for diagnostic in sorted {
        let value = diagnostic_reference(diagnostic);
        if !seen_locations.insert(value.clone()) {
            continue;
        }
        let icon = match diagnostic.severity {
            Severity::Error => "E",
            Severity::Warning => "W",
            Severity::Lint => "L",
            Severity::Info => "I",
        };
        candidates.push(CompletionCandidate::labeled(
            value,
            format!(
                "{icon} {} — {}",
                diagnostic_location(diagnostic),
                diagnostic.message
            ),
        ));
    }
    candidates
}

fn diagnostic_location(diagnostic: &Diagnostic) -> String {
    let mut location = diagnostic.file.clone();
    if diagnostic.line > 0 {
        location.push_str(&format!(":{}", diagnostic.line));
        if let Some(col) = diagnostic.col {
            location.push_str(&format!(":{col}"));
        }
    }
    location
}

fn diagnostic_reference(diagnostic: &Diagnostic) -> String {
    format!("diagnostic:{}", diagnostic_location(diagnostic))
}

fn compare_diagnostics(a: &Diagnostic, b: &Diagnostic) -> std::cmp::Ordering {
    a.severity
        .cmp(&b.severity)
        .then_with(|| a.file.cmp(&b.file))
        .then_with(|| a.line.cmp(&b.line))
        .then_with(|| a.col.cmp(&b.col))
        .then_with(|| a.code.cmp(&b.code))
        .then_with(|| a.message.cmp(&b.message))
}

/// The user's home directory, from the environment (`HOME`, or `USERPROFILE`
/// on Windows).
fn home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(Into::into)
}

/// Expand a leading `~/` to the home directory. Any other path (including
/// `~user/` forms) is returned unchanged.
fn expand_tilde(path: &str) -> String {
    match (path.strip_prefix("~/"), home_dir()) {
        (Some(rest), Some(home)) => format!("{}/{rest}", home.to_string_lossy()),
        _ => path.to_string(),
    }
}

/// List path candidates for a (possibly partial) path, shell-completion style:
/// only the directory named by the partial is read (one level), entries are
/// filtered by the trailing name prefix, directories sort first and gain a
/// trailing `/` so completion can descend into them. A leading `~/` is
/// expanded for the directory read but kept verbatim in the candidates.
fn list_path_candidates(partial: &str) -> Vec<String> {
    const MAX_CANDIDATES: usize = 50;

    // A bare `~` can only become the home directory.
    if partial == "~" {
        return vec!["~/".to_string()];
    }
    let (dir_part, name_prefix) = match partial.rfind('/') {
        Some(i) => (&partial[..=i], &partial[i + 1..]),
        None => ("", partial),
    };
    let read_path = if dir_part.is_empty() {
        ".".to_string()
    } else {
        expand_tilde(dir_part)
    };
    let Ok(entries) = std::fs::read_dir(&read_path) else {
        return Vec::new();
    };

    let mut out: Vec<(bool, String)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // Hidden entries only when the user explicitly typed a leading dot.
        if name.starts_with('.') && !name_prefix.starts_with('.') {
            continue;
        }
        if !name.starts_with(name_prefix) {
            continue;
        }
        if NOISE_DIRS.contains(&name.as_str()) && name_prefix.is_empty() {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let mut candidate = format!("{dir_part}{name}");
        if is_dir {
            candidate.push('/');
        }
        out.push((is_dir, candidate));
        if out.len() >= MAX_CANDIDATES {
            break;
        }
    }
    // Directories first, then alphabetical.
    out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    out.into_iter().map(|(_, candidate)| candidate).collect()
}

/// Executable names found on `PATH`, sorted and deduplicated. Scanned once per
/// process (lazily, on the first `!` completion) — PATH changes mid-session are
/// rare enough not to matter.
fn path_executables() -> &'static [String] {
    static CMDS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    CMDS.get_or_init(|| {
        let mut names = std::collections::BTreeSet::new();
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if is_executable(&entry) {
                        names.insert(entry.file_name().to_string_lossy().to_string());
                    }
                }
            }
        }
        names.into_iter().collect()
    })
}

/// Whether a directory entry is an executable program. Follows symlinks (e.g.
/// Homebrew's bin directory is almost entirely symlinks).
#[cfg(unix)]
fn is_executable(entry: &std::fs::DirEntry) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(entry.path())
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(windows)]
fn is_executable(entry: &std::fs::DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
    ["exe", "cmd", "bat", "com", "ps1"]
        .iter()
        .any(|ext| name.ends_with(&format!(".{ext}")))
}

/// Keep local image attachments bounded: base64 and session JSON add roughly
/// another third on top of the raw bytes.
pub(crate) const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
pub(crate) const MAX_IMAGES_PER_MESSAGE: usize = 20;

pub(crate) fn image_content_from_bytes(bytes: &[u8]) -> Result<InputImageContent, String> {
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(format!(
            "image is {} bytes; limit is {MAX_IMAGE_BYTES}",
            bytes.len()
        ));
    }
    let kind = detect_image(bytes).ok_or_else(|| "image encoding is not supported".to_string())?;
    if kind == ImageKind::Gif && gif_frame_count(bytes).unwrap_or(2) != 1 {
        return Err("animated or malformed GIF files are not supported".to_string());
    }
    Ok(InputImageContent {
        detail: ImageDetail::Auto,
        file_id: None,
        image_url: Some(format!(
            "data:{};base64,{}",
            kind.mime_type(),
            BASE64.encode(bytes)
        )),
    })
}

pub(crate) fn limit_image_attachments(images: &mut Vec<InputImageContent>) -> usize {
    let original_len = images.len();
    let mut total_bytes = 0u64;
    let mut kept = Vec::with_capacity(original_len.min(MAX_IMAGES_PER_MESSAGE));

    for image in images.drain(..) {
        let bytes = image
            .image_url
            .as_deref()
            .and_then(data_url_decoded_len)
            .unwrap_or_default();
        if kept.len() >= MAX_IMAGES_PER_MESSAGE
            || total_bytes.saturating_add(bytes) > MAX_TOTAL_IMAGE_BYTES
        {
            continue;
        }
        total_bytes += bytes;
        kept.push(image);
    }
    *images = kept;
    original_len - images.len()
}

fn data_url_decoded_len(url: &str) -> Option<u64> {
    let encoded = url.split_once(',')?.1;
    let padding = encoded
        .bytes()
        .rev()
        .take_while(|byte| *byte == b'=')
        .count();
    let decoded = encoded.len().checked_div(4)?.checked_mul(3)?;
    u64::try_from(decoded.checked_sub(padding)?).ok()
}

#[derive(Debug, Default)]
pub(crate) struct ExpandedReferences {
    pub text: String,
    pub images: Vec<InputImageContent>,
    pub notices: Vec<String>,
}

fn reference_tails(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices('@').filter_map(|(index, _)| {
        let starts_token = index == 0
            || text[..index]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        starts_token.then_some(&text[index + 1..])
    })
}

fn quoted_reference(tail: &str) -> Option<&str> {
    let quote = tail.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let quoted = &tail[quote.len_utf8()..];
    let end = quoted.find(quote)?;
    Some(&quoted[..end])
}

async fn resolve_file_reference(tail: &str) -> Option<(String, String, std::fs::Metadata)> {
    let candidates = if let Some(quoted) = quoted_reference(tail) {
        vec![quoted]
    } else {
        let mut ends = tail
            .char_indices()
            .filter_map(|(index, c)| c.is_whitespace().then_some(index))
            .collect::<Vec<_>>();
        ends.push(tail.len());
        ends.into_iter()
            .rev()
            .map(|end| tail[..end].trim_end())
            .filter(|candidate| !candidate.is_empty())
            .collect()
    };

    for path in candidates {
        let fs_path = expand_tilde(path);
        if let Ok(meta) = tokio::fs::metadata(&fs_path).await
            && meta.is_file()
        {
            return Some((path.to_string(), fs_path, meta));
        }
    }
    None
}

/// Expand diagnostic and local-path references in a sent message. Diagnostic
/// references use the latest already-collected snapshot; they never run a
/// checker while the user is sending a message. Supported images are retained
/// in session history and filtered at request time when vision is off, while
/// other files are passed as path-only references.
pub(crate) async fn expand_references(
    text: &str,
    diagnostics: Option<&[Diagnostic]>,
) -> ExpandedReferences {
    let mut seen_paths = std::collections::HashSet::new();
    let mut seen_diagnostic_references = std::collections::HashSet::new();
    let mut referenced_diagnostics: std::collections::HashSet<Diagnostic> =
        std::collections::HashSet::new();
    let mut references = String::new();
    let mut images = Vec::new();
    let mut notices = Vec::new();
    let mut total_image_bytes = 0u64;

    for tail in reference_tails(text) {
        let reference = tail.split_whitespace().next().unwrap_or_default();
        if reference.is_empty() {
            continue;
        }
        if is_diagnostic_reference(reference) {
            if !seen_diagnostic_references.insert(reference) {
                continue;
            }
            let Some(snapshot) = diagnostics else {
                notices.push(format!(
                    "could not resolve @{reference}: diagnostics are not ready"
                ));
                continue;
            };
            let matches = matching_diagnostics(reference, snapshot);
            if matches.is_empty() {
                notices.push(format!(
                    "could not resolve @{reference}: no matching current diagnostics"
                ));
            } else {
                referenced_diagnostics.extend(matches.into_iter().cloned());
            }
            continue;
        }

        let Some((path, fs_path, meta)) = resolve_file_reference(tail).await else {
            notices.push(format!(
                "could not resolve @{reference}: local file does not exist"
            ));
            continue;
        };
        if !seen_paths.insert(path.clone()) {
            continue;
        }

        let Ok(mut file) = tokio::fs::File::open(&fs_path).await else {
            continue;
        };
        let mut header = [0u8; 12];
        let Ok(header_len) = file.read(&mut header).await else {
            continue;
        };

        if let Some(kind) = detect_image(&header[..header_len]) {
            if images.len() >= MAX_IMAGES_PER_MESSAGE {
                notices.push(format!(
                    "skipped image @{path}: at most {MAX_IMAGES_PER_MESSAGE} images may be attached to one message"
                ));
                continue;
            }
            if meta.len() > MAX_IMAGE_BYTES {
                notices.push(format!(
                    "skipped image @{path}: file size is {} bytes; limit is {MAX_IMAGE_BYTES}",
                    meta.len()
                ));
                continue;
            }
            if total_image_bytes.saturating_add(meta.len()) > MAX_TOTAL_IMAGE_BYTES {
                notices.push(format!(
                    "skipped image @{path}: total image size per message is limited to {MAX_TOTAL_IMAGE_BYTES} bytes"
                ));
                continue;
            }
            let Ok(bytes) = tokio::fs::read(&fs_path).await else {
                continue;
            };
            if kind == ImageKind::Gif && gif_frame_count(&bytes).unwrap_or(2) != 1 {
                notices.push(format!(
                    "skipped image @{path}: animated or malformed GIF files are not supported"
                ));
                continue;
            }
            images.push(
                image_content_from_bytes(&bytes)
                    .expect("validated supported image must produce image content"),
            );
            total_image_bytes += meta.len();
            continue;
        }

        references.push_str(&format!(
            "\n\nReferenced local file path (content not included): {fs_path}"
        ));
    }

    if !referenced_diagnostics.is_empty() {
        let mut diagnostics = referenced_diagnostics.into_iter().collect::<Vec<_>>();
        diagnostics.sort_by(compare_diagnostics);
        let omitted = diagnostics.len().saturating_sub(MAX_REFERENCED_DIAGNOSTICS);
        diagnostics.truncate(MAX_REFERENCED_DIAGNOSTICS);
        references.push_str("\n\nReferenced current diagnostics:");
        for diagnostic in diagnostics {
            references.push_str(&format!("\n- {}", diagnostic.render()));
        }
        if omitted > 0 {
            references.push_str(&format!("\n- … {omitted} more diagnostics omitted"));
            notices.push(format!(
                "diagnostic references were limited to {MAX_REFERENCED_DIAGNOSTICS} entries"
            ));
        }
    }

    ExpandedReferences {
        text: if references.is_empty() {
            text.to_string()
        } else {
            format!("{text}{references}")
        },
        images,
        notices,
    }
}

fn is_diagnostic_reference(reference: &str) -> bool {
    matches!(reference, "diagnostics" | "errors" | "warnings" | "lints")
        || reference.starts_with("diagnostic:")
}

fn matching_diagnostics<'a>(reference: &str, diagnostics: &'a [Diagnostic]) -> Vec<&'a Diagnostic> {
    diagnostics
        .iter()
        .filter(|diagnostic| match reference {
            "diagnostics" => true,
            "errors" => diagnostic.severity == Severity::Error,
            "warnings" => diagnostic.severity == Severity::Warning,
            "lints" => diagnostic.severity == Severity::Lint,
            _ => diagnostic_reference(diagnostic) == reference,
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageKind {
    Png,
    Jpeg,
    Webp,
    Gif,
}

impl ImageKind {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Gif => "gif",
        }
    }

    fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
        }
    }
}

pub(crate) fn detect_image(bytes: &[u8]) -> Option<ImageKind> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageKind::Png)
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some(ImageKind::Jpeg)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageKind::Webp)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageKind::Gif)
    } else {
        None
    }
}

/// Parse enough of a GIF stream to count image-descriptor blocks without
/// mistaking compressed payload bytes for frames.
fn gif_frame_count(bytes: &[u8]) -> Option<usize> {
    if detect_image(bytes) != Some(ImageKind::Gif) || bytes.len() < 13 {
        return None;
    }
    let mut pos: usize = 13;
    let packed = bytes[10];
    if packed & 0x80 != 0 {
        pos = pos.checked_add(3 * (1usize << ((packed & 0x07) + 1)))?;
    }
    let mut frames = 0;
    while pos < bytes.len() {
        match bytes[pos] {
            0x2c => {
                frames += 1;
                pos = pos.checked_add(10)?;
                let local_packed = *bytes.get(pos - 1)?;
                if local_packed & 0x80 != 0 {
                    pos = pos.checked_add(3 * (1usize << ((local_packed & 0x07) + 1)))?;
                }
                pos = pos.checked_add(1)?;
                skip_gif_sub_blocks(bytes, &mut pos)?;
            }
            0x21 => {
                pos = pos.checked_add(2)?;
                skip_gif_sub_blocks(bytes, &mut pos)?;
            }
            0x3b => return Some(frames),
            _ => return None,
        }
    }
    None
}

fn skip_gif_sub_blocks(bytes: &[u8], pos: &mut usize) -> Option<()> {
    loop {
        let size = usize::from(*bytes.get(*pos)?);
        *pos = pos.checked_add(1)?;
        if size == 0 {
            return Some(());
        }
        *pos = pos.checked_add(size)?;
        if *pos > bytes.len() {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostic(
        file: &str,
        line: u32,
        col: Option<u32>,
        severity: Severity,
        message: &str,
    ) -> Diagnostic {
        Diagnostic {
            file: file.to_string(),
            line,
            col,
            severity,
            code: None,
            message: message.to_string(),
        }
    }

    #[test]
    fn thinking_command_is_parsed_and_off_is_not_a_level() {
        assert!(matches!(
            Command::parse("/thinking high"),
            Some(Command::Thinking(level)) if level == "high"
        ));
        assert!(Command::all_commands().any(|name| name == "thinking"));
        assert_eq!(crate::thinking::ThinkingLevel::parse("off"), None);

        let state = CompletionEngine::complete_subcommand(
            "thinking h",
            "thinking",
            crate::thinking::ThinkingLevel::COMPLETIONS,
        )
        .expect("thinking level completion");
        assert_eq!(state.candidates[0].value, "high");
    }

    #[test]
    fn keep_retry_command_parses_its_mode() {
        assert_eq!(
            Command::parse("/keepretry fixed 5s"),
            Some(Command::KeepRetry("fixed 5s".to_string()))
        );
        assert!(Command::all_commands().any(|name| name == "keepretry"));
    }

    #[test]
    fn theme_command_parses_and_completes() {
        assert_eq!(
            Command::parse("/theme light"),
            Some(Command::Theme("light".into()))
        );
        assert_eq!(
            Command::parse("/theme"),
            Some(Command::Theme(String::new()))
        );
        let spec = COMMAND_SPECS.iter().find(|s| s.name == "theme").unwrap();
        let CompletionKind::Fixed(values) = spec.completion else {
            panic!("fixed completion")
        };
        assert_eq!(values, &["auto", "light", "dark"]);
        let state = CompletionEngine::complete_subcommand("theme l", "theme", values).unwrap();
        assert_eq!(state.candidates[0].value, "light");
    }

    #[test]
    fn select_command_parses_and_completes_explicit_states() {
        assert_eq!(
            Command::parse("/select on"),
            Some(Command::Select("on".to_string()))
        );

        let state = CompletionEngine::complete_subcommand("select o", "select", &["on", "off"])
            .expect("selection state completion");
        assert_eq!(
            state
                .candidates
                .iter()
                .map(|candidate| candidate.value.as_str())
                .collect::<Vec<_>>(),
            ["on", "off"]
        );
    }

    #[test]
    fn command_catalog_preserves_names_aliases_and_argument_parsing() {
        let expected_names = [
            "theme",
            "model",
            "new",
            "providers",
            "session",
            "title",
            "usage",
            "rewind",
            "mode",
            "classifier",
            "init",
            "todo",
            "memory",
            "skill",
            "mcp",
            "diagnostics",
            "plan",
            "terminal",
            "compact",
            "thinking",
            "keepretry",
            "vision",
            "select",
            "permission",
            "clear",
            "quit",
            "help",
        ];
        assert_eq!(Command::all_commands().collect::<Vec<_>>(), expected_names);

        for spec in COMMAND_SPECS {
            for name in std::iter::once(spec.name).chain(spec.aliases.iter().copied()) {
                let input = format!("  /{name}   test argument  ");
                assert_eq!(
                    Command::parse(&input),
                    Some(spec.kind.command("test argument".to_string())),
                    "failed to parse /{name}"
                );
            }
        }
    }

    #[test]
    fn session_graph_and_dream_history_parse_and_complete() {
        assert_eq!(
            Command::parse("/session graph"),
            Some(Command::Session("graph".into()))
        );
        assert_eq!(Command::parse("/s"), Some(Command::Session(String::new())));
        assert_eq!(
            Command::parse("/memory dream history session"),
            Some(Command::Memory("dream history session".into()))
        );
        let memory = COMMAND_SPECS
            .iter()
            .find(|spec| spec.name == "memory")
            .unwrap();
        let CompletionKind::Fixed(values) = memory.completion else {
            panic!("memory completion")
        };
        let completed =
            CompletionEngine::complete_subcommand("memory dream h", "memory", values).unwrap();
        assert!(
            completed
                .candidates
                .iter()
                .any(|candidate| candidate.value == "dream history")
        );
    }

    #[test]
    fn unknown_slash_commands_still_fall_through() {
        assert_eq!(Command::parse("/not-a-programmer-command value"), None);
        assert_eq!(Command::parse("not a slash command"), None);
        assert_eq!(Command::parse("/"), None);
    }

    #[test]
    fn plural_command_aliases_are_not_accepted() {
        assert_eq!(Command::parse("/todos"), None);
        assert_eq!(Command::parse("/skills"), None);
        assert!(!Command::completion_names().any(|name| name == "todos" || name == "skills"));
    }

    #[test]
    fn command_catalog_preserves_help_order_and_text() {
        let expected = vec![
            (
                "/model [provider/model]",
                "Open the searchable model picker, or switch directly",
            ),
            (
                "/mode <manual|auto|plan|yolo>",
                "Set work mode (or cycle with Ctrl+T)",
            ),
            (
                "/classifier [show | provider/model | current | default | logprobs <0-20|default>]",
                "Set/show the Auto-mode classifier settings",
            ),
            (
                "/init",
                "Explore the project, write PROGRAMMER.md, set up diagnostics",
            ),
            ("/plan approve", "Approve the current plan (Plan mode)"),
            ("/plan cancel", "Cancel plan and return to Auto mode"),
            (
                "/skill <name|list|off>",
                "Activate, list, or clear agent skills",
            ),
            ("/skill manage", "Open the skills management panel"),
            ("/mcp show", "List configured MCP servers and their status"),
            ("/mcp manage", "Open the MCP server management panel"),
            (
                "/diagnostics manage",
                "Open the project diagnostics management panel",
            ),
            (
                "/diagnostics update",
                "Re-run configured checkers and refresh current diagnostics",
            ),
            ("/terminal [id]", "Open the terminal viewer for a task"),
            (
                "/terminal clear",
                "Clear completed, failed, and killed tasks",
            ),
            (
                "/compact [show | set model|tokens|keep ...]",
                "Summarize older history to shrink the model's context",
            ),
            (
                "/thinking [auto|none|minimal|low|medium|high|xhigh]",
                "Set/show reasoning effort for chat and compaction",
            ),
            (
                "/keepretry [exponential | fixed <duration>]",
                "Retry the previous model request until success; Esc cancels",
            ),
            (
                "/vision <on|off> [global|session]",
                "Control image attachments for this session or globally",
            ),
            (
                "/select [on|off]",
                "Toggle native terminal text selection and copying",
            ),
            (
                "/permission show | manage",
                "Show security status or open the profile management panel",
            ),
            (
                "/permission profile <list|use|create|rename|delete>",
                "List, switch, or manage named security profiles",
            ),
            (
                "/permission mode <restricted|network|off> | <setting> <on|off>",
                "Configure the active profile mode, settings, paths, and environment",
            ),
            ("/todo | /t", "Open the todo list panel"),
            ("/new | /n", "Start a new session (saves current)"),
            (
                "/providers show",
                "List all configured providers and models",
            ),
            ("/providers manage", "Open the provider management panel"),
            (
                "/providers refresh [provider]",
                "Refetch auto-discovered provider models",
            ),
            (
                "/session [graph] | /s",
                "Show session info or cross-session activity graph",
            ),
            (
                "/title [text]",
                "Regenerate the session title, or set it manually",
            ),
            ("/usage", "Show token usage for the current session"),
            (
                "/rewind",
                "Restore conversation and built-in file edits to a user prompt",
            ),
            (
                "/clear | /c",
                "Delete this session; reset chat, todos, images, and diagnostics",
            ),
            ("/quit | /q", "Exit the application"),
            ("/help | /?", "Show this help"),
            (
                "/memory <list|recall|remember|update|forget|dream|on|off>",
                "Inspect, consolidate, or manage persistent memory",
            ),
            (
                "/theme [auto|light|dark]",
                "Show or persist the UI theme (auto follows terminal background)",
            ),
        ];
        assert_eq!(Command::descriptions(), expected);
    }

    #[test]
    fn command_catalog_has_unique_names_aliases_and_help_order() {
        let mut names = std::collections::HashSet::new();
        let mut help_orders = std::collections::HashSet::new();

        for spec in COMMAND_SPECS {
            assert!(
                names.insert(spec.name),
                "duplicate command name: {}",
                spec.name
            );
            for alias in spec.aliases {
                assert!(names.insert(*alias), "duplicate command alias: {alias}");
            }
            assert!(!spec.help.is_empty(), "{} has no help entry", spec.name);
            for entry in spec.help {
                assert!(
                    help_orders.insert(entry.order),
                    "duplicate help order: {}",
                    entry.order
                );
            }
        }

        assert_eq!(help_orders.len(), Command::descriptions().len());
        assert_eq!(
            help_orders.iter().copied().max().map(usize::from),
            Some(help_orders.len() - 1)
        );
    }

    #[test]
    fn catalog_drives_fixed_and_alias_completions() {
        let providers = COMMAND_SPECS
            .iter()
            .find(|spec| spec.name == "providers")
            .expect("providers spec");
        assert!(providers.matches("providers"));
        assert!(!providers.matches("provider"));
        assert!(matches!(providers.completion, CompletionKind::Providers));
        let provider_manager = ProviderManager::from_config(&crate::ProgrammerConfig::default());
        let state =
            CompletionEngine::complete_providers("providers m", "providers", &provider_manager)
                .expect("providers completion");
        assert_eq!(state.prefix, "/providers ");
        assert_eq!(state.candidates[0].value, "manage");
        let state = CompletionEngine::complete_providers(
            "providers refresh o",
            "providers",
            &provider_manager,
        )
        .expect("providers refresh completion");
        assert_eq!(state.prefix, "/providers refresh ");
        assert_eq!(state.candidates[0].value, "openai");

        let mode = COMMAND_SPECS
            .iter()
            .find(|spec| spec.name == "mode")
            .expect("mode spec");
        let CompletionKind::Fixed(values) = mode.completion else {
            panic!("mode should use fixed completions");
        };
        assert_eq!(values, &["manual", "auto", "plan", "yolo"]);
        let state = CompletionEngine::complete_subcommand("mode p", "mode", values)
            .expect("mode plan completion");
        assert_eq!(state.candidates[0].value, "plan");

        let classifier = COMMAND_SPECS
            .iter()
            .find(|spec| spec.name == "classifier")
            .expect("classifier spec");
        assert!(matches!(classifier.completion, CompletionKind::Classifier));
        let state = CompletionEngine::complete_classifier(
            "classifier log",
            "classifier",
            &provider_manager,
        )
        .expect("classifier logprobs completion");
        assert_eq!(state.candidates[0].value, "logprobs");

        let plan = COMMAND_SPECS
            .iter()
            .find(|spec| spec.name == "plan")
            .expect("plan spec");
        let CompletionKind::Fixed(values) = plan.completion else {
            panic!("plan should use fixed completions");
        };
        assert_eq!(values, &["approve", "cancel"]);
        let state = CompletionEngine::complete_subcommand("plan c", "plan", values)
            .expect("plan cancel completion");
        assert_eq!(state.candidates[0].value, "cancel");
    }

    #[test]
    fn permission_command_and_alias_have_hierarchical_completions() {
        assert!(matches!(
            Command::parse("/permission network on"),
            Some(Command::Permission(argument)) if argument == "network on"
        ));
        assert!(matches!(
            Command::parse("/sandbox show"),
            Some(Command::Permission(argument)) if argument == "show"
        ));
        assert!(Command::parse("/permissions show").is_none());

        let state = CompletionEngine::complete_permission("permission net", "permission")
            .expect("permission setting completion");
        assert_eq!(state.prefix, "/permission ");
        assert_eq!(state.candidates[0].value, "network");

        let state = CompletionEngine::complete_permission("permission network o", "permission")
            .expect("permission toggle completion");
        assert_eq!(state.prefix, "/permission network ");
        assert_eq!(
            state
                .candidates
                .iter()
                .map(|candidate| candidate.value.as_str())
                .collect::<Vec<_>>(),
            vec!["on", "off"]
        );

        let state = CompletionEngine::complete_permission("sandbox add d", "sandbox")
            .expect("sandbox collection completion");
        assert_eq!(state.prefix, "/sandbox add ");
        assert_eq!(state.candidates[0].value, "deny-read");

        let state = CompletionEngine::complete_permission("sandbox add deny-e", "sandbox")
            .expect("environment blacklist completion");
        assert_eq!(state.prefix, "/sandbox add ");
        assert_eq!(state.candidates[0].value, "deny-env");

        let state = CompletionEngine::complete_permission("sandbox mode n", "sandbox")
            .expect("sandbox mode completion");
        assert_eq!(state.prefix, "/sandbox mode ");
        assert_eq!(state.candidates[0].value, "network");

        let state = CompletionEngine::complete_permission("permission profile c", "permission")
            .expect("security profile action completion");
        assert_eq!(state.prefix, "/permission profile ");
        assert_eq!(
            state
                .candidates
                .iter()
                .map(|candidate| candidate.value.as_str())
                .collect::<Vec<_>>(),
            vec!["create", "clone"]
        );

        let provider_manager = ProviderManager::from_config(&crate::ProgrammerConfig::default());
        let skill_registry = crate::skills::SkillRegistry::default();
        let state = CompletionEngine::complete(
            &crate::tasks::TaskManager::default(),
            "/sand",
            &provider_manager,
            &skill_registry,
        )
        .expect("sandbox alias command-name completion");
        assert_eq!(
            state
                .candidates
                .iter()
                .map(|candidate| candidate.value.as_str())
                .collect::<Vec<_>>(),
            vec!["/sandbox"]
        );
    }

    #[test]
    fn active_at_token_detects_trailing_reference() {
        let (prefix, partial) = active_at_token("explain @src/con").unwrap();
        assert_eq!(prefix, "explain @");
        assert_eq!(partial, "src/con");
    }

    #[test]
    fn active_at_token_ignores_non_reference_tokens() {
        assert!(active_at_token("just some text").is_none());
        assert!(active_at_token("email me a@b.com now").is_none());
    }

    #[test]
    fn active_at_token_handles_bare_at() {
        let (prefix, partial) = active_at_token("look at @").unwrap();
        assert_eq!(prefix, "look at @");
        assert_eq!(partial, "");
    }

    #[test]
    fn diagnostic_completion_separates_labels_from_inserted_values() {
        let diagnostics = vec![
            diagnostic(
                "src/lib.rs",
                42,
                Some(5),
                Severity::Error,
                "mismatched types",
            ),
            diagnostic(
                "src/lib.rs",
                42,
                Some(5),
                Severity::Warning,
                "also suspicious",
            ),
            diagnostic("src/ui.rs", 7, None, Severity::Lint, "needless borrow"),
        ];

        let state = CompletionEngine::complete_reference("fix @diag", &diagnostics)
            .expect("diagnostic completions");
        assert_eq!(state.prefix, "fix @");
        assert_eq!(state.candidates[0].value, "diagnostics");
        assert_eq!(state.candidates[0].label, "All diagnostics (3)");

        let location = state
            .candidates
            .iter()
            .find(|candidate| candidate.value == "diagnostic:src/lib.rs:42:5")
            .expect("location candidate");
        assert_eq!(location.label, "E src/lib.rs:42:5 — mismatched types");
        assert_eq!(
            state
                .candidates
                .iter()
                .filter(|candidate| candidate.value == "diagnostic:src/lib.rs:42:5")
                .count(),
            1,
            "diagnostics at the same location are grouped"
        );
        let index = state
            .candidates
            .iter()
            .position(|candidate| candidate.value == "diagnostic:src/lib.rs:42:5")
            .unwrap();
        assert_eq!(state.line(index), "fix @diagnostic:src/lib.rs:42:5");
    }

    #[test]
    fn diagnostic_completion_lists_nonempty_severity_groups_in_order() {
        let diagnostics = vec![
            diagnostic("lint.rs", 3, None, Severity::Lint, "lint"),
            diagnostic("warning.rs", 2, None, Severity::Warning, "warning"),
            diagnostic("error.rs", 1, None, Severity::Error, "error"),
        ];
        let state =
            CompletionEngine::complete_reference("@", &diagnostics).expect("all references");
        let values = state
            .candidates
            .iter()
            .take(4)
            .map(|candidate| candidate.value.as_str())
            .collect::<Vec<_>>();
        assert_eq!(values, vec!["diagnostics", "errors", "warnings", "lints"]);
    }

    #[cfg(unix)]
    #[test]
    fn bang_completion_lists_path_commands_and_files() {
        // `ls` exists on every Unix box; the exact name sorts first among the
        // `ls*` matches, so the 50-candidate cap can't push it out.
        let state = CompletionEngine::complete_bang("!ls").expect("commands starting with ls");
        assert_eq!(
            state
                .candidates
                .first()
                .map(|candidate| candidate.value.as_str()),
            Some("ls"),
            "{:?}",
            state.candidates
        );
        assert_eq!(state.prefix, "!");
        assert_eq!(state.line(0), "!ls");

        // A bare `!` completes nothing.
        assert!(CompletionEngine::complete_bang("!").is_none());

        // Arguments complete as paths (runs from the crate root).
        let state = CompletionEngine::complete_bang("!cat src/co").expect("path candidates");
        assert_eq!(state.prefix, "!cat ");
        assert!(
            state
                .candidates
                .iter()
                .any(|candidate| candidate.value == "src/commands/"),
            "{:?}",
            state.candidates
        );

        // A first word containing `/` completes as a path too.
        let state = CompletionEngine::complete_bang("!./src/mai");
        assert!(state.is_none() || state.unwrap().prefix == "!");
    }

    #[cfg(unix)]
    #[test]
    fn tilde_paths_expand_but_stay_tilde_in_candidates() {
        let home = std::env::var("HOME").expect("HOME is set on unix");
        assert_eq!(expand_tilde("~/xinbot/"), format!("{home}/xinbot/"));
        assert_eq!(expand_tilde("plain/path"), "plain/path");

        // A bare `~` completes to the home directory itself.
        assert_eq!(list_path_candidates("~"), vec!["~/".to_string()]);
        // Candidates under `~/` keep the tilde form the user typed.
        assert!(
            list_path_candidates("~/")
                .iter()
                .all(|c| c.starts_with("~/"))
        );
    }

    #[test]
    fn list_path_candidates_reads_one_level() {
        // Runs from the crate root, so `src/` exists with these entries.
        let got = list_path_candidates("src/co");
        assert!(
            got.iter().any(|c| c == "src/commands/"),
            "dir with slash: {got:?}"
        );
        assert!(got.iter().any(|c| c == "src/consts.rs"), "file: {got:?}");
        // Directories sort before files.
        let dir_pos = got.iter().position(|c| c == "src/commands/").unwrap();
        let file_pos = got.iter().position(|c| c == "src/consts.rs").unwrap();
        assert!(dir_pos < file_pos, "dirs first: {got:?}");
    }

    #[test]
    fn list_path_candidates_stops_at_the_popup_limit() {
        let dir =
            std::env::temp_dir().join(format!("programmer_path_candidates_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for index in 0..75 {
            std::fs::write(dir.join(format!("candidate_{index}")), "").unwrap();
        }

        let got = list_path_candidates(&format!("{}/candidate_", dir.display()));

        assert_eq!(got.len(), 50);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_completion_lists_all_running_tasks() {
        let tasks = crate::tasks::TaskManager::default();
        let interactive_id = tasks
            .spawn_interactive("cat", None, Some("catname"), 10, 40)
            .expect("spawn");
        let pipe_id = tasks.spawn("sleep 5", None, Some("sleep")).expect("spawn");
        // Task registration is asynchronous; yield once so both entries are
        // visible before querying completion when the full suite runs in
        // parallel with other task lifecycle tests.
        tokio::task::yield_now().await;
        let state = CompletionEngine::complete_terminal(&tasks, "terminal ", "terminal")
            .expect("candidates for running tasks");
        assert!(
            state
                .candidates
                .iter()
                .any(|candidate| candidate.value == "clear")
        );
        for id in [interactive_id, pipe_id] {
            assert!(
                state
                    .candidates
                    .iter()
                    .any(|candidate| candidate.value.starts_with(&format!("{id}  "))),
                "candidates: {:?}",
                state.candidates
            );
            tasks.kill(id).ok();
        }
    }

    #[tokio::test]
    async fn expand_file_references_adds_path_without_content() {
        let out = expand_references("look at @Cargo.toml please", None).await;
        assert!(
            out.text.starts_with("look at @Cargo.toml please"),
            "keeps typed text"
        );
        assert!(
            out.text
                .contains("Referenced local file path (content not included): Cargo.toml"),
            "has path reference"
        );
        assert!(
            !out.text.contains("[package]"),
            "does not inline file content"
        );
        assert!(out.images.is_empty());
    }

    #[tokio::test]
    async fn expand_file_references_leaves_plain_text_alone() {
        let out = expand_references("no references here @nonexistent.xyz", None).await;
        assert_eq!(out.text, "no references here @nonexistent.xyz");
        assert!(out.images.is_empty());
        assert!(
            out.notices
                .iter()
                .any(|notice| notice.contains("local file does not exist"))
        );
    }

    #[tokio::test]
    async fn expand_references_filters_and_deduplicates_diagnostics() {
        let diagnostics = vec![
            Diagnostic {
                code: Some("E0308".to_string()),
                ..diagnostic(
                    "src/lib.rs",
                    42,
                    Some(5),
                    Severity::Error,
                    "mismatched types",
                )
            },
            diagnostic("src/main.rs", 9, None, Severity::Warning, "unused import"),
        ];
        let out = expand_references(
            "fix @errors and @diagnostic:src/lib.rs:42:5",
            Some(&diagnostics),
        )
        .await;

        assert!(out.text.contains("Referenced current diagnostics:"));
        assert!(
            out.text
                .contains("- src/lib.rs:42:5 error[E0308] mismatched types")
        );
        assert!(!out.text.contains("unused import"));
        assert_eq!(out.text.matches("mismatched types").count(), 1);
        assert!(out.notices.is_empty());
    }

    #[tokio::test]
    async fn expand_references_warns_when_diagnostics_are_missing_or_stale() {
        let unavailable = expand_references("fix @errors", None).await;
        assert_eq!(unavailable.text, "fix @errors");
        assert!(
            unavailable
                .notices
                .iter()
                .any(|notice| notice.contains("diagnostics are not ready"))
        );

        let stale = expand_references("fix @diagnostic:src/lib.rs:42", Some(&[])).await;
        assert_eq!(stale.text, "fix @diagnostic:src/lib.rs:42");
        assert!(
            stale
                .notices
                .iter()
                .any(|notice| notice.contains("no matching current diagnostics"))
        );
    }

    #[tokio::test]
    async fn aggregate_diagnostic_references_have_a_context_limit() {
        let diagnostics = (0..=MAX_REFERENCED_DIAGNOSTICS)
            .map(|line| {
                diagnostic(
                    "src/generated.rs",
                    line as u32 + 1,
                    None,
                    Severity::Error,
                    &format!("problem {line}"),
                )
            })
            .collect::<Vec<_>>();

        let out = expand_references("@diagnostics", Some(&diagnostics)).await;
        assert!(out.text.contains("… 1 more diagnostics omitted"));
        assert!(
            out.notices
                .iter()
                .any(|notice| notice.contains("limited to 100 entries"))
        );
    }

    #[tokio::test]
    async fn binary_file_reference_adds_only_its_path() {
        let path =
            std::env::temp_dir().join(format!("programmer_binary_{}.bin", std::process::id()));
        tokio::fs::write(&path, [0, 0xff, 0xfe, 0xfd])
            .await
            .unwrap();
        let reference = format!("@{}", path.display());

        let out = expand_references(&reference, None).await;
        assert!(out.text.contains(&format!(
            "Referenced local file path (content not included): {}",
            path.display()
        )));
        assert!(out.images.is_empty());
        assert!(out.notices.is_empty());
        tokio::fs::remove_file(path).await.ok();
    }

    #[tokio::test]
    async fn image_reference_is_retained_for_request_time_vision_filtering() {
        let path =
            std::env::temp_dir().join(format!("programmer_vision_{}.png", std::process::id()));
        tokio::fs::write(&path, b"\x89PNG\r\n\x1a\nfake")
            .await
            .unwrap();
        let reference = format!("@{}", path.display());

        let out = expand_references(&reference, None).await;
        assert_eq!(out.images.len(), 1);
        assert!(out.notices.is_empty());
        assert!(
            out.images[0]
                .image_url
                .as_deref()
                .is_some_and(|url| url.starts_with("data:image/png;base64,"))
        );
        tokio::fs::remove_file(path).await.ok();
    }

    #[tokio::test]
    async fn image_reference_supports_unquoted_paths_with_spaces() {
        let path = std::env::temp_dir().join(format!(
            "programmer vision spaced {}.png",
            std::process::id()
        ));
        tokio::fs::write(&path, b"\x89PNG\r\n\x1a\nfake")
            .await
            .unwrap();
        let input = format!("@{} describe this image", path.display());

        let out = expand_references(&input, None).await;

        assert_eq!(out.images.len(), 1);
        assert!(out.notices.is_empty());
        tokio::fs::remove_file(path).await.ok();
    }

    #[test]
    fn clipboard_png_becomes_an_image_attachment() {
        let attachment =
            image_content_from_bytes(b"\x89PNG\r\n\x1a\nfake").expect("PNG attachment");

        assert!(
            attachment
                .image_url
                .as_deref()
                .is_some_and(|url| url.starts_with("data:image/png;base64,"))
        );
    }

    #[test]
    fn combined_image_attachments_respect_count_limit() {
        let attachment = || InputImageContent {
            detail: ImageDetail::Auto,
            file_id: None,
            image_url: Some("data:image/png;base64,AAAA".to_string()),
        };
        let mut images = (0..MAX_IMAGES_PER_MESSAGE + 2)
            .map(|_| attachment())
            .collect();

        assert_eq!(limit_image_attachments(&mut images), 2);
        assert_eq!(images.len(), MAX_IMAGES_PER_MESSAGE);
    }

    #[test]
    fn gif_parser_distinguishes_single_frame_from_animation() {
        let single = b"GIF89a\x01\0\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x01\0\0;";
        let animated = b"GIF89a\x01\0\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x01\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x01\0\0;";
        assert_eq!(gif_frame_count(single), Some(1));
        assert_eq!(gif_frame_count(animated), Some(2));
    }
}
