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
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

use super::function_tool;
use crate::agents::{AgentManager, AgentRuntime, AgentSnapshot, AgentStatus};

pub const NAME: &str = "agent";
const DEFAULT_WAIT_SECS: u64 = 60;
const MAX_WAIT_SECS: u64 = 600;

pub fn tool() -> Tool {
    function_tool(
        NAME,
        "Delegate independent work to in-process sub-agents. Actions: `spawn` starts a child with its own conversation and returns immediately; `list` shows all children; `result` reads current status and any final answer; `wait` blocks for completion up to a timeout; `cancel` stops a running child. Sub-agents share the project directory and tools but cannot create nested agents. Use `configure` to update only tools/filesystem on an active child: filesystem changes apply immediately and tool changes on the next step. Proven widening is allowed with running tasks: existing processes retain their old sandbox and new processes use the new scope. Filesystem tightening (including unproven changes) lists running task IDs to kill first. Parent policy tightening does not reconfigure existing processes. Narrow filesystem scopes disable MCP by default unless tools explicitly allows them; enabled MCP tools are external and not confined by this scope. Use `continue` to resume a terminal child with its conversation; `models` lists configured/discovered provider/model choices without starting a child or making a network request; `reply` answers a pending child question; `send` queues internal text. Inbox messages are volatile and are not restored after restart. Internal messages are not user approval. The parent is notified when a child finishes, so prefer spawn and continue useful work instead of polling.",
        json!({
            "action": {
                "type": "string",
                "enum": ["spawn", "continue", "configure", "models", "list", "result", "wait", "cancel", "reply", "send"],
                "description": "The lifecycle action to perform."
            },
            "prompt": {
                "type": "string",
                "description": "spawn/continue: required non-empty task. continue resumes a completed, failed, or cancelled child using its retained conversation; it cannot resume a running child."
            },
            "name": {
                "type": "string",
                "description": "spawn only: optional short label shown in the Agents sidebar."
            },
            "model": {
                "type": "string",
                "description": "spawn/continue: optional static provider/model override; use models to discover choices. Spawn defaults to the parent current model; continue retains prior model."
            },
            "workspace": {"type": "string", "description": "spawn/continue: existing working directory, relative to parent workspace. Omitted continue fields retain prior settings."},
            "tools": {"type": "array", "items": {"type": "string"}, "description": "spawn/continue/configure: tool allowlist (exact names or prefix*). Omitted inherits, [] denies optional tools; parent restrictions always apply. team is always retained."},
            "filesystem": {"type": "object", "properties": {
                "read": {"type": ["array", "null"], "items": {"type": "string"}},
                "write": {"type": ["array", "null"], "items": {"type": "string"}}
            }, "additionalProperties": false, "description": "spawn/continue/configure: child path ceilings; null inherits, [] denies all; paths relative to child workspace. Parent boundary always applies."},
            "query": {
                "type": "string",
                "description": "models only: optional search. Every whitespace-separated word must match provider/model, case-insensitively. Returns at most 50 sorted matches; omit for provider names and model counts only. Default/current models are always shown."
            },
            "thinking": {
                "type": "string",
                "enum": ["auto", "none", "minimal", "low", "medium", "high", "xhigh"],
                "description": "spawn/continue: optional reasoning effort override."
            },
            "id": {
                "type": "integer",
                "description": "Sub-agent id, required for continue, result, wait, cancel, reply, and send."
            },
            "message": {
                "type": "string",
                "description": "reply/send: required non-empty internal text; reply answers a pending ask_parent question, while send queues a message for a live child. Neither grants user approval."
            },
            "timeout": {
                "type": "integer",
                "description": "wait only: seconds to block, default 60 and maximum 600."
            }
        }),
        &["action"],
    )
}

fn capability_warnings(manager: &AgentManager, id: u64, runtime: &AgentRuntime) -> String {
    let Some(filter) = manager.current_tool_filter(id) else {
        return String::new();
    };
    let names = runtime
        .mcp_manager
        .as_ref()
        .map(|mcp| {
            mcp.all_tools()
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    warnings_for_capabilities(&filter, runtime.security.sandbox_mode(), &names)
}

fn warnings_for_capabilities(
    filter: &crate::runner::ToolFilter,
    sandbox: crate::security::SandboxMode,
    mcp_names: &[String],
) -> String {
    let mut warnings = String::new();
    if sandbox == crate::security::SandboxMode::Off
        && ["command", "task"].iter().any(|name| filter.permits(name))
    {
        warnings.push_str("\nWarning: sandbox is off. Command/task filesystem access is not confined by this scope; only classifier review applies.");
    }
    if mcp_names.iter().any(|name| filter.permits(name)) {
        warnings.push_str("\nWarning: enabled MCP tools execute on external servers and are not confined by the child's filesystem scope or local sandbox.");
    }
    warnings
}

#[derive(Deserialize)]
struct Args {
    action: String,
    prompt: Option<String>,
    name: Option<String>,
    model: Option<String>,
    workspace: Option<std::path::PathBuf>,
    tools: Option<Vec<String>>,
    filesystem: Option<crate::security::FilesystemScope>,
    query: Option<String>,
    thinking: Option<String>,
    id: Option<u64>,
    timeout: Option<u64>,
    message: Option<String>,
}

pub(crate) fn is_observational(arguments: &str) -> bool {
    serde_json::from_str::<Args>(arguments)
        .map(|args| matches!(args.action.as_str(), "models" | "list" | "result" | "wait"))
        .unwrap_or(false)
}

/// Internal text delivery grants no execution or security permissions.
pub(crate) fn is_internal_message(arguments: &str) -> bool {
    serde_json::from_str::<Args>(arguments)
        .is_ok_and(|args| matches!(args.action.as_str(), "reply" | "send"))
}

pub(crate) fn is_wait(arguments: &str) -> bool {
    serde_json::from_str::<Args>(arguments).is_ok_and(|args| args.action == "wait")
}

pub(crate) async fn run(
    arguments: &str,
    manager: &AgentManager,
    runtime: &AgentRuntime,
) -> Result<String, String> {
    let args: Args = serde_json::from_str(arguments)
        .map_err(|error| format!("error: invalid arguments: {error}"))?;
    match args.action.as_str() {
        "models" => {
            let providers = &runtime.provider_manager;
            let choices = providers
                .provider_names()
                .into_iter()
                .map(|provider| (provider, providers.models_for(provider)))
                .collect();
            Ok(render_models(
                &providers.default_model(),
                &runtime.model_str,
                choices,
                args.query.as_deref(),
            ))
        }
        "configure" => {
            let id = require_id(args.id, "configure")?;
            if args.model.is_some()
                || args.thinking.is_some()
                || args.workspace.is_some()
                || args.prompt.is_some()
                || args.name.is_some()
                || args.query.is_some()
                || args.timeout.is_some()
                || args.message.is_some()
            {
                return Err("error: configure only accepts id, tools, and filesystem".into());
            }
            if args.tools.is_none() && args.filesystem.is_none() {
                return Err("error: configure requires tools or filesystem".into());
            }
            manager.configure(id, args.tools, args.filesystem)?;
            Ok(format!(
                "configured sub-agent {id}; tool changes take effect on its next step\n{}{}",
                render_summary(&manager.snapshot(id).unwrap()),
                capability_warnings(manager, id, runtime)
            ))
        }
        "continue" => {
            let id = require_id(args.id, "continue")?;
            let prompt = require_text(args.prompt, "prompt", "continue")?;
            let mut settings = manager.settings(id)?;
            let runtime = runtime.with_overrides(
                args.model.as_deref().or(Some(settings.model.as_str())),
                args.thinking.as_deref().or(Some(settings.thinking.label())),
            )?;
            settings.model = runtime.model_str.clone();
            settings.thinking = runtime.thinking_level;
            if let Some(workspace) = args.workspace {
                settings.workspace = workspace;
            }
            if let Some(tools) = args.tools {
                settings.tools = Some(tools);
            }
            if let Some(filesystem) = args.filesystem {
                settings.filesystem = filesystem;
            }
            let events = runtime.events.clone();
            manager.continue_configured(id, prompt, runtime.clone(), events, settings)?;
            Ok(format!(
                "continued sub-agent {id}; the parent will be notified when it finishes{}",
                capability_warnings(manager, id, &runtime)
            ))
        }
        "reply" | "send" => {
            let id = require_id(args.id, &args.action)?;
            let message = require_text(args.message, "message", &args.action)?;
            if args.action == "reply" {
                manager.reply(id, message)?;
            } else {
                manager.send(None, Some(id), message)?;
            }
            Ok(format!("message delivered to sub-agent {id}"))
        }
        "spawn" => {
            let prompt = args
                .prompt
                .filter(|prompt| !prompt.trim().is_empty())
                .ok_or_else(|| "error: 'prompt' is required for spawn".to_string())?;
            let runtime =
                runtime.with_overrides(args.model.as_deref(), args.thinking.as_deref())?;
            let events = runtime.events.clone();
            let mut settings = runtime.default_settings();
            if let Some(workspace) = args.workspace {
                settings.workspace = workspace;
            }
            settings.tools = args.tools;
            if let Some(filesystem) = args.filesystem {
                settings.filesystem = filesystem;
            }
            let id = manager.spawn_configured(
                prompt.clone(),
                args.name,
                runtime.clone(),
                events,
                settings,
            )?;
            let warning = capability_warnings(manager, id, &runtime);
            let snapshot = manager.snapshot(id).ok_or("spawned agent disappeared")?;
            Ok(format!(
                "started sub-agent {id}: {}\n{}{warning}\nThe parent will be notified when it finishes. Continue useful work or use action=wait id={id} only when the result is required immediately.",
                prompt.lines().next().unwrap_or("delegated task"),
                render_summary(&snapshot),
            ))
        }
        "list" => {
            let agents = manager.snapshot_all();
            if agents.is_empty() {
                return Ok("no sub-agents".to_string());
            }
            Ok(agents
                .iter()
                .map(render_summary)
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "result" => {
            let id = require_id(args.id, "result")?;
            let snapshot = manager
                .snapshot(id)
                .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
            if snapshot.status.is_terminal() {
                manager.consume_notification(id);
            }
            Ok(render_full(&snapshot))
        }
        "wait" => {
            let id = require_id(args.id, "wait")?;
            let timeout = args.timeout.unwrap_or(DEFAULT_WAIT_SECS).min(MAX_WAIT_SECS);
            let snapshot = manager.wait(id, Duration::from_secs(timeout)).await?;
            Ok(render_wait(&snapshot, timeout))
        }
        "cancel" => {
            let id = require_id(args.id, "cancel")?;
            manager.cancel(id)?;
            Ok(format!(
                "Cancellation requested for sub-agent {id}; it stops asynchronously. Files it already changed are NOT rolled back, and you will not get a completion notification. Check with action=result id={id}."
            ))
        }
        other => Err(format!(
            "error: unknown action '{other}' — use spawn, continue, configure, models, list, result, wait, cancel, reply, or send"
        )),
    }
}

pub(crate) fn require_text(
    value: Option<String>,
    field: &str,
    action: &str,
) -> Result<String, String> {
    value
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("error: '{field}' is required for {action}"))
}

fn require_id(id: Option<u64>, action: &str) -> Result<u64, String> {
    id.ok_or_else(|| format!("error: 'id' is required for {action}"))
}

fn render_models(
    default_model: &str,
    current_model: &str,
    mut choices: Vec<(&str, Vec<&str>)>,
    query: Option<&str>,
) -> String {
    let mut output = format!(
        "Default: {default_model}\nCurrent: {current_model}\nUse action=spawn or action=continue with model=\"provider/model\" to select a model."
    );
    let words: Vec<_> = query
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    if words.is_empty() {
        choices.sort_unstable_by_key(|(provider, _)| *provider);
        for (provider, models) in choices {
            output.push_str(&format!("\n{provider}: {} models", models.len()));
        }
        output
            .push_str("\nUse action=models query=\"search words\" to search provider/model names.");
        return output;
    }

    let mut matches: Vec<_> = choices
        .into_iter()
        .flat_map(|(provider, models)| {
            models
                .into_iter()
                .map(move |model| format!("{provider}/{model}"))
        })
        .filter(|model| {
            let lowercase = model.to_lowercase();
            words.iter().all(|word| lowercase.contains(word))
        })
        .collect();
    matches.sort_unstable();
    if matches.is_empty() {
        output.push_str("\nNo matching models. Try fewer or broader query words, or omit query to list providers and model counts.");
        return output;
    }
    for model in matches.iter().take(50) {
        output.push_str(&format!("\n{model}"));
    }
    if matches.len() > 50 {
        output.push_str(&format!(
            "\n{} more matching models not shown; narrow query to refine results.",
            matches.len() - 50
        ));
    }
    output
}

fn render_wait(snapshot: &AgentSnapshot, timeout: u64) -> String {
    let mut result = render_full(snapshot);
    if snapshot.pending_question.is_some() {
        result.push_str(&format!(
            "\nUse action=reply id={} message=\"your answer\" to answer the pending question; internal replies are not user approval.",
            snapshot.id
        ));
    } else if snapshot.status == AgentStatus::Running {
        result.push_str(&format!(
            "\n[still running after {timeout}s — the parent will be notified on completion]"
        ));
    }
    result
}

fn render_summary(snapshot: &AgentSnapshot) -> String {
    let mut text = format!(
        "[{}] {} ({}s): {}",
        snapshot.id,
        snapshot.status.label(),
        snapshot.elapsed.as_secs(),
        snapshot.name
    );
    if let Some(settings) = &snapshot.settings {
        let describe = |paths: &Option<Vec<String>>| {
            paths.as_ref().map_or_else(
                || "inherits parent".to_string(),
                |paths| serde_json::to_string(paths).expect("scope paths serialize"),
            )
        };
        text.push_str(&format!(
            "\nSettings: model={} thinking={} workspace={} tools={} read={} write={} (intersected with parent)",
            settings.model,
            settings.thinking.label(),
            settings.workspace.display(),
            describe(&settings.tools),
            describe(&settings.filesystem.read),
            describe(&settings.filesystem.write),
        ));
    }
    if let Some(question) = &snapshot.pending_question {
        text.push_str(&format!("\nPending question: {question}"));
    }
    if !snapshot.message_summary.is_empty() {
        text.push_str(&format!("\nMessages: {}", snapshot.message_summary));
    }
    text
}

fn render_full(snapshot: &AgentSnapshot) -> String {
    let mut text = render_summary(snapshot);
    text.push_str(&format!("\nTask: {}", snapshot.prompt));
    if let Some(result) = &snapshot.result {
        text.push_str("\n--- result ---\n");
        if result.is_empty() {
            text.push_str("(no final answer text was produced)");
        } else {
            text.push_str(result);
        }
    } else {
        text.push_str(if snapshot.status == AgentStatus::Running {
            "\n(no result yet; sub-agent is still running)"
        } else {
            "\n(no final result was recorded)"
        });
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observational_actions_bypass_spawn_and_cancel() {
        assert!(is_observational(r#"{"action":"models"}"#));
        assert!(is_observational(r#"{"action":"list"}"#));
        assert!(!is_observational(
            r#"{"action":"continue","id":1,"prompt":"x"}"#
        ));
        assert!(!is_internal_message(r#"{"action":"continue","id":1}"#));
        assert!(is_internal_message(
            r#"{"action":"reply","id":1,"message":"x"}"#
        ));
        assert!(is_internal_message(
            r#"{"action":"send","id":1,"message":"x"}"#
        ));
        assert!(!is_internal_message("invalid"));
        assert!(is_observational(r#"{"action":"result","id":1}"#));
        assert!(is_observational(r#"{"action":"wait","id":1}"#));
        assert!(is_wait(r#"{"action":"wait","id":1}"#));
        assert!(!is_wait(r#"{"action":"spawn","prompt":"x"}"#));
        assert!(!is_observational(r#"{"action":"spawn","prompt":"x"}"#));
        assert!(!is_observational(r#"{"action":"cancel","id":1}"#));
    }

    #[test]
    fn classifiers_reject_malformed_and_unknown_actions() {
        for arguments in [
            "invalid",
            "{}",
            r#"{"action":null}"#,
            r#"{"action":"unknown"}"#,
            r#"{"action":"models","id":-1}"#,
        ] {
            assert!(!is_observational(arguments));
            assert!(!is_internal_message(arguments));
            assert!(!is_wait(arguments));
        }
        for action in ["reply", "send"] {
            assert!(!is_observational(&json!({"action": action}).to_string()));
        }
        for action in ["models", "list", "result", "wait", "spawn", "cancel"] {
            assert!(!is_internal_message(&json!({"action": action}).to_string()));
        }
    }

    #[test]
    fn models_render_empty_catalog_and_distinct_default_and_current() {
        let rendered = render_models("default/model", "current/override", vec![], None);
        assert!(rendered.contains("Default: default/model\nCurrent: current/override"));
        assert!(rendered.contains("action=spawn or action=continue"));
        assert!(rendered.contains("model=\"provider/model\""));
    }

    #[test]
    fn models_without_query_render_only_sorted_provider_counts() {
        let rendered = render_models(
            "alpha/a",
            "zeta/z",
            vec![
                ("zeta", vec!["z", "nested/model", "a"]),
                ("empty", vec![]),
                ("alpha", vec!["a"]),
            ],
            None,
        );
        let entries: Vec<_> = rendered.lines().skip(3).take(3).collect();
        assert_eq!(
            entries,
            ["alpha: 1 models", "empty: 0 models", "zeta: 3 models"]
        );
    }

    #[test]
    fn models_blank_queries_match_absent_query() {
        let choices = vec![("provider", vec!["hidden/model"])];
        let expected = render_models("default/model", "current/model", choices.clone(), None);
        assert!(!expected.contains("provider/hidden/model"));
        for query in ["", " \t\n", "\u{2003}"] {
            assert_eq!(
                render_models(
                    "default/model",
                    "current/model",
                    choices.clone(),
                    Some(query)
                ),
                expected
            );
        }
        let arguments: Args = serde_json::from_str(r#"{"action":"models","query":"a b"}"#).unwrap();
        assert_eq!(arguments.query.as_deref(), Some("a b"));
        assert!(is_observational(r#"{"action":"models","query":"a b"}"#));
    }

    #[test]
    fn models_query_matches_all_words_case_insensitively_across_full_name() {
        let rendered = render_models(
            "default/model",
            "current/model",
            vec![
                ("Zeta", vec!["nested/FAST-z", "nested/fast-a", "slow"]),
                ("alpha", vec!["nested/FAST"]),
            ],
            Some("  FAST\tZeTa\nnested/ "),
        );
        assert!(rendered.starts_with("Default: default/model\nCurrent: current/model\n"));
        assert_eq!(
            rendered.lines().skip(3).collect::<Vec<_>>(),
            ["Zeta/nested/FAST-z", "Zeta/nested/fast-a"]
        );
    }

    #[test]
    fn models_query_no_match_includes_help_and_default_current() {
        for choices in [vec![], vec![("provider", vec!["model"])]] {
            let rendered =
                render_models("default/model", "current/model", choices, Some("missing"));
            assert!(rendered.starts_with("Default: default/model\nCurrent: current/model\n"));
            assert!(rendered.contains("No matching models"));
            assert!(rendered.contains("fewer or broader query words"));
            assert!(rendered.contains("omit query"));
        }
    }

    #[test]
    fn models_query_sorts_full_names_and_caps_at_fifty_with_remaining_count() {
        let names: Vec<_> = (0..52)
            .rev()
            .map(|index| format!("model-{index:02}"))
            .collect();
        for count in [49, 50, 52] {
            let rendered = render_models(
                "default/model",
                "current/model",
                vec![
                    ("zeta", vec!["unrelated"]),
                    ("alpha", names[..count].iter().map(String::as_str).collect()),
                ],
                Some("model"),
            );
            let entries: Vec<_> = rendered
                .lines()
                .filter(|line| line.starts_with("alpha/"))
                .collect();
            assert_eq!(entries.len(), count.min(50));
            assert!(entries.windows(2).all(|pair| pair[0] < pair[1]));
            assert_eq!(rendered.contains("more matching models"), count > 50);
            if count > 50 {
                assert!(rendered.contains("2 more matching models"));
                assert!(!entries.contains(&"alpha/model-50"));
                assert!(!entries.contains(&"alpha/model-51"));
            }
        }
        let rendered = render_models(
            "d/m",
            "c/m",
            vec![("zeta", vec!["model"]), ("alpha", vec!["model"])],
            Some("model"),
        );
        assert_eq!(
            rendered.lines().skip(3).collect::<Vec<_>>(),
            ["alpha/model", "zeta/model"]
        );
    }

    #[test]
    fn required_text_rejects_missing_or_blank_without_rewriting_messages() {
        for action in ["continue", "reply", "send"] {
            for value in [None, Some(String::new()), Some(" \n\t".into())] {
                assert_eq!(
                    require_text(value, "message", action).unwrap_err(),
                    format!("error: 'message' is required for {action}")
                );
            }
            assert_eq!(
                require_id(None, action).unwrap_err(),
                format!("error: 'id' is required for {action}")
            );
        }
        assert_eq!(
            require_text(Some("  keep spacing\n".into()), "message", "send").unwrap(),
            "  keep spacing\n"
        );
    }

    #[test]
    fn schema_advertises_every_action_and_internal_message_boundary() {
        let Tool::Function(function) = tool() else {
            panic!("expected function tool")
        };
        let parameters = function.parameters.unwrap();
        assert_eq!(
            parameters["properties"]["action"]["enum"],
            json!([
                "spawn",
                "continue",
                "configure",
                "models",
                "list",
                "result",
                "wait",
                "cancel",
                "reply",
                "send"
            ])
        );
        assert_eq!(parameters["required"], json!(["action"]));
        assert_eq!(parameters["properties"]["query"]["type"], "string");
        let description = function.description.unwrap();
        assert!(description.contains("not user approval"));
        assert!(description.contains("not restored after restart"));
    }

    #[test]
    fn result_render_includes_task_and_final_text() {
        let snapshot = AgentSnapshot {
            settings: None,
            id: 4,
            name: "review".into(),
            prompt: "review the parser".into(),
            status: AgentStatus::Completed,
            elapsed: Duration::from_secs(2),
            result: Some("no issues".into()),
            phase: None,
            pending_question: Some("need direction".into()),
            message_summary: "one queued message".into(),
        };
        let rendered = render_full(&snapshot);
        assert!(rendered.contains("[4] completed"));
        assert!(rendered.contains("review the parser"));
        assert!(rendered.contains("no issues"));
        assert!(rendered.contains("Pending question: need direction"));
        assert!(rendered.contains("Messages: one queued message"));
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn lifecycle_warning_helper_checks_effective_mcp_names_and_sandbox() {
        let mut filter = crate::runner::ToolFilter::default();
        let names = vec!["mcp__server__read".into()];
        let warning = warnings_for_capabilities(&filter, crate::security::SandboxMode::Off, &names);
        assert!(warning.contains("MCP tools") && warning.contains("Command/task"));
        filter.disallowed.push("mcp__*".into());
        let warning =
            warnings_for_capabilities(&filter, crate::security::SandboxMode::Restricted, &names);
        assert!(warning.is_empty());
        filter.disallowed.clear();
        filter.allowed = vec!["mcp__other__*".into()];
        assert!(
            warnings_for_capabilities(&filter, crate::security::SandboxMode::Off, &names)
                .is_empty()
        );
        filter.allowed = vec!["mcp__server__*".into()];
        assert!(
            warnings_for_capabilities(&filter, crate::security::SandboxMode::Restricted, &names)
                .contains("not confined")
        );
    }

    #[test]
    fn schema_explains_live_process_and_parent_policy_boundaries() {
        let description = serde_json::to_string(&tool()).unwrap();
        for text in [
            "filesystem changes apply immediately",
            "tool changes on the next step",
            "existing processes retain their old sandbox",
            "new processes use the new scope",
            "lists running task IDs",
            "Parent policy tightening does not reconfigure existing processes",
        ] {
            assert!(description.contains(text), "missing {text}");
        }
    }
}
