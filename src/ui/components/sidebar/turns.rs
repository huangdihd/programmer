//! Pure projections of persisted conversation entries; no UI or memory-store state.

use std::collections::HashMap;

use async_openai::types::responses::{
    EasyInputContent, FunctionCallOutput, InputContent, InputItem, InputRole, Item,
    MessageItem as ApiMessageItem, OutputItem, Role,
};

use crate::response::message_item::MessageItem;
use crate::ui::components::messages::recall_message::RecallMessage;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnSummary {
    pub(crate) start_index: usize,
    /// Exclusive, so a live turn ends at the current entry count.
    pub(crate) end_index: usize,
    pub(crate) prompt: String,
    pub(crate) memories: Vec<RecallSummary>,
    pub(crate) approvals: Vec<ApprovalSummary>,
    pub(crate) system_events: Vec<SystemEventSummary>,
    pub(crate) memory_writes: Vec<MemoryWriteSummary>,
    pub(crate) usage: Option<TurnUsage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecallSummary {
    pub(crate) entry_index: usize,
    pub(crate) body: String,
    pub(crate) count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApprovalSummary {
    pub(crate) entry_index: usize,
    pub(crate) tool_name: String,
    /// Original arguments, not a re-created or inferred authorization request.
    pub(crate) parameters: String,
    pub(crate) label: String,
    pub(crate) reason: Option<String>,
    /// Tool failure does not imply denial: the approval label remains authoritative.
    pub(crate) failed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SystemEventSummary {
    pub(crate) entry_index: usize,
    pub(crate) label: String,
    pub(crate) text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MemoryWriteSummary {
    pub(crate) entry_index: usize,
    pub(crate) action: String,
    pub(crate) content: Option<String>,
    pub(crate) scope: Option<String>,
    pub(crate) result: Option<String>,
    /// None means no recorded result, not success.
    pub(crate) failed: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TurnUsage {
    pub(crate) input: u64,
    pub(crate) cached: u64,
    pub(crate) output: u64,
    pub(crate) total: u64,
    pub(crate) recall: Option<usize>,
}

/// Only actual user messages start turns. Preamble entries belong to no turn.
/// Compaction and usage records remain within the user turn that produced them.
pub(crate) fn turn_index_for_entry(entries: &[MessageItem], index: usize) -> Option<usize> {
    if index >= entries.len() {
        return None;
    }
    entries[..=index]
        .iter()
        .filter(|entry| user_prompt(entry).is_some())
        .count()
        .checked_sub(1)
}

#[cfg(test)]
pub(crate) fn summarize_turns(entries: &[MessageItem]) -> Vec<TurnSummary> {
    let mut turns: Vec<TurnSummary> = Vec::new();
    // Match by call id rather than adjacency: parallel results can arrive out of order.
    let calls: HashMap<_, _> = entries
        .iter()
        .filter_map(|entry| {
            let MessageItem::Output(OutputItem::FunctionCall(call)) = entry else {
                return None;
            };
            Some((call.call_id.as_str(), call))
        })
        .collect();
    let results: HashMap<_, _> = entries
        .iter()
        .filter_map(|entry| {
            let MessageItem::ToolOutput { output, failed, .. } = entry else {
                return None;
            };
            Some((output.call_id.as_str(), (output, *failed)))
        })
        .collect();

    for (entry_index, entry) in entries.iter().enumerate() {
        if let Some(prompt) = user_prompt(entry) {
            if let Some(previous) = turns.last_mut() {
                previous.end_index = entry_index;
            }
            turns.push(TurnSummary {
                start_index: entry_index,
                end_index: entries.len(),
                prompt,
                memories: Vec::new(),
                approvals: Vec::new(),
                system_events: Vec::new(),
                memory_writes: Vec::new(),
                usage: None,
            });
            continue;
        }
        let Some(turn) = turns.last_mut() else {
            continue;
        };
        match entry {
            MessageItem::Input(input) => {
                if let Some(recall) = RecallMessage::from_input(input) {
                    turn.memories.push(RecallSummary {
                        entry_index,
                        body: recall.body().to_owned(),
                        count: recall.count(),
                    });
                }
            }
            MessageItem::Output(OutputItem::FunctionCall(call)) if call.name == "memory" => {
                let Ok(arguments) = serde_json::from_str::<serde_json::Value>(&call.arguments)
                else {
                    continue;
                };
                let Some(action @ ("remember" | "update" | "forget")) =
                    arguments.get("action").and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                let result = results.get(call.call_id.as_str());
                turn.memory_writes.push(MemoryWriteSummary {
                    entry_index,
                    action: action.to_owned(),
                    content: arguments
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    scope: arguments
                        .get("scope")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    result: result
                        .and_then(|(output, _)| output_text(&output.output))
                        .map(str::to_owned),
                    failed: result.map(|(_, failed)| *failed),
                });
            }
            MessageItem::ToolOutput {
                output,
                failed,
                approval_label,
            } => {
                if let Some(label) = approval_label {
                    let call = calls.get(output.call_id.as_str());
                    turn.approvals.push(ApprovalSummary {
                        entry_index,
                        tool_name: call
                            .map_or_else(|| output.call_id.clone(), |call| call.name.clone()),
                        parameters: call.map_or_else(String::new, |call| call.arguments.clone()),
                        label: label.clone(),
                        reason: approval_reason(label, &output.output),
                        failed: *failed,
                    });
                }
                if let Some(text) = output_text(&output.output) {
                    // This delimiter is written by inject_post_edit_feedback, not a
                    // guess based on whether an arbitrary result mentions diagnostics.
                    for feedback in text.split("\n\n--- Post-edit check ---\n").skip(1) {
                        turn.system_events.push(SystemEventSummary {
                            entry_index,
                            label: "Post-edit check".into(),
                            text: feedback.to_owned(),
                        });
                    }
                }
            }
            MessageItem::Usage(input, output, cached, recall) => {
                let usage = turn.usage.get_or_insert_with(TurnUsage::default);
                usage.input += u64::from(*input);
                usage.output += u64::from(*output);
                usage.cached += u64::from(*cached);
                usage.total = usage.input + usage.output;
                // Multiple completed runs may share a user entry. Unknown recall
                // counts stay unknown unless an actual recorded count is present.
                if let Some(count) = recall {
                    usage.recall = Some(usage.recall.unwrap_or(0).saturating_add(*count));
                }
            }
            MessageItem::Compacted { summary } => {
                push_event(turn, entry_index, "Compacted", summary)
            }
            MessageItem::Meta { label, text } => push_event(turn, entry_index, label, text),
            MessageItem::Error(text) => push_event(turn, entry_index, "Error", text),
            MessageItem::OpenAIError(error) => {
                push_event(turn, entry_index, "API error", &error.to_string())
            }
            MessageItem::Warning(text) => push_event(turn, entry_index, "Warning", text),
            MessageItem::Info(text) => push_event(turn, entry_index, "Info", text),
            _ => {}
        }
    }
    turns
}

#[derive(Debug, Default)]
pub(crate) struct TurnAccumulator {
    pub(crate) turns: Vec<TurnSummary>,
    length: usize,
    calls: HashMap<String, (String, String)>,
    results: HashMap<String, (Option<String>, bool)>,
    approvals: HashMap<String, Vec<(usize, usize)>>,
    writes: HashMap<String, Vec<(usize, usize)>>,
}

impl TurnAccumulator {
    pub(crate) fn append(&mut self, entries: &[MessageItem]) {
        for entry in entries {
            let entry_index = self.length;
            self.length += 1;
            if let Some(prompt) = user_prompt(entry) {
                if let Some(previous) = self.turns.last_mut() {
                    previous.end_index = entry_index;
                }
                self.turns.push(TurnSummary {
                    start_index: entry_index,
                    end_index: self.length,
                    prompt,
                    memories: Vec::new(),
                    approvals: Vec::new(),
                    system_events: Vec::new(),
                    memory_writes: Vec::new(),
                    usage: None,
                });
                continue;
            }
            // Last record wins, including records arriving after their consumer
            // or before the first user turn, just like the full projection.
            match entry {
                MessageItem::Output(OutputItem::FunctionCall(call)) => {
                    self.calls.insert(
                        call.call_id.clone(),
                        (call.name.clone(), call.arguments.clone()),
                    );
                    if let Some(locations) = self.approvals.get(&call.call_id) {
                        for &(turn, approval) in locations {
                            let approval = &mut self.turns[turn].approvals[approval];
                            approval.tool_name.clone_from(&call.name);
                            approval.parameters.clone_from(&call.arguments);
                        }
                    }
                }
                MessageItem::ToolOutput { output, failed, .. } => {
                    let text = output_text(&output.output).map(str::to_owned);
                    self.results
                        .insert(output.call_id.clone(), (text.clone(), *failed));
                    if let Some(locations) = self.writes.get(&output.call_id) {
                        for &(turn, write) in locations {
                            let write = &mut self.turns[turn].memory_writes[write];
                            write.result.clone_from(&text);
                            write.failed = Some(*failed);
                        }
                    }
                }
                _ => {}
            }
            let turn_index = self.turns.len().saturating_sub(1);
            let Some(turn) = self.turns.last_mut() else {
                continue;
            };
            turn.end_index = self.length;
            match entry {
                MessageItem::Input(input) => {
                    if let Some(recall) = RecallMessage::from_input(input) {
                        turn.memories.push(RecallSummary {
                            entry_index,
                            body: recall.body().to_owned(),
                            count: recall.count(),
                        });
                    }
                }
                MessageItem::Output(OutputItem::FunctionCall(call)) if call.name == "memory" => {
                    let Ok(arguments) = serde_json::from_str::<serde_json::Value>(&call.arguments)
                    else {
                        continue;
                    };
                    let Some(action @ ("remember" | "update" | "forget")) =
                        arguments.get("action").and_then(serde_json::Value::as_str)
                    else {
                        continue;
                    };
                    self.writes
                        .entry(call.call_id.clone())
                        .or_default()
                        .push((turn_index, turn.memory_writes.len()));
                    let result = self.results.get(&call.call_id);
                    turn.memory_writes.push(MemoryWriteSummary {
                        entry_index,
                        action: action.to_owned(),
                        content: arguments
                            .get("content")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        scope: arguments
                            .get("scope")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        result: result.and_then(|(text, _)| text.clone()),
                        failed: result.map(|(_, failed)| *failed),
                    });
                }
                MessageItem::ToolOutput {
                    output,
                    failed,
                    approval_label,
                } => {
                    if let Some(label) = approval_label {
                        self.approvals
                            .entry(output.call_id.clone())
                            .or_default()
                            .push((turn_index, turn.approvals.len()));
                        let call = self.calls.get(&output.call_id);
                        turn.approvals.push(ApprovalSummary {
                            entry_index,
                            tool_name: call
                                .map_or_else(|| output.call_id.clone(), |(name, _)| name.clone()),
                            parameters: call
                                .map_or_else(String::new, |(_, arguments)| arguments.clone()),
                            label: label.clone(),
                            reason: approval_reason(label, &output.output),
                            failed: *failed,
                        });
                    }
                    if let Some(text) = output_text(&output.output) {
                        for feedback in text.split("\n\n--- Post-edit check ---\n").skip(1) {
                            push_event(turn, entry_index, "Post-edit check", feedback);
                        }
                    }
                }
                MessageItem::Usage(input, output, cached, recall) => {
                    let usage = turn.usage.get_or_insert_with(TurnUsage::default);
                    usage.input += u64::from(*input);
                    usage.output += u64::from(*output);
                    usage.cached += u64::from(*cached);
                    usage.total = usage.input + usage.output;
                    if let Some(count) = recall {
                        usage.recall = Some(usage.recall.unwrap_or(0).saturating_add(*count));
                    }
                }
                MessageItem::Compacted { summary } => {
                    push_event(turn, entry_index, "Compacted", summary)
                }
                MessageItem::Meta { label, text } => push_event(turn, entry_index, label, text),
                MessageItem::Error(text) => push_event(turn, entry_index, "Error", text),
                MessageItem::OpenAIError(error) => {
                    push_event(turn, entry_index, "API error", &error.to_string())
                }
                MessageItem::Warning(text) => push_event(turn, entry_index, "Warning", text),
                MessageItem::Info(text) => push_event(turn, entry_index, "Info", text),
                _ => {}
            }
        }
    }
}

fn push_event(turn: &mut TurnSummary, entry_index: usize, label: &str, text: &str) {
    turn.system_events.push(SystemEventSummary {
        entry_index,
        label: label.to_owned(),
        text: text.to_owned(),
    });
}

fn approval_reason(label: &str, output: &FunctionCallOutput) -> Option<String> {
    // A failed approved tool is not a denial. Only recorded blocking labels
    // justify treating output as an authorization explanation.
    let blocked = label.starts_with('✖')
        || label.starts_with('❌')
        || label.starts_with("denied")
        || label.starts_with("blocked")
        || label.starts_with("not executed");
    if blocked
        && let Some(line) =
            output_text(output).and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
    {
        return Some(line.to_owned());
    }
    label.split_once(" — ").map(|(_, reason)| reason.to_owned())
}

fn output_text(output: &FunctionCallOutput) -> Option<&str> {
    match output {
        FunctionCallOutput::Text(text) => Some(text),
        _ => None,
    }
}

fn user_prompt(entry: &MessageItem) -> Option<String> {
    let MessageItem::Input(input) = entry else {
        return None;
    };
    match input {
        InputItem::EasyMessage(message) if message.role == Role::User => {
            Some(match &message.content {
                EasyInputContent::Text(text) => text.clone(),
                EasyInputContent::ContentList(parts) => text_parts(parts),
            })
        }
        InputItem::Item(Item::Message(ApiMessageItem::Input(message)))
            if message.role == InputRole::User =>
        {
            Some(text_parts(&message.content))
        }
        _ => None,
    }
}

fn text_parts(parts: &[InputContent]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            InputContent::InputText(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::responses::FunctionCallOutputItemParam;

    fn input(role: &str, text: &str) -> MessageItem {
        MessageItem::Input(InputItem::EasyMessage(
            serde_json::from_value(serde_json::json!({
                "role": role, "content": text
            }))
            .unwrap(),
        ))
    }

    fn call(id: &str, name: &str, arguments: &str) -> MessageItem {
        MessageItem::Output(OutputItem::FunctionCall(
            serde_json::from_value(serde_json::json!({
                "id": format!("item_{id}"), "call_id": id, "name": name,
                "arguments": arguments, "status": "completed"
            }))
            .unwrap(),
        ))
    }

    fn result(id: &str, text: &str, failed: bool, label: Option<&str>) -> MessageItem {
        MessageItem::ToolOutput {
            output: FunctionCallOutputItemParam {
                call_id: id.into(),
                output: FunctionCallOutput::Text(text.into()),
                id: None,
                status: None,
            },
            failed,
            approval_label: label.map(str::to_owned),
        }
    }

    #[test]
    fn incremental_projection_matches_every_full_prefix() {
        let entries = vec![
            result("pre", "early", false, None),
            input("user", "first"),
            call(
                "memory",
                "memory",
                r#"{"action":"remember","content":"fact"}"#,
            ),
            result(
                "late",
                "approved\n\n--- Post-edit check ---\nfeedback",
                false,
                Some("approved by user"),
            ),
            MessageItem::Usage(10, 20, 3, Some(2)),
            input("user", "second"),
            result("memory", "old", false, None),
            call("late", "command", "old arguments"),
            result("memory", "new", true, None),
            call("late", "write_file", "new arguments"),
            MessageItem::Warning("warning".into()),
            MessageItem::Compacted {
                summary: "summary".into(),
            },
        ];
        let mut incremental = TurnAccumulator::default();
        for end in 1..=entries.len() {
            incremental.append(&entries[end - 1..end]);
            assert_eq!(
                incremental.turns,
                summarize_turns(&entries[..end]),
                "prefix {end}"
            );
            assert_eq!(incremental.length, end);
        }
    }

    #[test]
    #[ignore]
    fn benchmark_incremental_turns() {
        let mut entries = Vec::new();
        for index in 0..2000 {
            entries.push(input("user", &format!("turn {index}")));
            entries.push(result(
                &index.to_string(),
                &"x".repeat(10 * 1024),
                false,
                None,
            ));
        }
        let mut accumulator = TurnAccumulator::default();
        accumulator.append(&entries);
        entries.push(MessageItem::Info("new".into()));
        let start = std::time::Instant::now();
        let full = summarize_turns(&entries);
        eprintln!("20MB turns old full append: {:?}", start.elapsed());
        let start = std::time::Instant::now();
        accumulator.append(&entries[entries.len() - 1..]);
        eprintln!("20MB turns incremental append: {:?}", start.elapsed());
        assert_eq!(full, accumulator.turns);
    }

    #[test]
    fn cross_turn_late_and_duplicate_pairs_use_the_last_record() {
        let entries = vec![
            input("user", "first"),
            call(
                "memory",
                "memory",
                r#"{"action":"remember","content":"fact"}"#,
            ),
            result("late", "approved", false, Some("approved by user")),
            input("user", "second"),
            result("memory", "old", false, None),
            call("late", "command", "old arguments"),
            result("memory", "new", true, None),
            call("late", "write_file", "new arguments"),
        ];
        let turns = summarize_turns(&entries);
        assert_eq!(turns[0].memory_writes[0].result.as_deref(), Some("new"));
        assert_eq!(turns[0].memory_writes[0].failed, Some(true));
        assert_eq!(turns[0].approvals[0].tool_name, "write_file");
        assert_eq!(turns[0].approvals[0].parameters, "new arguments");
    }

    #[test]
    fn only_users_start_turns_and_ranges_cover_live_turns() {
        let entries = vec![
            input("system", "setup"),
            input("developer", "instructions"),
            input("user", "first"),
            MessageItem::Usage(1, 2, 0, None),
            MessageItem::Compacted {
                summary: "summary".into(),
            },
            input("assistant", "not a user"),
            input("user", ""),
            MessageItem::Warning("live".into()),
        ];
        let turns = summarize_turns(&entries);
        assert_eq!(turns.len(), 2);
        assert_eq!((turns[0].start_index, turns[0].end_index), (2, 6));
        assert_eq!((turns[1].start_index, turns[1].end_index), (6, 8));
        assert_eq!(turns[1].prompt, "");
        assert_eq!(turns[1].usage, None);
        for (index, expected) in [
            None,
            None,
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(1),
            Some(1),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(turn_index_for_entry(&entries, index), expected);
        }
        assert!(summarize_turns(&[]).is_empty());
        assert!(summarize_turns(&entries[..2]).is_empty());
    }

    #[test]
    fn structured_users_preserve_all_text_and_image_only_turns() {
        let mut entries = Vec::new();
        for content in [
            serde_json::json!([{"type":"input_text","text":"one"},{"type":"input_text","text":"two"}]),
            serde_json::json!([{"type":"input_image","image_url":"https://example.com/a.png","detail":"auto"}]),
        ] {
            entries.push(MessageItem::Input(InputItem::Item(Item::Message(
                ApiMessageItem::Input(
                    serde_json::from_value(serde_json::json!({"role":"user","content":content}))
                        .unwrap(),
                ),
            ))));
        }
        let turns = summarize_turns(&entries);
        assert_eq!(turns[0].prompt, "one\ntwo");
        assert_eq!(turns[1].prompt, "");
    }

    #[test]
    fn recall_uses_existing_parser_and_never_reloads_mutable_memory() {
        let body = "- [Preference] (saved yesterday) original\ncontinued\n";
        let snapshot = format!(
            "<!-- programmer-associated-memory-ids: [\"old\"] -->\n<!-- programmer-associated-memory: persistent recalled context -->\nRelevant memories from previous sessions:\n{body}"
        );
        let entries = vec![
            input("user", "go"),
            input("developer", &snapshot),
            input("system", &snapshot),
            input("developer", "unrelated"),
        ];
        let turns = summarize_turns(&entries);
        assert_eq!(
            turns[0].memories,
            vec![RecallSummary {
                entry_index: 1,
                body: body.into(),
                count: 1
            }]
        );
    }

    #[test]
    fn approvals_keep_real_labels_and_pair_out_of_order_results() {
        let entries = vec![
            input("user", "go"),
            call("a", "command", r#"{"command":"pwd"}"#),
            call("b", "write_file", r#"{"path":"a"}"#),
            result("b", "failed write", true, Some("approved by Auto mode")),
            result(
                "a",
                "not run",
                true,
                Some("✖ denied by user — User reason: no thanks."),
            ),
            result("missing", "orphan", false, Some("approved by user")),
            result("unlabelled", "failed", true, None),
        ];
        let turns = summarize_turns(&entries);
        let approvals = &turns[0].approvals;
        assert_eq!(approvals.len(), 3);
        assert_eq!(approvals[0].tool_name, "write_file");
        assert_eq!(approvals[0].label, "approved by Auto mode");
        assert_eq!(approvals[0].reason, None);
        assert_eq!(approvals[1].tool_name, "command");
        assert_eq!(approvals[1].parameters, r#"{"command":"pwd"}"#);
        assert_eq!(approvals[1].reason.as_deref(), Some("not run"));
        assert_eq!(approvals[2].tool_name, "missing");
    }

    #[test]
    fn approval_reasons_come_from_real_denial_and_interruption_producers() {
        use crate::classifier::{Classifier, PlanPlanningClassifier, Verdict};
        use crate::runner::classify::{classifier_denied_output, user_denied_output};
        use crate::tool_outcome::{CallInterruption, interrupted_call};

        let MessageItem::Output(OutputItem::FunctionCall(call)) = call("a", "command", "{}") else {
            unreachable!();
        };
        let Verdict::Deny { reason } = PlanPlanningClassifier.classify(&call.name, &call.arguments)
        else {
            panic!("planning must deny command execution");
        };
        let outputs = [
            user_denied_output(&call, Some("not needed")),
            user_denied_output(&call, None),
            classifier_denied_output(&call, "unsafe write"),
            classifier_denied_output(&call, &reason),
        ];
        for output in outputs {
            let text = output_text(&output.param.output).unwrap();
            let label = output.approval_label.as_deref().unwrap();
            assert_eq!(
                approval_reason(label, &output.param.output).as_deref(),
                text.lines().next()
            );
        }
        let interruption = CallInterruption::ApplicationClosed;
        let text = interrupted_call(&call, &interruption);
        assert_eq!(
            approval_reason(
                &interruption.approval_label(),
                &FunctionCallOutput::Text(format!("\n{text}\nextra detail"))
            ),
            Some(text),
        );
        assert_eq!(
            approval_reason(
                "approved by Auto mode",
                &FunctionCallOutput::Text("command failed".into())
            ),
            None
        );
        assert_eq!(
            approval_reason(
                "❌ denied by classifier — recorded reason",
                &FunctionCallOutput::Text(String::new())
            ),
            Some("recorded reason".into())
        );
    }

    #[test]
    fn memory_mutations_have_actual_actions_results_and_pending_state() {
        let entries = vec![
            input("user", "go"),
            call(
                "r",
                "memory",
                r#"{"action":"remember","scope":"project","content":"fact"}"#,
            ),
            call("u", "memory", r#"{"action":"update","content":"new"}"#),
            call("f", "memory", r#"{"action":"forget","id":"old"}"#),
            call("read", "memory", r#"{"action":"recall"}"#),
            call("list", "memory", r#"{"action":"list"}"#),
            call("bad", "memory", "broken"),
            call("other", "command", r#"{"action":"remember"}"#),
            result("u", "not found", true, None),
            result("r", "Remembered project memory original: fact", false, None),
        ];
        let turns = summarize_turns(&entries);
        let writes = &turns[0].memory_writes;
        assert_eq!(writes.len(), 3);
        assert_eq!(writes[0].action, "remember");
        assert_eq!(writes[0].scope.as_deref(), Some("project"));
        assert_eq!(writes[0].content.as_deref(), Some("fact"));
        assert_eq!(writes[0].failed, Some(false));
        assert_eq!(
            writes[0].result.as_deref(),
            Some("Remembered project memory original: fact")
        );
        assert_eq!(writes[1].failed, Some(true));
        assert_eq!(writes[2].action, "forget");
        assert_eq!(writes[2].failed, None);
        assert_eq!(writes[2].result, None);
    }

    #[test]
    fn system_events_preserve_labels_and_embedded_post_edit_feedback() {
        let entries = vec![
            input("user", "go"),
            MessageItem::Compacted {
                summary: "full summary".into(),
            },
            MessageItem::Meta {
                label: "▸ System".into(),
                text: "full meta".into(),
            },
            result(
                "edit",
                "ok\n\n--- Post-edit check ---\nbuild failed\n\n--- Post-edit check ---\nretry passed",
                false,
                None,
            ),
            MessageItem::Error("error".into()),
            MessageItem::Warning("warning".into()),
            MessageItem::Info("info".into()),
            result("plain", "mentions diagnostics only", false, None),
        ];
        let turns = summarize_turns(&entries);
        let events = &turns[0].system_events;
        assert_eq!(events.len(), 7);
        assert_eq!(events[0].text, "full summary");
        assert_eq!(events[1].label, "▸ System");
        assert_eq!(events[2].text, "build failed");
        assert_eq!(events[3].text, "retry passed");
        assert_eq!(events[4].label, "Error");
        assert_eq!(events[5].label, "Warning");
    }

    #[test]
    fn usage_keeps_cached_subset_and_unknown_recall_distinct_from_zero() {
        let entries = vec![
            input("user", "first"),
            MessageItem::Usage(u32::MAX, u32::MAX, 30, None),
            MessageItem::Usage(10, 20, 4, Some(0)),
            input("user", "second"),
            MessageItem::Usage(1, 2, 0, None),
            input("user", "third"),
            MessageItem::Usage(1, 2, 1, Some(2)),
        ];
        let turns = summarize_turns(&entries);
        assert_eq!(
            turns[0].usage,
            Some(TurnUsage {
                input: u64::from(u32::MAX) + 10,
                output: u64::from(u32::MAX) + 20,
                cached: 34,
                total: 2 * u64::from(u32::MAX) + 30,
                recall: Some(0),
            })
        );
        assert_eq!(turns[1].usage.as_ref().unwrap().recall, None);
        assert_eq!(turns[2].usage.as_ref().unwrap().recall, Some(2));
    }
}
