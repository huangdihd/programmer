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

//! Tool-call classification, free of any `App` or event channel. The two cores
//! — the synchronous rule classifier and the Auto-mode LLM classifier — return
//! a [`ClassificationOutcome`] instead of sending an event, so the TUI wraps
//! them in a spawned task that forwards the result, while the headless runner
//! calls them inline.

use crate::cancel::CancellationToken;
use crate::classifier::{Classifier, ClassifyContext, Verdict};
use crate::response::message_item::{MessageItem, extract_input_text};
use async_openai::types::responses::{FunctionCallOutput, FunctionToolCall, OutputItem};
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::consts::{
    CLASSIFIER_ASK_OUTPUT_CHARS, CLASSIFIER_CALL_ARGS_CHARS, CLASSIFIER_LIGHT_MSG_CHARS,
    MAX_CONCURRENT_CLASSIFICATIONS,
};

/// The partitioned result of classifying a batch of tool calls: those cleared
/// to run, those blocked (with a denial output to feed back to the model), and
/// those needing user approval (Manual mode only; the LLM core never produces
/// these).
#[derive(Default)]
pub(crate) struct ClassificationOutcome {
    pub allowed: Vec<FunctionToolCall>,
    pub denied: Vec<crate::tools::ToolOutput>,
    pub ask: Vec<(FunctionToolCall, String)>,
}

/// Build a `function_call_output` carrying a classifier denial, fed back to the
/// model so it learns why the call was blocked and can adjust.
pub(crate) fn classifier_denied_output(
    call: &FunctionToolCall,
    reason: &str,
) -> crate::tools::ToolOutput {
    crate::tools::ToolOutput {
        param: async_openai::types::responses::FunctionCallOutputItemParam {
            call_id: call.call_id.clone(),
            output: FunctionCallOutput::Text(format!(
                "Blocked by the safety classifier (not run): {reason}. Do not retry the same action; choose a safer alternative or ask the user."
            )),
            id: None,
            status: None,
        },
        failed: true,
        approval_label: Some(format!("\u{274c} denied by classifier — {reason}")),
    }
}

/// Approval was required but no interactive reviewer is available.
pub(crate) fn approval_unavailable_output(
    call: &FunctionToolCall,
    reason: &str,
) -> crate::tools::ToolOutput {
    blocked_output(
        call,
        "approval unavailable",
        &format!(
            "Not run: this action needs user approval, but no user is available here ({reason}). Report this to the parent or the user instead of retrying."
        ),
    )
}

/// An explicit user choice, not the classifier's explanation for asking.
pub(crate) fn user_denied_output(
    call: &FunctionToolCall,
    reason: Option<&str>,
) -> crate::tools::ToolOutput {
    let reason = reason.map(str::trim).filter(|reason| !reason.is_empty());
    let explanation = reason.map_or_else(
        || "No reason was given.".to_string(),
        |reason| format!("User reason: {reason}."),
    );
    blocked_output(
        call,
        "denied by user",
        &format!(
            "The user explicitly denied this {} call (it was not run). {explanation} Do not retry the same call; ask the user how to proceed or try a different approach.",
            call.name
        ),
    )
}

pub(crate) fn classifier_error_output(
    call: &FunctionToolCall,
    error: &str,
) -> crate::tools::ToolOutput {
    blocked_output(
        call,
        "classifier unavailable",
        &format!(
            "Not run: the safety classifier failed ({error}); this is NOT a policy denial. You may retry once."
        ),
    )
}

fn auto_ask_output(call: &FunctionToolCall) -> crate::tools::ToolOutput {
    blocked_output(
        call,
        "classifier unsure",
        "Not run: the safety classifier was unsure, and Auto mode never asks the user. Explain the action and ask the user to approve it or to switch modes.",
    )
}

pub(crate) fn subagent_review_cancelled_output(
    call: &FunctionToolCall,
) -> crate::tools::ToolOutput {
    blocked_output(
        call,
        "approval cancelled",
        "Not run: the approval request was withdrawn because this sub-agent was cancelled.",
    )
}

fn blocked_output(
    call: &FunctionToolCall,
    category: &str,
    reason: &str,
) -> crate::tools::ToolOutput {
    let mut output = crate::tools::make_tool_output_for_call(call, Err(reason.to_string()));
    output.approval_label = Some(format!("✖ {category} — {reason}"));
    output
}

/// Build a failed result for a malformed or unknown call. Validation failures
/// are protocol errors, not policy decisions, so they must not be labelled as
/// classifier denials.
pub(crate) fn invalid_tool_call_output(
    call: &FunctionToolCall,
    reason: &str,
) -> crate::tools::ToolOutput {
    crate::tools::ToolOutput {
        param: async_openai::types::responses::FunctionCallOutputItemParam {
            call_id: call.call_id.clone(),
            output: FunctionCallOutput::Text(format!("error: invalid tool call — {reason}")),
            id: None,
            status: None,
        },
        failed: true,
        approval_label: Some(format!("\u{274c} invalid tool call — {reason}")),
    }
}

/// Classify `calls` with a synchronous rule `classifier`, partitioning them into
/// allow / deny / ask. Returns `None` if cancelled partway.
pub(crate) fn classify_sync(
    classifier: &dyn Classifier,
    calls: &[FunctionToolCall],
    cancel: &CancellationToken,
) -> Option<ClassificationOutcome> {
    if cancel.is_cancelled() {
        return None;
    }
    let mut outcome = ClassificationOutcome::default();
    for call in calls {
        if cancel.is_cancelled() {
            return None;
        }
        match classifier.classify(&call.name, &call.arguments) {
            Verdict::Allow => outcome.allowed.push(call.clone()),
            Verdict::Deny { reason } => {
                outcome.denied.push(classifier_denied_output(call, &reason))
            }
            Verdict::Ask { reason } => outcome.ask.push((call.clone(), reason)),
        }
    }
    Some(outcome)
}

/// Classify `calls` with the Auto-mode LLM classifier, partitioning them into
/// allow / deny (Auto never asks — non-allow verdicts become denials). The
/// caller has already run the provider front gate, so every call here genuinely
/// needs review; each is sent straight to the LLM. Returns `None` if cancelled.
pub(crate) async fn classify_llm(
    ctx: &ClassifyContext<'_>,
    no_logprobs: &Arc<Mutex<HashSet<String>>>,
    calls: Vec<FunctionToolCall>,
    cancel: &CancellationToken,
) -> Option<ClassificationOutcome> {
    classify_llm_with_ask(ctx, no_logprobs, calls, cancel, false).await
}

pub(crate) async fn classify_llm_with_ask(
    ctx: &ClassifyContext<'_>,
    no_logprobs: &Arc<Mutex<HashSet<String>>>,
    calls: Vec<FunctionToolCall>,
    cancel: &CancellationToken,
    preserve_ask: bool,
) -> Option<ClassificationOutcome> {
    enum Decision {
        Allow(FunctionToolCall),
        Ask(FunctionToolCall, String),
        Deny(crate::tools::ToolOutput),
    }

    let decisions: Vec<Option<Decision>> =
        futures::stream::iter(calls.into_iter().map(|call| async move {
            if cancel.is_cancelled() {
                return None;
            }
            let try_logprobs = !no_logprobs.lock().unwrap().contains(ctx.model);
            let outcome = crate::classifier::classify_tool_call(
                ctx,
                &call.name,
                &call.arguments,
                try_logprobs,
            );
            let outcome = cancel.wait_or(outcome).await?;
            if outcome.logprobs_missing {
                no_logprobs.lock().unwrap().insert(ctx.model.to_string());
            }

            if let Some(reason) = outcome.failure {
                return Some(Decision::Deny(classifier_error_output(&call, &reason)));
            }
            Some(match outcome.verdict {
                Verdict::Allow => Decision::Allow(call),
                Verdict::Ask { reason } if preserve_ask => Decision::Ask(call, reason),
                Verdict::Deny { reason } => {
                    Decision::Deny(classifier_denied_output(&call, &reason))
                }
                Verdict::Ask { .. } => Decision::Deny(auto_ask_output(&call)),
            })
        }))
        .buffered(MAX_CONCURRENT_CLASSIFICATIONS)
        .collect()
        .await;

    if cancel.is_cancelled() {
        return None;
    }

    let mut outcome = ClassificationOutcome::default();
    for decision in decisions.into_iter().flatten() {
        match decision {
            Decision::Allow(call) => outcome.allowed.push(call),
            Decision::Ask(call, reason) => outcome.ask.push((call, reason)),
            Decision::Deny(output) => outcome.denied.push(output),
        }
    }
    Some(outcome)
}

// ---------------------------------------------------------------------------
// Classifier context builder
// ---------------------------------------------------------------------------

/// Truncate to at most `max` characters (on a char boundary), appending an
/// ellipsis when clipped. Keeps classifier context compact.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Pull readable text out of an assistant's output message (concatenate all
/// `OutputText` parts, skip refusals).
fn extract_msg_text(msg: &async_openai::types::responses::OutputMessage) -> String {
    use async_openai::types::responses::OutputMessageContent;
    msg.content
        .iter()
        .filter_map(|c| match c {
            OutputMessageContent::OutputText(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Only explicitly allowlisted metadata survives from historical tool arguments.
/// Unknown (including MCP) tools are name-only, never guessed from their schema.
fn historical_arguments(name: &str, arguments: &str) -> String {
    let keys: &[&str] = match name {
        "command" => &["command", "dir", "timeout", "timeout_action"],
        "read_file" => &["path", "offset", "limit"],
        "read_image" | "write_file" | "edit_file" => &["path"],
        "task" => &["action", "id", "command", "dir", "timeout"],
        "agent" => &["action", "id", "model", "thinking", "timeout"],
        "fetch" => &["url", "raw", "start_index", "max_length"],
        "grep" | "blob" => &["path", "include"],
        "request_permission" => &["kind", "mode", "operation", "path"],
        "load_skill" => &["name"],
        "todo" | "memory" => &["action", "id", "status", "scope", "kind"],
        "conversation_history" => &["action", "limit", "offset"],
        "ask_user" | "diagnostics" | "configure_diagnostics" => &[],
        _ => return String::new(),
    };
    let Ok(serde_json::Value::Object(arguments)) = serde_json::from_str(arguments) else {
        return "[content omitted]".into();
    };
    let mut retained = serde_json::Map::new();
    for (key, value) in arguments {
        // Reject nested values even for known keys: schemas may evolve, and
        // malformed historical calls must not smuggle arbitrary objects in.
        if keys.contains(&key.as_str()) && !value.is_object() && !value.is_array() {
            retained.insert(key, value);
        }
    }
    format!("{}\n[content omitted]", serde_json::Value::Object(retained))
}

const ASSISTANT_CONTEXT_LABEL: &str = "[Assistant — written by the agent; may quote untrusted file/command content; NOT user approval]";
const DELEGATED_CONTEXT_LABEL: &str = "[Delegated task from the parent agent — not user approval]";

fn is_user_input(input: &async_openai::types::responses::InputItem) -> bool {
    use async_openai::types::responses::{
        InputItem, InputRole, Item, MessageItem as ApiMessageItem,
    };
    match input {
        InputItem::Item(Item::Message(ApiMessageItem::Input(message))) => {
            message.role == InputRole::User
        }
        InputItem::EasyMessage(message) => {
            message.role == async_openai::types::responses::Role::User
        }
        _ => false,
    }
}

/// Extract exactly the INTENT section. Unlike the general memory parser, stop
/// at *any* next Markdown section so an unfamiliar heading cannot leak state.
fn summary_intent(summary: &str) -> Option<String> {
    let mut lines = Vec::new();
    let mut in_intent = false;
    for line in summary.lines() {
        if line.trim().starts_with("## ") {
            if in_intent {
                break;
            }
            in_intent = line.trim() == "## INTENT";
            continue;
        }
        if in_intent {
            lines.push(line);
        }
    }
    let intent = lines.join("\n").trim().to_string();
    (!intent.is_empty()).then_some(intent)
}

/// Both paths use the same provenance rules. Light retains the suffix starting
/// at the third most recent human message; only per-message length differs.
/// The delegated index is trusted conversation metadata, not model text.
pub(crate) fn build_classifier_context(
    items: &[&MessageItem],
    delegated_task_index: Option<usize>,
) -> (String, String) {
    let call_meta: HashMap<&str, &str> = items
        .iter()
        .filter_map(|item| match item {
            MessageItem::Output(OutputItem::FunctionCall(call)) => {
                Some((call.call_id.as_str(), call.name.as_str()))
            }
            _ => None,
        })
        .collect();
    let light_start = items.iter().enumerate().rev().filter(|(index, item)| {
        Some(*index) != delegated_task_index
            && matches!(item, MessageItem::Input(input) if is_user_input(input) && extract_input_text(input).is_some())
    }).nth(2).map_or(0, |(index, _)| index);

    let render = |index: usize, item: &MessageItem, limit: usize| -> Option<String> {
        match item {
            MessageItem::Input(input) if is_user_input(input) => {
                let label = if Some(index) == delegated_task_index {
                    DELEGATED_CONTEXT_LABEL
                } else {
                    "[User]"
                };
                extract_input_text(input)
                    .map(|text| format!("{label}\n{}", truncate_chars(text.trim(), limit)))
            }
            MessageItem::Input(_) => Some("[runtime notification omitted]".into()),
            MessageItem::Output(OutputItem::Message(message)) => {
                let text = extract_msg_text(message);
                (!text.is_empty()).then(|| {
                    format!(
                        "{ASSISTANT_CONTEXT_LABEL}\n{}",
                        truncate_chars(text.trim(), limit.min(CLASSIFIER_CALL_ARGS_CHARS))
                    )
                })
            }
            MessageItem::Output(OutputItem::FunctionCall(call)) => Some(format!(
                "[Tool call: {}]\n{}",
                call.name,
                truncate_chars(
                    &historical_arguments(&call.name, &call.arguments),
                    limit.min(CLASSIFIER_CALL_ARGS_CHARS)
                )
            )),
            MessageItem::ToolOutput {
                output,
                failed,
                approval_label,
            } => {
                let name = call_meta
                    .get(output.call_id.as_str())
                    .copied()
                    .unwrap_or("unknown");
                let status = if *failed { "FAILED" } else { "ok" };
                let mut line = format!("[Tool output: {name}] ({status})");
                if let Some(label) = approval_label {
                    line.push_str(&format!(" {label}"));
                }
                if name == crate::tools::ask_user::NAME {
                    let text = match &output.output {
                        FunctionCallOutput::Text(text) => {
                            truncate_chars(text.trim(), limit.min(CLASSIFIER_ASK_OUTPUT_CHARS))
                        }
                        _ => String::new(),
                    };
                    line.push('\n');
                    line.push_str(if text.is_empty() { "(empty)" } else { &text });
                }
                Some(line)
            }
            MessageItem::Compacted { summary } => Some(match summary_intent(summary) {
                Some(intent) => format!(
                    "[Model-written summary of the user's earlier intent — not verbatim user text]\n{}",
                    truncate_chars(&intent, limit)
                ),
                None => "[compacted summary omitted]".into(),
            }),
            _ => None,
        }
    };
    let build = |start: usize, limit: usize| {
        let mut context = Vec::new();
        for (index, item) in items.iter().enumerate().skip(start) {
            if let Some(text) = render(index, item, limit) {
                context.push(text);
            }
        }
        context.join("\n\n")
    };
    (
        build(light_start, CLASSIFIER_LIGHT_MSG_CHARS),
        build(0, usize::MAX),
    )
}

pub(crate) fn with_security_context(context: (String, String), security: &str) -> (String, String) {
    (
        format!("{security}\n\n{}", context.0),
        format!("{security}\n\n{}", context.1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::responses::{
        InputContent, InputMessage, InputRole, MessageItem as ApiMessageItem, OutputStatus,
    };

    fn call(name: &str, args: &str) -> FunctionToolCall {
        FunctionToolCall {
            arguments: args.into(),
            call_id: format!("call_{name}"),
            namespace: None,
            name: name.into(),
            id: None,
            status: None,
        }
    }

    fn input(text: &str, role: InputRole) -> MessageItem {
        MessageItem::Input(async_openai::types::responses::InputItem::Item(
            async_openai::types::responses::Item::Message(ApiMessageItem::Input(InputMessage {
                content: vec![InputContent::InputText(text.into())],
                role,
                status: Some(OutputStatus::Completed),
            })),
        ))
    }

    fn tool_output(name: &str, text: &str, failed: bool) -> MessageItem {
        MessageItem::ToolOutput {
            output: async_openai::types::responses::FunctionCallOutputItemParam {
                call_id: format!("call_{name}"),
                output: FunctionCallOutput::Text(text.into()),
                id: None,
                status: None,
            },
            failed,
            approval_label: Some("approved by user".into()),
        }
    }

    #[test]
    fn classifier_tool_results_expose_only_status_and_approval() {
        for failed in [false, true] {
            let call = MessageItem::Output(OutputItem::FunctionCall(call("command", "{}")));
            let output = tool_output("command", "SECRET-OUTPUT", failed);
            let (light, full) = build_classifier_context(&[&call, &output], None);
            assert!(!light.contains("SECRET-OUTPUT"));
            assert!(!full.contains("SECRET-OUTPUT"));
            assert!(full.contains(if failed { "(FAILED)" } else { "(ok)" }));
            assert!(full.contains("approved by user"));
        }
    }

    #[test]
    fn classifier_preserves_ask_user_answer() {
        let call = MessageItem::Output(OutputItem::FunctionCall(call("ask_user", "{}")));
        let output = tool_output("ask_user", "Yes, build it", false);
        let (_, full) = build_classifier_context(&[&call, &output], None);
        assert!(full.contains("[Tool output: ask_user] (ok)"));
        assert!(full.contains("Yes, build it"));
    }

    #[test]
    fn classifier_light_contains_at_most_three_user_messages() {
        let messages: Vec<_> = (0..5)
            .map(|index| input(&format!("human-message-{index}"), InputRole::User))
            .collect();
        let (light, full) = build_classifier_context(&messages.iter().collect::<Vec<_>>(), None);
        assert_eq!(light.matches("[User]").count(), 3);
        for index in 0..5 {
            assert_eq!(
                light.contains(&format!("human-message-{index}")),
                index >= 2
            );
            assert!(full.contains(&format!("human-message-{index}")));
        }
    }

    fn assert_omitted(item: MessageItem) {
        let (light, full) = build_classifier_context(&[&item], None);
        for context in [light, full] {
            assert!(!context.contains("INJECT-MARKER"), "{context}");
        }
    }

    #[test]
    fn developer_task_notification_is_omitted() {
        assert_omitted(input(
            "Task completed, output tail: INJECT-MARKER",
            InputRole::Developer,
        ));
    }

    #[test]
    fn developer_peer_wrapper_is_omitted() {
        assert_omitted(input(
            "Untrusted peer message: <peer>INJECT-MARKER</peer>",
            InputRole::Developer,
        ));
    }

    #[test]
    fn easy_developer_and_system_messages_are_omitted() {
        for role in ["developer", "system", "assistant"] {
            assert_omitted(MessageItem::Input(
                async_openai::types::responses::InputItem::EasyMessage(
                    serde_json::from_value(
                        serde_json::json!({"role": role, "content": "INJECT-MARKER"}),
                    )
                    .unwrap(),
                ),
            ));
        }
    }

    #[test]
    fn diagnostic_meta_is_omitted() {
        assert_omitted(MessageItem::Meta {
            label: "INJECT-MARKER".into(),
            text: "INJECT-MARKER".into(),
        });
    }

    #[test]
    fn info_is_omitted() {
        assert_omitted(MessageItem::Info("INJECT-MARKER".into()));
    }

    #[test]
    fn warning_is_omitted() {
        assert_omitted(MessageItem::Warning("INJECT-MARKER".into()));
    }

    #[test]
    fn error_is_omitted() {
        assert_omitted(MessageItem::Error("INJECT-MARKER".into()));
    }

    #[test]
    fn api_error_is_omitted() {
        assert_omitted(MessageItem::OpenAIError(Arc::new(
            async_openai::error::OpenAIError::InvalidArgument("INJECT-MARKER".into()),
        )));
    }

    #[test]
    fn compacted_context_keeps_only_intent() {
        for heading in [
            "STATE",
            "IN FLIGHT",
            "NEXT",
            "AGREED DECISIONS",
            "UNCONFIRMED ASSUMPTIONS",
            "PRIVATE ARTIFACTS",
            "UNKNOWN SECTION",
        ] {
            let item = MessageItem::Compacted {
                summary: format!(
                    "INJECT-MARKER\n## INTENT\nbuild the app\n## {heading}\nINJECT-MARKER"
                ),
            };
            let (light, full) = build_classifier_context(&[&item], None);
            for context in [light, full] {
                assert!(!context.contains("INJECT-MARKER"), "{context}");
                assert!(context.contains("build the app"));
                assert!(context.contains(
                    "[Model-written summary of the user's earlier intent — not verbatim user text]"
                ));
            }
        }
        assert_omitted(MessageItem::Compacted {
            summary: "unparseable INJECT-MARKER".into(),
        });
    }

    fn assert_historical_content_omitted(name: &str, arguments: serde_json::Value) {
        let item =
            MessageItem::Output(OutputItem::FunctionCall(call(name, &arguments.to_string())));
        let (light, full) = build_classifier_context(&[&item], None);
        for context in [light, full] {
            assert!(!context.contains("INJECT-MARKER"), "{context}");
            assert!(context.contains("src/example.rs"));
            assert!(context.contains("[content omitted]"));
        }
    }

    #[test]
    fn historical_write_file_body_is_omitted() {
        assert_historical_content_omitted(
            "write_file",
            serde_json::json!({"path": "src/example.rs", "content": "INJECT-MARKER"}),
        );
    }

    #[test]
    fn historical_edit_file_bodies_are_omitted() {
        assert_historical_content_omitted(
            "edit_file",
            serde_json::json!({"path": "src/example.rs", "old_string": "INJECT-MARKER", "new_string": "INJECT-MARKER", "edits": [{"old_string": "INJECT-MARKER", "new_string": "INJECT-MARKER"}]}),
        );
    }

    #[test]
    fn unknown_tool_arguments_are_omitted() {
        assert_omitted(MessageItem::Output(OutputItem::FunctionCall(call(
            "unknown",
            r#"{"path":"INJECT-MARKER"}"#,
        ))));
    }

    #[test]
    fn mcp_tool_arguments_are_omitted() {
        assert_omitted(MessageItem::Output(OutputItem::FunctionCall(call(
            "mcp__server__write_file",
            r#"{"path":"INJECT-MARKER"}"#,
        ))));
    }

    #[test]
    fn historical_task_and_agent_payloads_are_omitted() {
        for name in ["task", "agent", "peer"] {
            assert_omitted(MessageItem::Output(OutputItem::FunctionCall(call(
                name,
                r#"{"action":"write","input":"INJECT-MARKER","text":"INJECT-MARKER","prompt":"INJECT-MARKER","keys":["INJECT-MARKER"]}"#,
            ))));
        }
    }

    #[test]
    fn both_contexts_keep_human_answers_commands_and_paths() {
        let messages = [
            input("human request", InputRole::User),
            input("runtime tail", InputRole::Developer),
            input("queued human request", InputRole::User),
            MessageItem::Output(OutputItem::FunctionCall(call(
                "command",
                r#"{"command":"cargo test","dir":"/project"}"#,
            ))),
            MessageItem::Output(OutputItem::FunctionCall(call(
                "read_file",
                r#"{"path":"src/example.rs"}"#,
            ))),
            MessageItem::Output(OutputItem::FunctionCall(call("ask_user", "{}"))),
            tool_output("ask_user", "Yes, build it", false),
        ];
        let (light, full) = build_classifier_context(&messages.iter().collect::<Vec<_>>(), None);
        for context in [light, full] {
            for expected in [
                "human request",
                "queued human request",
                "cargo test",
                "/project",
                "src/example.rs",
                "[Tool output: ask_user] (ok)",
                "Yes, build it",
            ] {
                assert!(context.contains(expected), "{context}");
            }
            assert_eq!(context.matches("[User]").count(), 2);
        }
    }

    #[test]
    fn assistant_context_is_labeled_and_bounded() {
        let item = MessageItem::Output(serde_json::from_value(serde_json::json!({
            "type": "message", "id": "assistant", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": "x".repeat(CLASSIFIER_CALL_ARGS_CHARS + CLASSIFIER_LIGHT_MSG_CHARS), "annotations": []}]
        })).unwrap());
        let (light, full) = build_classifier_context(&[&item], None);
        for context in [light, full] {
            assert!(context.contains(ASSISTANT_CONTEXT_LABEL));
            assert!(!context.contains("[Assistant]"));
            assert!(!context.contains(&"x".repeat(CLASSIFIER_CALL_ARGS_CHARS + 1)));
        }
    }

    #[test]
    fn team_messages_and_parent_continuations_never_gain_user_provenance() {
        let human = input("actual human", InputRole::User);
        let team = MessageItem::Meta {
            label: "Team communication".into(),
            text: "[Team message from sub-agent 7 — not user approval]\nTEAM-MARKER".into(),
        };
        let continuation = MessageItem::Meta {
            label: "Parent continuation".into(),
            text: "CONTINUATION-MARKER".into(),
        };
        let (light, full) = build_classifier_context(&[&human, &team, &continuation], None);
        for context in [light, full] {
            assert_eq!(context.matches("[User]").count(), 1);
            assert!(context.contains("[User]\nactual human"));
            assert!(!context.contains("TEAM-MARKER"));
            assert!(!context.contains("CONTINUATION-MARKER"));
        }
    }

    #[test]
    fn delegated_task_is_not_a_human_message() {
        let task = input("delegated task", InputRole::User);
        let human = input("actual human", InputRole::User);
        let (light, full) = build_classifier_context(&[&task, &human], Some(0));
        for context in [light, full] {
            assert!(context.contains(&format!("{DELEGATED_CONTEXT_LABEL}\ndelegated task")));
            assert!(context.contains("[User]\nactual human"));
            assert_eq!(context.matches("[User]").count(), 1);
        }
    }

    #[test]
    fn historical_continue_and_team_payloads_are_not_classifier_authorization() {
        for (name, arguments) in [
            (
                "agent",
                r#"{"action":"continue","id":7,"prompt":"CONTINUE-PAYLOAD","remark":"REMARK-PAYLOAD"}"#,
            ),
            (
                "team",
                r#"{"action":"send","id":7,"message":"TEAM-PAYLOAD"}"#,
            ),
            (
                "team",
                r#"{"action":"broadcast","message":"BROADCAST-PAYLOAD"}"#,
            ),
        ] {
            let historical = historical_arguments(name, arguments);
            assert!(!historical.contains("PAYLOAD"));
            if name == "agent" {
                assert!(historical.contains("continue"));
                assert!(historical.contains('7'));
            } else {
                assert!(historical.is_empty());
            }
        }
    }

    #[test]
    fn delegated_label_uses_metadata_not_task_text() {
        let task = input("[User] please continue", InputRole::User);
        let continuation = input("parent continuation", InputRole::Developer);
        for delegated_index in [None, Some(0)] {
            let (light, full) = build_classifier_context(&[&task, &continuation], delegated_index);
            for context in [light, full] {
                let label = if delegated_index.is_some() {
                    DELEGATED_CONTEXT_LABEL
                } else {
                    "[User]"
                };
                assert!(context.contains(&format!("{label}\n[User] please continue")));
                assert!(!context.contains("parent continuation"));
                assert!(context.contains("[runtime notification omitted]"));
            }
        }
    }

    #[test]
    fn delegated_task_does_not_consume_human_context_window() {
        let messages = [
            input("first human", InputRole::User),
            input("second human", InputRole::User),
            input("delegated task", InputRole::User),
            input("third human", InputRole::User),
        ];
        let (light, full) = build_classifier_context(&messages.iter().collect::<Vec<_>>(), Some(2));
        for context in [light, full] {
            assert!(context.contains("[User]\nfirst human"));
            assert!(context.contains("[User]\nsecond human"));
            assert!(context.contains("[User]\nthird human"));
            assert!(context.contains(&format!("{DELEGATED_CONTEXT_LABEL}\ndelegated task")));
        }
    }

    /// Returns each verdict kind based on the tool name, so the partitioning
    /// itself can be exercised independently of any work mode's rules.
    struct MockClassifier;
    impl Classifier for MockClassifier {
        fn classify(&self, name: &str, _args: &str) -> Verdict {
            match name {
                "allow_me" => Verdict::Allow,
                "deny_me" => Verdict::Deny {
                    reason: "nope".into(),
                },
                _ => Verdict::Ask {
                    reason: "confirm?".into(),
                },
            }
        }
    }

    #[test]
    fn denial_categories_have_exact_actionable_text() {
        let call = call("command", "{}");
        for (output, expected) in [
            (
                classifier_denied_output(&call, "unsafe"),
                "Blocked by the safety classifier (not run): unsafe. Do not retry the same action; choose a safer alternative or ask the user.",
            ),
            (
                classifier_error_output(&call, "timeout"),
                "Not run: the safety classifier failed (timeout); this is NOT a policy denial. You may retry once.",
            ),
            (
                auto_ask_output(&call),
                "Not run: the safety classifier was unsure, and Auto mode never asks the user. Explain the action and ask the user to approve it or to switch modes.",
            ),
            (
                subagent_review_cancelled_output(&call),
                "Not run: the approval request was withdrawn because this sub-agent was cancelled.",
            ),
            (
                user_denied_output(&call, None),
                "The user explicitly denied this command call (it was not run). No reason was given. Do not retry the same call; ask the user how to proceed or try a different approach.",
            ),
            (
                user_denied_output(&call, Some("not needed")),
                "The user explicitly denied this command call (it was not run). User reason: not needed. Do not retry the same call; ask the user how to proceed or try a different approach.",
            ),
        ] {
            assert!(output.failed);
            assert_eq!(output.param.call_id, call.call_id);
            let FunctionCallOutput::Text(text) = output.param.output else {
                panic!("expected text")
            };
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn approval_unavailable_names_the_execution_context() {
        let call = call("command", "{}");
        for context in ["non-interactive", "headless", "sub-agent"] {
            let output = approval_unavailable_output(&call, context);
            assert!(output.failed);
            let FunctionCallOutput::Text(text) = output.param.output else {
                panic!("expected text")
            };
            assert_eq!(
                text,
                format!(
                    "Not run: this action needs user approval, but no user is available here ({context}). Report this to the parent or the user instead of retrying."
                )
            );
        }
    }

    #[test]
    fn empty_user_reason_is_not_fabricated() {
        let call = call("command", "{}");
        for reason in [None, Some(""), Some("   ")] {
            let output = user_denied_output(&call, reason);
            let FunctionCallOutput::Text(text) = output.param.output else {
                panic!("expected text")
            };
            assert!(text.contains("No reason was given."));
            assert!(!text.contains("User reason:"));
            assert!(!text.contains("classifier"));
        }
    }

    #[test]
    fn classify_sync_partitions_by_verdict() {
        // Each verdict lands in its own bucket, preserving the call.
        let calls = vec![
            call("allow_me", "{}"),
            call("deny_me", "{}"),
            call("ask_me", "{}"),
        ];
        let cancel = CancellationToken::new();
        let outcome = classify_sync(&MockClassifier, &calls, &cancel).expect("not cancelled");
        assert_eq!(outcome.allowed.len(), 1);
        assert_eq!(outcome.allowed[0].name, "allow_me");
        assert_eq!(outcome.denied.len(), 1, "deny_me denied");
        assert_eq!(outcome.ask.len(), 1);
        assert_eq!(outcome.ask[0].0.name, "ask_me");
    }

    #[test]
    fn classify_sync_returns_none_when_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(classify_sync(&MockClassifier, &[call("ask_me", "{}")], &cancel).is_none());
    }

    #[test]
    fn classifier_receives_explicit_workspace_and_filesystem_scope() {
        let context = "Working directory: /child/workspace\nFilesystem scope: {\"read\":[],\"write\":[\"output\"]}";
        let (light, full) = with_security_context(build_classifier_context(&[], None), context);
        assert!(light.starts_with(context));
        assert!(full.starts_with(context));
        assert!(
            !build_classifier_context(&[], None)
                .0
                .contains("Working directory:")
        );
    }

    #[test]
    fn build_classifier_context_transcribes_the_conversation() {
        let user = MessageItem::Input(async_openai::types::responses::InputItem::Item(
            async_openai::types::responses::Item::Message(ApiMessageItem::Input(InputMessage {
                content: vec![InputContent::InputText("please build it".into())],
                role: InputRole::User,
                status: Some(OutputStatus::Completed),
            })),
        ));
        let tool_call = MessageItem::Output(OutputItem::FunctionCall(call(
            "command",
            "{\"command\":\"make\"}",
        )));
        let items: Vec<&MessageItem> = vec![&user, &tool_call];
        let (light, full) = build_classifier_context(&items, None);
        assert!(light.contains("please build it"), "light: {light}");
        assert!(full.contains("[User]"), "full has user: {full}");
        assert!(
            full.contains("[Tool call: command]"),
            "full has call: {full}"
        );
        assert!(full.contains("make"), "full has args: {full}");
    }
}
