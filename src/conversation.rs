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

//! The UI-free conversation model: the list of [`MessageItem`]s that is both
//! the record of a session and the source of the API request history, plus the
//! accumulated token usage of the current turn.
//!
//! This is deliberately independent of any rendering: [`ConversationPanel`]
//! embeds a `Conversation` and adds the view state (scroll, folding, selection)
//! on top, while the headless agent runner drives a bare `Conversation`. The
//! history-shaping logic in [`Conversation::to_input_param`] — call/output
//! grouping, orphaned-call synthesis, and the compaction boundary — is the one
//! piece both paths must agree on exactly, so it lives here once.
//!
//! [`ConversationPanel`]: crate::ui::components::conversation_panel::conversation_panel::ConversationPanel

use crate::prompts::{DEFAULT_SOUL, SYSTEM_PROMPT};
use crate::response::message_item::MessageItem;
use async_openai::error::OpenAIError;
use async_openai::types::responses::MessageItem as ApiMessageItem;
use async_openai::types::responses::{
    EasyInputContent, FunctionCallOutput, FunctionCallOutputItemParam, InputContent, InputItem,
    InputMessage, InputParam, InputRole, InputTextContent, Item, OutputItem, OutputStatus,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// The conversation history and turn-usage counter, free of any UI state.
#[derive(Clone, Debug)]
pub struct Conversation {
    /// Workspace advertised by the stable system prefix until compaction.
    system_prompt_workspace: PathBuf,
    /// Workspace used by the current run, which may change on continuation.
    actual_workspace: PathBuf,
    /// Snapshot locale and workspace instead of consulting process state per request.
    system_environment_info: String,
    /// Every message in the conversation, in order. Rendered by the panel and
    /// mapped to API input items by [`Conversation::to_input_param`].
    pub(crate) items: Vec<MessageItem>,
    /// Set only when seeding an in-process child; never inferred from message text.
    pub(crate) delegated_task_index: Option<usize>,
    /// Accumulated token usage `(input, output, cached input)` across all
    /// responses in the current turn (a turn may span multiple responses when
    /// tool calls are involved). Flushed to a [`MessageItem::Usage`] at turn end.
    pub accumulated_usage: (u32, u32, u32),
    /// Responses without usable accounting: (missing usage, all-zero usage).
    unavailable_usage: (usize, usize),
    /// Top-K results returned by automatic association for this turn.
    pub recalled_memories: Option<usize>,
    /// Provider-reported input tokens for the most recent individual model
    /// request. This is the best available proxy for the next context size;
    /// provider tokenization and pending input make exact prediction impossible.
    pub last_request_input_tokens: Option<u32>,
    /// Bumped whenever an *existing* item is mutated in place (or the list is
    /// replaced wholesale), as opposed to appended to. The renderer's cache is
    /// keyed by item index, so appends are naturally cache-coherent — this
    /// counter is how it notices in-place edits (e.g. the runner folding
    /// post-edit diagnostics into a tool output) now that the runner writes to
    /// the conversation without going through the panel.
    pub(crate) mutation_version: u64,
    compacted_items: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub turns: usize,
    pub last_turn: Option<(u32, u32, u32)>,
    pub last_request_input_tokens: Option<u32>,
}

impl UsageSummary {
    pub fn total_tokens(self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

impl Default for Conversation {
    fn default() -> Self {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("unknown"));
        Self::new_in(workspace)
    }
}

impl Conversation {
    pub fn new_in(workspace: PathBuf) -> Self {
        Self {
            system_environment_info: crate::tools::environment_info_for_workspace(&workspace),
            system_prompt_workspace: workspace.clone(),
            actual_workspace: workspace,
            items: Vec::new(),
            delegated_task_index: None,
            accumulated_usage: (0, 0, 0),
            unavailable_usage: (0, 0),
            recalled_memories: None,
            last_request_input_tokens: None,
            mutation_version: 0,
            compacted_items: 0,
        }
    }
}

impl Conversation {
    pub fn workspace(&self) -> &std::path::Path {
        &self.actual_workspace
    }

    /// Initialize a newly spawned conversation before its first request.
    pub fn initialize_workspace(&mut self, workspace: PathBuf) {
        self.actual_workspace = workspace;
        self.refresh_system_workspace();
    }

    /// Continue in a new workspace without invalidating the cached system prefix.
    pub fn set_workspace(&mut self, workspace: PathBuf) {
        self.actual_workspace = workspace;
    }

    fn refresh_system_workspace(&mut self) {
        self.system_prompt_workspace = self.actual_workspace.clone();
        self.system_environment_info =
            crate::tools::environment_info_for_workspace(&self.system_prompt_workspace);
    }

    pub fn new() -> Self {
        Conversation::default()
    }

    /// Appends a tool result so it is both rendered and sent back to the model
    /// on the next request. The `failed` flag is authoritative (reported by the
    /// tool via [`crate::tools::run_tool_call`]), stored alongside the output so
    /// renderers and the classifier never re-parse the text for an `error:`
    /// prefix.
    pub fn add_tool_output(&mut self, output: crate::tools::ToolOutput) {
        self.items.push(MessageItem::ToolOutput {
            output: output.param,
            failed: output.failed,
            approval_label: output.approval_label,
        });
    }

    /// Append text to the stored output of the tool call identified by
    /// `call_id`, so post-edit feedback (diagnostics) renders inside that call's
    /// result — visible when the user expands it — and is sent to the model as
    /// part of the tool result. Returns whether a matching output was found.
    ///
    /// This is the one place `items` is mutated rather than appended;
    /// `mutation_version` is bumped so the renderer drops its cached layout.
    pub fn append_to_tool_output(&mut self, call_id: &str, extra: &str) -> bool {
        let index = self.items.iter().position(|item| matches!(item, MessageItem::ToolOutput { output, .. } if output.call_id == call_id));
        index.is_some_and(|index| self.append_to_tool_output_at(index, extra))
    }

    pub(crate) fn append_to_tool_output_at(&mut self, index: usize, extra: &str) -> bool {
        if let Some(MessageItem::ToolOutput { output, .. }) = self.items.get_mut(index) {
            match &mut output.output {
                FunctionCallOutput::Text(text) => text.push_str(extra),
                FunctionCallOutput::Content(content) => {
                    content.push(InputContent::InputText(InputTextContent {
                        text: extra.trim_start().to_string(),
                    }));
                }
            }
            self.mutation_version += 1;
            return true;
        }
        false
    }

    pub fn add_input_message(&mut self, input_message_item: ApiMessageItem) {
        self.items
            .push(MessageItem::Input(InputItem::Item(Item::from(
                input_message_item,
            ))));
    }

    /// Append a parent's follow-up without promoting it to human authorization.
    /// The original delegated task keeps its index; the role survives persistence.
    pub(crate) fn add_delegated_input(&mut self, text: impl Into<String>) {
        self.add_input_message(ApiMessageItem::Input(InputMessage {
            content: vec![InputContent::InputText(
                format!(
                    "[Parent agent follow-up — not a human message]\n{}",
                    text.into()
                )
                .into(),
            )],
            role: InputRole::Developer,
            status: Some(OutputStatus::Completed),
        }));
    }

    /// Push a raw output item produced by the model (message, reasoning, or a
    /// function call) into the history.
    pub fn add_output(&mut self, output: OutputItem) {
        self.items.push(MessageItem::Output(output));
    }

    pub fn add_error(&mut self, openai_error: OpenAIError) {
        // Non-conforming providers send error payloads the stream parser can't
        // deserialize; surface the embedded API error message instead of the
        // raw "missing field" noise when the payload is recognizable.
        if let OpenAIError::JSONDeserialize(_, content) = &openai_error
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(content)
            && let Some(message) = value
                .get("message")
                .or_else(|| value.get("error").and_then(|e| e.get("message")))
                .and_then(|m| m.as_str())
        {
            let code = value
                .get("code")
                .or_else(|| value.get("error").and_then(|e| e.get("code")))
                .and_then(|c| c.as_str())
                .unwrap_or("api error");
            self.add_error_string(format!("{code}: {message}"));
            return;
        }
        self.items
            .push(MessageItem::OpenAIError(std::sync::Arc::new(openai_error)));
    }

    pub fn add_error_string(&mut self, message: impl Into<String>) {
        self.items.push(MessageItem::Error(message.into()));
    }

    pub fn add_info_string(&mut self, message: impl Into<String>) {
        self.items.push(MessageItem::Info(message.into()));
    }

    /// Update an exchange in its original slot, or append a new exchange.
    pub fn upsert_peer_exchange(
        &mut self,
        id: impl Into<String>,
        from: impl Into<String>,
        question: impl Into<String>,
        answer: Option<String>,
    ) {
        let id = id.into();
        let index = self.items.iter().position(|item| {
            matches!(item, MessageItem::PeerExchange { id: existing, .. } if existing == &id)
        });
        let item = MessageItem::PeerExchange {
            id,
            from: from.into(),
            question: question.into(),
            answer,
        };
        if let Some(index) = index {
            self.items[index] = item;
            self.mutation_version = self.mutation_version.wrapping_add(1);
        } else {
            self.items.push(item);
        }
    }

    /// Update a lifecycle observation in place, preserving a known task body.
    /// Conflicting identities/bodies and changes away from terminal states are ignored.
    pub fn upsert_peer_delegation(
        &mut self,
        id: String,
        from: String,
        body: Option<String>,
        state: crate::response::message_item::PeerDelegationState,
    ) {
        use crate::response::message_item::PeerDelegationState;

        let Some(MessageItem::PeerDelegation {
            from: saved_from,
            body: saved_body,
            state: saved_state,
            ..
        }) = self.items.iter_mut().find(|item| {
            matches!(item, MessageItem::PeerDelegation { id: existing, .. } if existing == &id)
        }) else {
            self.items.push(MessageItem::PeerDelegation {
                id,
                from,
                body,
                state,
            });
            return;
        };
        if *saved_from != from
            || body
                .as_ref()
                .zip(saved_body.as_ref())
                .is_some_and(|(new_body, existing_body)| new_body != existing_body)
        {
            return;
        }
        if matches!(
            *saved_state,
            PeerDelegationState::Started
                | PeerDelegationState::Rejected
                | PeerDelegationState::Cancelled
        ) && *saved_state != state
        {
            return;
        }
        if (body.is_none() || *saved_body == body) && *saved_state == state {
            return;
        }
        if body.is_some() {
            *saved_body = body;
        }
        *saved_state = state;
        self.mutation_version = self.mutation_version.wrapping_add(1);
    }

    /// Insert UI-only information at a stable conversation boundary.
    pub fn insert_info_string(&mut self, index: usize, message: impl Into<String>) {
        let index = index.min(self.items.len());
        if let Some(delegated) = &mut self.delegated_task_index
            && *delegated >= index
        {
            *delegated += 1;
        }
        self.items.insert(index, MessageItem::Info(message.into()));
        self.mutation_version = self.mutation_version.wrapping_add(1);
    }

    pub fn add_meta(&mut self, label: impl Into<String>, text: impl Into<String>) {
        self.items.push(MessageItem::Meta {
            label: label.into(),
            text: text.into(),
        });
    }

    pub fn add_warning_string(&mut self, message: impl Into<String>) {
        self.items.push(MessageItem::Warning(message.into()));
    }

    /// Remove the most recent developer input message whose sole text part
    /// exactly matches `target`.
    pub fn remove_last_developer_message(&mut self, target: &str) -> bool {
        let Some(index) = self.items.iter().rposition(|item| {
            matches!(
                item,
                MessageItem::Input(InputItem::Item(Item::Message(
                    ApiMessageItem::Input(message)
                ))) if message.role == InputRole::Developer
                    && matches!(message.content.as_slice(), [InputContent::InputText(text)] if text.text == target)
            )
        }) else {
            return false;
        };
        self.items.remove(index);
        if let Some(delegated) = &mut self.delegated_task_index
            && *delegated > index
        {
            *delegated -= 1;
        }
        self.mutation_version = self.mutation_version.wrapping_add(1);
        true
    }

    /// Remove every warning with the given text.
    pub fn remove_warning_string(&mut self, message: &str) -> bool {
        let original_len = self.items.len();
        if let Some(index) = &mut self.delegated_task_index {
            *index -= self.items[..*index]
                .iter()
                .filter(|item| matches!(item, MessageItem::Warning(text) if text == message))
                .count();
        }
        self.items
            .retain(|item| !matches!(item, MessageItem::Warning(text) if text == message));
        let removed = self.items.len() != original_len;
        if removed {
            self.mutation_version += 1;
        }
        removed
    }

    /// Memory IDs explicitly present in live context, excluding compacted summaries.
    pub fn context_memory_ids(&self) -> HashSet<String> {
        // MemoryManager creates IDs with UUID::simple(), using lowercase hex.
        fn valid_id(id: &str) -> bool {
            id.strip_prefix("mem_").is_some_and(|suffix| {
                suffix.len() == 32
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        }

        fn output_ids(text: &str, action: &str, ids: &mut HashSet<String>) {
            match action {
                "remember" | "update" => {
                    let entry = if action == "remember" {
                        text.strip_prefix("Remembered global memory ")
                            .or_else(|| text.strip_prefix("Remembered project memory "))
                    } else {
                        text.strip_prefix("Updated memory ")
                    };
                    if let Some((id, _)) = entry.and_then(|entry| entry.split_once(": "))
                        && valid_id(id)
                    {
                        ids.insert(id.to_string());
                    }
                }
                "recall" => {
                    for line in text.lines() {
                        let Some((id, rest)) = line.split_once("  ") else {
                            continue;
                        };
                        if valid_id(id)
                            && matches!(rest.split_whitespace().next(), Some("global" | "project"))
                        {
                            ids.insert(id.to_string());
                        }
                    }
                }
                _ => {}
            }
        }

        let start = self
            .items
            .iter()
            .rposition(|item| matches!(item, MessageItem::Compacted { .. }))
            .map_or(0, |index| index + 1);
        let live_items = &self.items[start..];
        let calls: HashMap<_, _> = live_items
            .iter()
            .filter_map(|item| {
                let MessageItem::Output(OutputItem::FunctionCall(call)) = item else {
                    return None;
                };
                if call.name != "memory" {
                    return None;
                }
                let args: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
                let action = args.get("action")?.as_str()?;
                matches!(action, "remember" | "recall" | "update")
                    .then(|| (call.call_id.as_str(), action.to_string()))
            })
            .collect();
        let mut ids = HashSet::new();
        for item in live_items {
            match item {
                MessageItem::ToolOutput {
                    output,
                    failed: false,
                    ..
                } => {
                    let Some(action) = calls.get(output.call_id.as_str()) else {
                        continue;
                    };
                    match &output.output {
                        FunctionCallOutput::Text(text) => output_ids(text, action, &mut ids),
                        FunctionCallOutput::Content(content) => {
                            for part in content {
                                if let InputContent::InputText(text) = part {
                                    output_ids(&text.text, action, &mut ids);
                                }
                            }
                        }
                    }
                }
                MessageItem::Input(InputItem::Item(Item::Message(ApiMessageItem::Input(
                    message,
                )))) if message.role == InputRole::Developer => {
                    let Some(InputContent::InputText(text)) = message.content.first() else {
                        continue;
                    };
                    let header = text.text.lines().next().unwrap_or_default();
                    let Some(json) = header
                        .strip_prefix("<!-- programmer-associated-memory-ids: ")
                        .and_then(|header| header.strip_suffix(" -->"))
                    else {
                        continue;
                    };
                    if let Ok(associated) = serde_json::from_str::<Vec<String>>(json) {
                        ids.extend(associated.into_iter().filter(|id| valid_id(id)));
                    }
                }
                _ => {}
            }
        }
        ids
    }

    pub(crate) fn has_archived_history(&self) -> bool {
        self.compacted_items != 0
    }

    /// Whether there is API-visible history worth compacting: any input/output
    /// item after the last `/compact` boundary.
    pub fn has_compactable_history(&self) -> bool {
        let start = self
            .items
            .iter()
            .rposition(|item| matches!(item, MessageItem::Compacted { .. }))
            .map_or(0, |i| i + 1);
        self.items[start..]
            .iter()
            .any(|item| matches!(item, MessageItem::Input(_) | MessageItem::Output(_)))
    }

    /// Record a finished `/compact`: push the boundary carrying `summary`.
    /// History before it stays visible in the UI but stops being sent to the
    /// API (see [`Conversation::to_input_param`]).
    pub fn apply_compaction(&mut self, summary: String) {
        self.refresh_system_workspace();
        self.items.push(MessageItem::Compacted { summary });
        self.compacted_items += 1;
    }

    /// Return the insertion point for a compaction boundary that leaves the
    /// requested number of most-recent turns verbatim.
    pub fn compaction_cutoff(&self, keep_recent_turns: usize) -> Option<usize> {
        self.compaction_cutoff_before(keep_recent_turns, self.items.len())
    }

    /// Like compaction_cutoff, but only considers the stable prefix before
    /// stable_end. Background compaction stops before the in-flight turn;
    /// a runner paused after recording all tool outputs can include that turn.
    pub fn compaction_cutoff_before(
        &self,
        keep_recent_turns: usize,
        stable_end: usize,
    ) -> Option<usize> {
        let stable_end = stable_end.min(self.items.len());
        let live_start = self.items[..stable_end]
            .iter()
            .rposition(|item| matches!(item, MessageItem::Compacted { .. }))
            .map_or(0, |index| index + 1);

        // A request begins with one or more adjacent user/developer messages.
        // Count that group as a single turn. This deliberately does not depend
        // on Usage items because some compatible providers omit usage data.
        let mut turn_starts = Vec::new();
        let mut in_initial_input_group = false;
        for (offset, item) in self.items[live_start..stable_end].iter().enumerate() {
            let is_request_input = matches!(
                item,
                MessageItem::Input(InputItem::Item(Item::Message(ApiMessageItem::Input(_))))
            );
            if is_request_input {
                if !in_initial_input_group {
                    turn_starts.push(live_start + offset);
                }
                in_initial_input_group = true;
            } else {
                in_initial_input_group = false;
            }
        }
        // After a mid-turn summary, the live suffix can contain only tool
        // exchanges. Keeping zero turns must still consume that new history.
        if keep_recent_turns > 0 && turn_starts.len() <= keep_recent_turns {
            return None;
        }
        let cutoff = if keep_recent_turns == 0 {
            stable_end
        } else {
            turn_starts[turn_starts.len() - keep_recent_turns]
        };
        self.items[live_start..cutoff]
            .iter()
            .any(|item| matches!(item, MessageItem::Input(_) | MessageItem::Output(_)))
            .then_some(cutoff)
    }

    /// Count the complete request turns replaced by a compaction boundary at
    /// `cutoff`. Adjacent user/developer inputs belong to the same turn.
    pub fn compaction_turn_count(&self, cutoff: usize) -> usize {
        let cutoff = cutoff.min(self.items.len());
        let start = self.items[..cutoff]
            .iter()
            .rposition(|item| matches!(item, MessageItem::Compacted { .. }))
            .map_or(0, |index| index + 1);
        let mut turns = 0;
        let mut in_input_group = false;
        for item in &self.items[start..cutoff] {
            let is_request_input = matches!(
                item,
                MessageItem::Input(InputItem::Item(Item::Message(ApiMessageItem::Input(_))))
            );
            if is_request_input && !in_input_group {
                turns += 1;
            }
            in_input_group = is_request_input;
        }
        turns
    }

    /// Count user turns appended at or after a previously snapshotted item
    /// position. Developer maintenance messages do not count as user turns.
    pub fn user_turns_after(&self, start: usize) -> usize {
        self.items[start.min(self.items.len())..]
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    MessageItem::Input(InputItem::Item(Item::Message(
                        ApiMessageItem::Input(message)
                    ))) if message.role == InputRole::User
                )
            })
            .count()
    }

    /// Build the model input for the stable prefix ending at `cutoff`.
    pub fn input_param_for_prefix(
        &self,
        cutoff: usize,
        current_model: &str,
        soul: Option<&str>,
        vision_enabled: bool,
    ) -> InputParam {
        let prefix = Conversation {
            system_prompt_workspace: self.system_prompt_workspace.clone(),
            actual_workspace: self.actual_workspace.clone(),
            system_environment_info: self.system_environment_info.clone(),
            items: self.items[..cutoff.min(self.items.len())].to_vec(),
            delegated_task_index: self.delegated_task_index.filter(|index| *index < cutoff),
            accumulated_usage: (0, 0, 0),
            unavailable_usage: (0, 0),
            recalled_memories: None,
            last_request_input_tokens: None,
            mutation_version: 0,
            compacted_items: 0,
        };
        prefix.to_input_param_with_soul(current_model, soul, None, None, None, vision_enabled)
    }

    /// Install a compaction boundary at a snapshotted historical cutoff. New
    /// messages appended while the summary was generated remain after it.
    pub fn apply_compaction_at(&mut self, cutoff: usize, summary: String) -> bool {
        if cutoff > self.items.len() {
            return false;
        }
        self.refresh_system_workspace();
        if let Some(index) = &mut self.delegated_task_index
            && *index >= cutoff
        {
            *index += 1;
        }
        self.items
            .insert(cutoff, MessageItem::Compacted { summary });
        self.compacted_items += 1;
        self.mutation_version = self.mutation_version.wrapping_add(1);
        true
    }

    /// Record accounting for every committed model response, including omissions.
    pub fn record_response_usage(&mut self, usage: Option<(u32, u32, u32)>) {
        match usage {
            Some((input, output, cached)) => self.add_usage(input, output, cached),
            None => self.unavailable_usage.0 += 1,
        }
    }

    pub fn add_usage(&mut self, input_tokens: u32, output_tokens: u32, cached_input_tokens: u32) {
        if input_tokens == 0 && output_tokens == 0 && cached_input_tokens == 0 {
            self.unavailable_usage.1 += 1;
            return;
        }
        if input_tokens > 0 {
            self.last_request_input_tokens = Some(input_tokens);
        }
        self.accumulated_usage.0 += input_tokens;
        self.accumulated_usage.1 += output_tokens;
        self.accumulated_usage.2 += cached_input_tokens;
    }

    pub fn usage_summary(&self) -> UsageSummary {
        let mut summary = UsageSummary::default();
        for item in &self.items {
            if let MessageItem::Usage(input, output, cached, _) = item {
                summary.input_tokens += u64::from(*input);
                summary.output_tokens += u64::from(*output);
                summary.cached_input_tokens += u64::from(*cached);
                summary.turns += 1;
                summary.last_turn = Some((*input, *output, *cached));
            }
        }

        let (input, output, cached) = self.accumulated_usage;
        if input > 0 || output > 0 {
            summary.input_tokens += u64::from(input);
            summary.output_tokens += u64::from(output);
            summary.cached_input_tokens += u64::from(cached);
            summary.turns += 1;
            summary.last_turn = Some((input, output, cached));
        }
        summary.last_request_input_tokens = self.last_request_input_tokens;
        summary
    }

    /// Flush the accumulated usage as a [`MessageItem::Usage`] and reset the
    /// counter. Returns whether anything was pushed (so a caller can update its
    /// own view state).
    pub fn flush_usage(&mut self) -> bool {
        let (input, output, cached) = self.accumulated_usage;
        let has_usage = input > 0 || output > 0 || cached > 0;
        let (missing, zero) = std::mem::take(&mut self.unavailable_usage);
        if has_usage {
            self.items.push(MessageItem::Usage(
                input,
                output,
                cached,
                self.recalled_memories.take(),
            ));
        }
        if missing > 0 || zero > 0 {
            let label = if has_usage {
                "Usage incomplete"
            } else {
                "Usage unavailable"
            };
            self.add_info_string(format!(
                "{label}: {missing} response(s) omitted usage; {zero} response(s) reported all-zero token counts. No token estimate substituted."
            ));
        }
        self.accumulated_usage = (0, 0, 0);
        self.unavailable_usage = (0, 0);
        self.recalled_memories = None;
        has_usage || missing > 0 || zero > 0
    }

    /// Reset the accumulated usage counter (on /clear, new session, etc.).
    pub fn reset_accumulated_usage(&mut self) {
        self.accumulated_usage = (0, 0, 0);
        self.unavailable_usage = (0, 0);
        self.recalled_memories = None;
    }

    /// Clear all conversation history and usage.
    pub fn clear(&mut self) {
        self.items.clear();
        self.compacted_items = 0;
        self.delegated_task_index = None;
        self.accumulated_usage = (0, 0, 0);
        self.unavailable_usage = (0, 0);
        self.recalled_memories = None;
        self.last_request_input_tokens = None;
        self.mutation_version += 1;
    }

    /// Replace the conversation with a previous session's items.
    pub fn restore_items(&mut self, items: Vec<MessageItem>) {
        self.compacted_items = items
            .iter()
            .filter(|item| matches!(item, MessageItem::Compacted { .. }))
            .count();
        self.items = items;
        self.delegated_task_index = None;
        self.mutation_version += 1;
    }

    pub fn truncate(&mut self, cutoff: usize) {
        self.compacted_items -= self.items[cutoff.min(self.items.len())..]
            .iter()
            .filter(|item| matches!(item, MessageItem::Compacted { .. }))
            .count();
        self.items.truncate(cutoff);
        self.delegated_task_index = self.delegated_task_index.filter(|index| *index < cutoff);
        self.accumulated_usage = (0, 0, 0);
        self.unavailable_usage = (0, 0);
        self.recalled_memories = None;
        self.mutation_version = self.mutation_version.wrapping_add(1);
    }

    /// Iterate over the current conversation items (for persistence and the
    /// classifier context).
    pub fn items(&self) -> impl Iterator<Item = &MessageItem> {
        self.items.iter()
    }

    /// Build the API request input from the conversation history: a developer
    /// system message followed by the post-compaction items, with every
    /// function call immediately followed by its output.
    pub fn to_input_param(
        &self,
        current_model: &str,
        skill_prompt: Option<&str>,
        plan_prompt: Option<&str>,
        coauthor: Option<&str>,
    ) -> InputParam {
        self.to_input_param_with_vision(current_model, skill_prompt, plan_prompt, coauthor, true)
    }

    /// Build API input while optionally omitting stored images. Disabling
    /// vision is reversible: the original message items remain untouched and
    /// are included again after `/vision on`.
    pub fn to_input_param_with_vision(
        &self,
        current_model: &str,
        skill_prompt: Option<&str>,
        plan_prompt: Option<&str>,
        coauthor: Option<&str>,
        vision_enabled: bool,
    ) -> InputParam {
        self.to_input_param_with_soul(
            current_model,
            None,
            skill_prompt,
            plan_prompt,
            coauthor,
            vision_enabled,
        )
    }

    /// Copy a stable prefix using one-item lock scopes. Conversion and JSON work
    /// must happen on the returned owned value, never under the shared UI lock.
    pub(crate) fn request_snapshot(shared: &std::sync::Mutex<Self>) -> Self {
        Self::snapshot_prefix_with_observer(shared, usize::MAX, |_| {})
    }

    pub(crate) fn prefix_snapshot(shared: &std::sync::Mutex<Self>, cutoff: usize) -> Self {
        Self::snapshot_prefix_with_observer(shared, cutoff, |_| {})
    }

    #[cfg(test)]
    fn snapshot_with_observer(
        shared: &std::sync::Mutex<Self>,
        copied_item: impl FnMut(usize),
    ) -> Self {
        Self::snapshot_prefix_with_observer(shared, usize::MAX, copied_item)
    }

    fn snapshot_prefix_with_observer(
        shared: &std::sync::Mutex<Self>,
        cutoff: usize,
        mut copied_item: impl FnMut(usize),
    ) -> Self {
        loop {
            let (mut snapshot, length, version) = {
                let conversation = shared.lock().unwrap();
                let snapshot = Self {
                    system_prompt_workspace: conversation.system_prompt_workspace.clone(),
                    actual_workspace: conversation.actual_workspace.clone(),
                    system_environment_info: conversation.system_environment_info.clone(),
                    items: Vec::new(),
                    delegated_task_index: conversation.delegated_task_index,
                    accumulated_usage: conversation.accumulated_usage,
                    unavailable_usage: conversation.unavailable_usage,
                    recalled_memories: conversation.recalled_memories,
                    last_request_input_tokens: conversation.last_request_input_tokens,
                    mutation_version: conversation.mutation_version,
                    compacted_items: conversation.compacted_items,
                };
                (
                    snapshot,
                    conversation.items.len().min(cutoff),
                    conversation.mutation_version,
                )
            };
            snapshot.items.reserve(length);
            for index in 0..length {
                let conversation = shared.lock().unwrap();
                if conversation.mutation_version != version {
                    break;
                }
                snapshot.items.push(conversation.items[index].clone());
                drop(conversation);
                copied_item(index);
            }
            if snapshot.items.len() == length && shared.lock().unwrap().mutation_version == version
            {
                return snapshot;
            }
        }
    }

    /// Build API input with an optional replacement for Programmer's default
    /// identity and mindset section.
    pub fn to_input_param_with_soul(
        &self,
        current_model: &str,
        soul: Option<&str>,
        skill_prompt: Option<&str>,
        plan_prompt: Option<&str>,
        coauthor: Option<&str>,
        vision_enabled: bool,
    ) -> InputParam {
        let soul = soul.map(str::trim).unwrap_or(DEFAULT_SOUL);
        let mut system_prompt = format!(
            "{soul}\n\n{SYSTEM_PROMPT}\n\nYou are running as model: {current_model}\n\n{}",
            self.system_environment_info
        );
        if let Some(coauthor) = coauthor.map(str::trim).filter(|c| !c.is_empty()) {
            system_prompt.push_str(&format!(
                "\n\nWhen you create a git commit, add this trailer as the last \
                 line(s) of the commit message, after a blank line:\n\
                 Co-Authored-By: {coauthor}"
            ));
        }
        if let Some(prompt) = skill_prompt {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(prompt);
        }
        if let Some(prompt) = plan_prompt {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(prompt);
        }
        let developer_message =
            InputItem::from(Item::Message(ApiMessageItem::Input(InputMessage {
                content: vec![InputContent::InputText(system_prompt.into())],
                role: InputRole::Developer,
                status: Some(OutputStatus::Completed),
            })));

        // A `/compact` boundary replaces everything before it with its summary:
        // only items after the last boundary reach the API.
        let (compact_summary, live_items) = match self
            .items
            .iter()
            .rposition(|item| matches!(item, MessageItem::Compacted { .. }))
        {
            Some(idx) => {
                let MessageItem::Compacted { summary } = &self.items[idx] else {
                    unreachable!()
                };
                (Some(summary.as_str()), &self.items[idx + 1..])
            }
            None => (None, &self.items[..]),
        };

        // Recorded function_call_output items, keyed by call id.
        let mut recorded_outputs: HashMap<&str, &FunctionCallOutputItemParam> = HashMap::new();
        for item in live_items {
            if let MessageItem::ToolOutput { output, .. } = item {
                recorded_outputs
                    .entry(output.call_id.as_str())
                    .or_insert(output);
            }
        }

        // Outputs must stay grouped after the whole assistant output block, in
        // call order (`reasoning, call_1, call_2, output_1, output_2`), matching
        // how OpenAI documents multi-turn tool use. Interleaving them between
        // the calls makes chat-completions-backed providers split the block
        // into several assistant messages, and thinking models (e.g. DeepSeek)
        // then reject the later ones for missing reasoning content.
        let mut input_items = vec![developer_message];
        // The compacted history enters as a user message right after the
        // developer message (not inside it), so the static system-prompt
        // prefix keeps hitting the provider's KV cache.
        if let Some(summary) = compact_summary {
            input_items.push(InputItem::from(Item::Message(ApiMessageItem::Input(
                InputMessage {
                    content: vec![InputContent::InputText(InputTextContent {
                        text: format!(
                            "[Runtime note, not written by the user] Earlier context was compacted; the summary below replaces it. Raw tool outputs and file contents from before this point were dropped — re-read files before editing them. The conversation_history tool can search and read the archived items.\n\n{summary}"
                        ),
                    })],
                    role: InputRole::User,
                    status: Some(OutputStatus::Completed),
                },
            ))));
        }
        let mut pending_outputs: Vec<InputItem> = Vec::new();
        for message_item in live_items {
            match message_item {
                // A stored output marks the boundary after an assistant block:
                // flush that block's outputs here, in call order.
                MessageItem::ToolOutput { .. } => {
                    input_items.append(&mut pending_outputs);
                }
                MessageItem::Input(input_item) => {
                    input_items.append(&mut pending_outputs);
                    input_items.push(input_for_vision(input_item, vision_enabled));
                }
                MessageItem::Meta { label, text } => {
                    input_items.append(&mut pending_outputs);
                    input_items.push(InputItem::from(Item::Message(ApiMessageItem::Input(
                        InputMessage {
                            content: vec![InputContent::InputText(InputTextContent {
                                text: if text.starts_with("[Runtime note")
                                    || text.starts_with("[Requested by the user via /init]")
                                {
                                    text.clone()
                                } else if label == "▸ Initializing project…" {
                                    format!("[Requested by the user via /init]\n{text}")
                                } else {
                                    format!(
                                        "[Runtime note, not written by the user — {label}]\n{text}"
                                    )
                                },
                            })],
                            role: InputRole::User,
                            status: Some(OutputStatus::Completed),
                        },
                    ))));
                }
                MessageItem::Output(output_item) => {
                    // A non-call output (an assistant message or reasoning the
                    // model emitted *after* its tool calls) closes the tool-call
                    // block: flush the pending outputs first so every
                    // `function_call` stays immediately followed by its
                    // `function_call_output`. Otherwise a trailing message wedges
                    // between a call and its output, and chat-completions-backed
                    // providers reject the assistant tool_calls message for not
                    // being followed by tool results.
                    if !matches!(output_item, OutputItem::FunctionCall(_)) {
                        input_items.append(&mut pending_outputs);
                    }
                    input_items.push(output_item.clone().into());
                    if let OutputItem::FunctionCall(call) = output_item {
                        let output = match recorded_outputs.remove(call.call_id.as_str()) {
                            Some(output) => function_output_for_vision(output, vision_enabled),
                            // A call with no recorded output (e.g. the user
                            // cancelled while the tool was running) would make
                            // the API reject the whole history; answer it
                            // synthetically.
                            None => FunctionCallOutputItemParam {
                                call_id: call.call_id.clone(),
                                output: FunctionCallOutput::Text(
                                    crate::tool_outcome::interrupted_call(
                                        call,
                                        &crate::tool_outcome::CallInterruption::NotStartedCancelled,
                                    ),
                                ),
                                id: None,
                                status: None,
                            },
                        };
                        pending_outputs.push(InputItem::from(Item::FunctionCallOutput(output)));
                    }
                }
                _ => {}
            }
        }
        input_items.append(&mut pending_outputs);

        InputParam::Items(input_items)
    }

    /// Number of image parts retained in the full session history.
    pub fn image_count(&self) -> usize {
        self.items
            .iter()
            .map(|item| match item {
                MessageItem::Input(input) => input_image_count(input),
                MessageItem::ToolOutput { output, .. } => {
                    function_output_image_count(&output.output)
                }
                _ => 0,
            })
            .sum()
    }
}

fn input_for_vision(input: &InputItem, vision_enabled: bool) -> InputItem {
    if vision_enabled {
        return input.clone();
    }
    match input {
        InputItem::Item(Item::Message(ApiMessageItem::Input(message))) => {
            let mut message = message.clone();
            message.content = omit_images(&message.content);
            InputItem::from(Item::Message(ApiMessageItem::Input(message)))
        }
        InputItem::EasyMessage(message) => {
            let mut message = message.clone();
            if let EasyInputContent::ContentList(content) = &message.content {
                message.content = EasyInputContent::ContentList(omit_images(content));
            }
            InputItem::EasyMessage(message)
        }
        _ => input.clone(),
    }
}

fn omit_images(content: &[InputContent]) -> Vec<InputContent> {
    content
        .iter()
        .map(|part| match part {
            InputContent::InputImage(_) => InputContent::InputText(InputTextContent {
                text: "[image omitted: vision is off]".to_string(),
            }),
            _ => part.clone(),
        })
        .collect()
}

fn function_output_for_vision(
    output: &FunctionCallOutputItemParam,
    vision_enabled: bool,
) -> FunctionCallOutputItemParam {
    if vision_enabled {
        return output.clone();
    }
    let mut output = output.clone();
    if let FunctionCallOutput::Content(content) = &output.output {
        output.output = FunctionCallOutput::Content(omit_images(content));
    }
    output
}

fn content_image_count(content: &[InputContent]) -> usize {
    content
        .iter()
        .filter(|part| matches!(part, InputContent::InputImage(_)))
        .count()
}

fn function_output_image_count(output: &FunctionCallOutput) -> usize {
    match output {
        FunctionCallOutput::Content(content) => content_image_count(content),
        FunctionCallOutput::Text(_) => 0,
    }
}

fn input_image_count(input: &InputItem) -> usize {
    let content = match input {
        InputItem::Item(Item::Message(ApiMessageItem::Input(message))) => {
            Some(message.content.as_slice())
        }
        InputItem::EasyMessage(message) => match &message.content {
            EasyInputContent::ContentList(content) => Some(content.as_slice()),
            EasyInputContent::Text(_) => None,
        },
        _ => None,
    };
    content.map_or(0, content_image_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::responses::{
        AssistantRole, FunctionToolCall, OutputMessage, OutputMessageContent, OutputTextContent,
    };

    #[test]
    fn snapshot_recaptures_rewritten_or_truncated_prefix() {
        for truncate in [false, true] {
            let mut conversation = Conversation::new();
            conversation.add_meta("old", "first");
            conversation.add_meta("old", "second");
            let shared = std::sync::Mutex::new(conversation);
            let mut copies = 0;
            let snapshot = Conversation::snapshot_with_observer(&shared, |_| {
                copies += 1;
                if copies == 1 {
                    let mut conversation = shared.try_lock().expect("item copy released lock");
                    if truncate {
                        conversation.truncate(0);
                    } else {
                        conversation.clear();
                    }
                    conversation.add_input_message(ApiMessageItem::Input(InputMessage {
                        role: InputRole::User,
                        content: vec![InputContent::InputText("rewritten".into())],
                        status: None,
                    }));
                }
            });
            assert_eq!(
                copies, 2,
                "abandoned prefix followed by one replacement item"
            );
            let current = shared.lock().unwrap();
            assert_eq!(
                serde_json::to_vec(&snapshot.to_input_param("test", None, None, None)).unwrap(),
                serde_json::to_vec(&current.to_input_param("test", None, None, None)).unwrap()
            );
        }
    }

    #[test]
    fn snapshot_rechecks_version_after_the_last_item() {
        let mut conversation = Conversation::new();
        conversation.add_meta("old", "before");
        let shared = std::sync::Mutex::new(conversation);
        let mut copies = 0;
        let snapshot = Conversation::snapshot_with_observer(&shared, |_| {
            copies += 1;
            if copies == 1 {
                let mut conversation = shared.try_lock().unwrap();
                conversation.items[0] = MessageItem::Compacted {
                    summary: "replacement".into(),
                };
                conversation.mutation_version += 1;
            }
        });
        assert_eq!(copies, 2);
        assert_eq!(
            serde_json::to_vec(&snapshot.to_input_param("test", None, None, None)).unwrap(),
            serde_json::to_vec(
                &shared
                    .lock()
                    .unwrap()
                    .to_input_param("test", None, None, None)
            )
            .unwrap()
        );
    }

    fn system_text(input: InputParam) -> String {
        let InputParam::Items(items) = input else {
            panic!("expected input items");
        };
        let InputItem::Item(Item::Message(ApiMessageItem::Input(message))) = &items[0] else {
            panic!("expected system message");
        };
        let InputContent::InputText(content) = &message.content[0] else {
            panic!("expected system text");
        };
        content.text.clone()
    }

    #[test]
    fn workspace_continuation_preserves_system_prefix_verbatim() {
        let mut conversation = Conversation::new();
        conversation.initialize_workspace(PathBuf::from("/workspace/original"));
        let before = system_text(conversation.to_input_param("model", None, None, None));
        conversation.set_workspace(PathBuf::from("/workspace/continued"));
        conversation.add_input_message(user_message("continued task"));
        assert_eq!(
            system_text(conversation.to_input_param("model", None, None, None)),
            before
        );
        assert_eq!(
            system_text(conversation.input_param_for_prefix(1, "model", None, true)),
            before
        );
        assert!(before.contains("- Working directory: /workspace/original\n"));
        assert!(!before.contains("/workspace/continued"));
    }

    #[test]
    fn workspace_compaction_refreshes_system_prefix_only_when_applied() {
        for historical in [false, true] {
            let mut conversation = Conversation::new();
            conversation.initialize_workspace(PathBuf::from("/workspace/original"));
            conversation.add_input_message(user_message("task"));
            let before = system_text(conversation.to_input_param("model", None, None, None));
            conversation.set_workspace(PathBuf::from("/workspace/continued"));
            assert!(!conversation.apply_compaction_at(2, "invalid".into()));
            assert_eq!(
                system_text(conversation.to_input_param("model", None, None, None)),
                before
            );
            if historical {
                assert!(conversation.apply_compaction_at(1, "summary".into()));
            } else {
                conversation.apply_compaction("summary".into());
            }
            assert_eq!(
                system_text(conversation.to_input_param("model", None, None, None)),
                before.replace("/workspace/original", "/workspace/continued")
            );
        }
    }

    #[test]
    fn workspace_main_system_text_matches_original_format() {
        let conversation = Conversation::new();
        assert_eq!(
            system_text(conversation.to_input_param("model", None, None, None)),
            format!(
                "{DEFAULT_SOUL}\n\n{SYSTEM_PROMPT}\n\nYou are running as model: model\n\n{}",
                crate::tools::environment_info()
            )
        );
        let workspace = std::env::current_dir().unwrap();
        let locale = std::env::var("LANG")
            .or_else(|_| std::env::var("LC_ALL"))
            .unwrap_or_else(|_| "unknown".into());
        assert_eq!(
            conversation.system_environment_info,
            format!(
                "# Environment info\n- Operating system: {} ({})\n- Shell for the `command` tool: {}\n- Working directory: {}\n- System language / locale: {}",
                std::env::consts::OS,
                std::env::consts::ARCH,
                crate::tools::shell().0,
                workspace.display(),
                locale,
            )
        );
    }

    #[test]
    fn delegated_continuation_preserves_provenance_after_persistence() {
        let mut conversation = Conversation::new();
        conversation.add_input_message(user_message("initial delegated task"));
        conversation.delegated_task_index = Some(0);
        conversation.add_delegated_input("parent continuation payload");
        conversation.add_delegated_input("another parent follow-up");
        assert_eq!(conversation.delegated_task_index, Some(0));

        let persisted: Vec<crate::session::SerializableMessageItem> =
            conversation.items.iter().cloned().map(Into::into).collect();
        let saved = serde_json::to_string(&persisted).unwrap();
        let loaded: Vec<crate::session::SerializableMessageItem> =
            serde_json::from_str(&saved).unwrap();
        let restored: Vec<MessageItem> = loaded.into_iter().map(Into::into).collect();
        for item in &restored[1..] {
            assert!(matches!(item,
                MessageItem::Input(InputItem::Item(Item::Message(ApiMessageItem::Input(input))))
                    if input.role == InputRole::Developer
            ));
        }
        let (light, full) = crate::runner::classify::build_classifier_context(
            &restored.iter().collect::<Vec<_>>(),
            conversation.delegated_task_index,
        );
        for context in [light, full] {
            assert!(!context.contains("[User]"));
            assert!(!context.contains("parent continuation payload"));
            assert!(!context.contains("another parent follow-up"));
            assert!(context.contains("initial delegated task"));
        }
    }

    #[test]
    fn delegated_continuation_follows_paired_tool_outputs() {
        let mut conversation = Conversation::new();
        conversation.add_output(call("first"));
        conversation.add_output(call("second"));
        conversation.add_tool_output(output("first"));
        conversation.add_tool_output(output("second"));
        conversation.add_delegated_input("continue after the batch");
        let InputParam::Items(items) = conversation.to_input_param("test/model", None, None, None)
        else {
            panic!("expected item input");
        };
        assert!(
            matches!(&items[1], InputItem::Item(Item::FunctionCall(call)) if call.call_id == "first")
        );
        assert!(
            matches!(&items[2], InputItem::Item(Item::FunctionCall(call)) if call.call_id == "second")
        );
        assert!(
            matches!(&items[3], InputItem::Item(Item::FunctionCallOutput(output)) if output.call_id == "first")
        );
        assert!(
            matches!(&items[4], InputItem::Item(Item::FunctionCallOutput(output)) if output.call_id == "second")
        );
        assert!(
            matches!(&items[5], InputItem::Item(Item::Message(ApiMessageItem::Input(input))) if input.role == InputRole::Developer)
        );
        assert_eq!(items.len(), 6);
    }

    #[test]
    fn peer_exchanges_never_enter_api_inputs() {
        let mut conversation = Conversation::default();
        for answer in [None, Some("private peer reply".to_string())] {
            conversation.items.push(MessageItem::PeerExchange {
                id: "exchange".into(),
                from: "peer".into(),
                question: "private peer question".into(),
                answer,
            });
        }
        for state in [
            crate::response::message_item::PeerDelegationState::Pending,
            crate::response::message_item::PeerDelegationState::AcceptedQueued,
            crate::response::message_item::PeerDelegationState::Started,
            crate::response::message_item::PeerDelegationState::Rejected,
            crate::response::message_item::PeerDelegationState::Cancelled,
        ] {
            conversation.items.push(MessageItem::PeerDelegation {
                id: "delegation".into(),
                from: "peer".into(),
                body: Some("private peer task".into()),
                state,
            });
        }
        let InputParam::Items(items) = conversation.to_input_param("test-model", None, None, None)
        else {
            panic!("expected item input");
        };
        assert_eq!(items.len(), 1, "only the system/developer prompt remains");
        let serialized = serde_json::to_string(&items).unwrap();
        assert!(!serialized.contains("private peer"));
    }

    fn user_message(text: &str) -> ApiMessageItem {
        ApiMessageItem::Input(InputMessage {
            content: vec![InputContent::InputText(text.into())],
            role: InputRole::User,
            status: Some(OutputStatus::Completed),
        })
    }

    fn call(call_id: &str) -> OutputItem {
        OutputItem::FunctionCall(FunctionToolCall {
            arguments: "{}".into(),
            call_id: call_id.into(),
            namespace: None,
            name: "command".into(),
            id: None,
            status: None,
        })
    }

    fn output(call_id: &str) -> crate::tools::ToolOutput {
        crate::tools::ToolOutput {
            param: FunctionCallOutputItemParam {
                call_id: call_id.into(),
                output: FunctionCallOutput::Text("ok".into()),
                id: None,
                status: None,
            },
            failed: false,
            approval_label: None,
        }
    }

    fn tool_output_content(items: &[InputItem]) -> Option<&[InputContent]> {
        items.iter().find_map(|item| match item {
            InputItem::Item(Item::FunctionCallOutput(output)) => match &output.output {
                FunctionCallOutput::Content(content) => Some(content.as_slice()),
                FunctionCallOutput::Text(_) => None,
            },
            _ => None,
        })
    }

    fn assistant_text(text: &str) -> OutputItem {
        OutputItem::Message(OutputMessage {
            content: vec![OutputMessageContent::OutputText(OutputTextContent {
                annotations: vec![],
                logprobs: None,
                text: text.into(),
            })],
            id: "msg_1".into(),
            role: AssistantRole::Assistant,
            phase: None,
            status: OutputStatus::Completed,
        })
    }

    fn memory_result(
        conv: &mut Conversation,
        call_id: &str,
        action: &str,
        text: &str,
        failed: bool,
    ) {
        let OutputItem::FunctionCall(mut memory_call) = call(call_id) else {
            unreachable!();
        };
        memory_call.name = "memory".into();
        memory_call.arguments = serde_json::json!({"action": action}).to_string();
        conv.add_output(OutputItem::FunctionCall(memory_call));
        let mut result = output(call_id);
        result.param.output = FunctionCallOutput::Text(text.into());
        result.failed = failed;
        conv.add_tool_output(result);
    }

    fn associated_message(role: InputRole, text: String) -> ApiMessageItem {
        ApiMessageItem::Input(InputMessage {
            content: vec![InputContent::InputText(text.into())],
            role,
            status: Some(OutputStatus::Completed),
        })
    }

    const MEMORY_A: &str = "mem_0123456789abcdef0123456789abcdef";
    const MEMORY_B: &str = "mem_fedcba9876543210fedcba9876543210";

    #[test]
    fn context_memory_ids_reads_remember_recall_and_update() {
        let mut conv = Conversation::new();
        for scope in ["global", "project"] {
            memory_result(
                &mut conv,
                scope,
                "remember",
                &format!("Remembered {scope} memory {MEMORY_A}: content mentions {MEMORY_B}"),
                false,
            );
        }
        assert_eq!(conv.context_memory_ids(), HashSet::from([MEMORY_A.into()]));
        memory_result(
            &mut conv,
            "recall",
            "recall",
            &format!(
                "{MEMORY_A}  global   preference    saved today         one\n{MEMORY_B}  project  project_fact  saved today         two\nmem_bad  global  invalid\n{MEMORY_A}extra  project  invalid"
            ),
            false,
        );
        assert_eq!(
            conv.context_memory_ids(),
            HashSet::from([MEMORY_A.into(), MEMORY_B.into()])
        );
        let mut updated = Conversation::new();
        memory_result(
            &mut updated,
            "update",
            "update",
            &format!("Updated memory {MEMORY_B}: updated content"),
            false,
        );
        assert_eq!(
            updated.context_memory_ids(),
            HashSet::from([MEMORY_B.into()])
        );
    }

    #[test]
    fn context_memory_ids_ignores_failed_unmatched_and_unrelated_outputs() {
        let mut conv = Conversation::new();
        let text = format!("Remembered global memory {MEMORY_A}: content");
        memory_result(&mut conv, "failed", "remember", &text, true);
        memory_result(
            &mut conv,
            "list",
            "list",
            &format!("{MEMORY_A}  global  content"),
            false,
        );
        memory_result(&mut conv, "wrong_format", "recall", &text, false);
        memory_result(
            &mut conv,
            "invalid_id",
            "remember",
            "Remembered global memory mem_bad: content",
            false,
        );
        memory_result(
            &mut conv,
            "wrong_scope",
            "recall",
            &format!("{MEMORY_A}  other  content"),
            false,
        );
        conv.add_output(call("command"));
        for call_id in ["command", "orphan"] {
            let mut result = output(call_id);
            result.param.output = FunctionCallOutput::Text(text.clone());
            conv.add_tool_output(result);
        }
        conv.add_input_message(user_message(&text));
        conv.add_output(assistant_text(&text));
        assert!(conv.context_memory_ids().is_empty());
    }

    #[test]
    fn context_memory_ids_only_reads_developer_first_line_header() {
        let mut conv = Conversation::new();
        let old_marker = "<!-- programmer-associated-memory: persistent recalled context -->";
        let header =
            format!("<!-- programmer-associated-memory-ids: [\"{MEMORY_A}\",\"mem_bad\"] -->");
        conv.add_input_message(associated_message(InputRole::User, header.clone()));
        for text in [
            format!("{old_marker}\n{MEMORY_B}  global  old memory"),
            format!("preface\n{header}"),
            "<!-- programmer-associated-memory-ids: not-json -->".into(),
            format!("<!-- programmer-associated-memory-ids: [\"{MEMORY_A}\",42] -->"),
        ] {
            conv.add_input_message(associated_message(InputRole::Developer, text));
        }
        assert!(conv.context_memory_ids().is_empty());
        conv.add_input_message(associated_message(
            InputRole::Developer,
            format!("{header}\n{old_marker}\ncontent mentions {MEMORY_B}"),
        ));
        assert_eq!(conv.context_memory_ids(), HashSet::from([MEMORY_A.into()]));
    }

    #[test]
    fn context_memory_ids_compaction_excludes_summary_and_preserves_retained_tail() {
        let mut conv = Conversation::new();
        memory_result(
            &mut conv,
            "old",
            "remember",
            &format!("Remembered global memory {MEMORY_A}: old"),
            false,
        );
        conv.add_input_message(associated_message(
            InputRole::Developer,
            format!("<!-- programmer-associated-memory-ids: [\"{MEMORY_A}\"] -->"),
        ));
        let cutoff = conv.items.len();
        memory_result(
            &mut conv,
            "retained",
            "recall",
            &format!("{MEMORY_B}  project  project_fact  retained"),
            false,
        );
        assert!(conv.apply_compaction_at(cutoff, format!("<!-- programmer-associated-memory-ids: [\"{MEMORY_A}\"] -->\nRemembered global memory {MEMORY_A}: summary")));
        assert_eq!(conv.context_memory_ids(), HashSet::from([MEMORY_B.into()]));
        conv.apply_compaction(format!("{MEMORY_B}  project  summary"));
        assert!(conv.context_memory_ids().is_empty());
        // A retained result cannot match a call hidden behind the boundary.
        let mut result = output("old");
        result.param.output =
            FunctionCallOutput::Text(format!("Remembered global memory {MEMORY_A}: old"));
        conv.add_tool_output(result);
        assert!(conv.context_memory_ids().is_empty());
        conv.add_input_message(associated_message(
            InputRole::Developer,
            format!("<!-- programmer-associated-memory-ids: [\"{MEMORY_B}\"] -->"),
        ));
        assert_eq!(conv.context_memory_ids(), HashSet::from([MEMORY_B.into()]));
    }

    #[test]
    fn peer_exchange_updates_original_slot_and_invalidates_existing_items_only() {
        let mut conversation = Conversation::new();
        conversation.upsert_peer_exchange("exchange", "source", "question", None);
        conversation.add_info_string("later");
        conversation.upsert_peer_exchange("other", "source", "other question", None);
        assert_eq!(conversation.mutation_version, 0);

        conversation.upsert_peer_exchange(
            "exchange",
            "updated source",
            "updated question",
            Some("answer".into()),
        );

        assert_eq!(conversation.items.len(), 3);
        assert_eq!(conversation.mutation_version, 1);
        assert!(
            matches!(&conversation.items[0], MessageItem::PeerExchange { id, from, question, answer }
            if id == "exchange" && from == "updated source" && question == "updated question"
                && answer.as_deref() == Some("answer"))
        );
        assert!(matches!(&conversation.items[1], MessageItem::Info(text) if text == "later"));
        assert!(
            matches!(&conversation.items[2], MessageItem::PeerExchange { id, .. } if id == "other")
        );

        conversation.upsert_peer_exchange("exchange", "updated source", "updated question", None);
        assert_eq!(conversation.mutation_version, 2);
        assert!(matches!(
            &conversation.items[0],
            MessageItem::PeerExchange { answer: None, .. }
        ));
    }

    #[test]
    fn peer_delegation_preserves_body_and_slot_across_status_updates() {
        use crate::response::message_item::PeerDelegationState::{
            AcceptedQueued, Pending, Started,
        };

        let mut conversation = Conversation::new();
        conversation.upsert_peer_delegation(
            "task".into(),
            "source".into(),
            Some("original task".into()),
            Pending,
        );
        conversation.add_info_string("later");
        assert_eq!(conversation.mutation_version, 0);

        conversation.upsert_peer_delegation("task".into(), "source".into(), None, AcceptedQueued);
        assert_eq!(conversation.mutation_version, 1);
        assert_eq!(conversation.items.len(), 2);
        assert!(
            matches!(&conversation.items[0], MessageItem::PeerDelegation { body, state: AcceptedQueued, .. }
            if body.as_deref() == Some("original task"))
        );
        assert!(matches!(&conversation.items[1], MessageItem::Info(text) if text == "later"));

        for body in [None, Some("original task".into())] {
            conversation.upsert_peer_delegation(
                "task".into(),
                "source".into(),
                body,
                AcceptedQueued,
            );
            assert_eq!(conversation.mutation_version, 1);
        }
        conversation.upsert_peer_delegation("task".into(), "source".into(), None, Started);
        assert_eq!(conversation.mutation_version, 2);
    }

    #[test]
    fn peer_delegation_ignores_conflicting_source_or_body() {
        use crate::response::message_item::PeerDelegationState::{AcceptedQueued, Pending};

        let mut conversation = Conversation::new();
        conversation.upsert_peer_delegation(
            "task".into(),
            "source".into(),
            Some("original task".into()),
            Pending,
        );
        for (source, body) in [
            ("other source", None),
            ("source", Some("different task".into())),
        ] {
            conversation.upsert_peer_delegation("task".into(), source.into(), body, AcceptedQueued);
        }
        assert_eq!(conversation.mutation_version, 0);
        assert_eq!(conversation.items.len(), 1);
        assert!(
            matches!(&conversation.items[0], MessageItem::PeerDelegation { from, body, state: Pending, .. }
            if from == "source" && body.as_deref() == Some("original task"))
        );
    }

    #[test]
    fn peer_delegation_terminal_states_reject_transitions_but_accept_missing_body() {
        use crate::response::message_item::PeerDelegationState::{
            AcceptedQueued, Cancelled, Pending, Rejected, Started,
        };

        for terminal in [Started, Rejected, Cancelled] {
            let mut conversation = Conversation::new();
            conversation.upsert_peer_delegation("task".into(), "source".into(), None, terminal);
            for state in [Pending, AcceptedQueued, Started, Rejected, Cancelled] {
                if state == terminal {
                    continue;
                }
                conversation.upsert_peer_delegation(
                    "task".into(),
                    "source".into(),
                    Some("ignored body".into()),
                    state,
                );
            }
            assert_eq!(conversation.mutation_version, 0);
            assert!(
                matches!(&conversation.items[0], MessageItem::PeerDelegation { body: None, state, .. } if *state == terminal)
            );

            conversation.upsert_peer_delegation(
                "task".into(),
                "source".into(),
                Some("original task".into()),
                terminal,
            );
            assert_eq!(conversation.mutation_version, 1);
            assert!(
                matches!(&conversation.items[0], MessageItem::PeerDelegation { body, state, .. }
                if *state == terminal && body.as_deref() == Some("original task"))
            );
        }
    }

    #[test]
    fn info_insertion_clamps_out_of_bounds_index_and_invalidates_layout() {
        let mut conversation = Conversation::new();
        conversation.insert_info_string(usize::MAX, "first");
        conversation.insert_info_string(usize::MAX, "last");
        assert_eq!(conversation.mutation_version, 2);
        assert_eq!(conversation.items.len(), 2);
        assert!(matches!(&conversation.items[0], MessageItem::Info(text) if text == "first"));
        assert!(matches!(&conversation.items[1], MessageItem::Info(text) if text == "last"));
    }

    #[test]
    fn remove_warning_string_removes_only_matching_warnings() {
        let mut conv = Conversation::new();
        conv.add_warning_string("temporary");
        conv.add_info_string("keep");
        conv.add_warning_string("temporary");
        conv.add_warning_string("keep warning");

        assert!(conv.remove_warning_string("temporary"));
        assert_eq!(conv.mutation_version, 1);
        assert_eq!(conv.items.len(), 2);
        assert!(matches!(&conv.items[0], MessageItem::Info(text) if text == "keep"));
        assert!(matches!(&conv.items[1], MessageItem::Warning(text) if text == "keep warning"));
        assert!(!conv.remove_warning_string("missing"));
        assert_eq!(conv.mutation_version, 1);
    }

    #[test]
    fn info_can_be_inserted_at_the_next_turn_boundary() {
        let mut conv = Conversation::new();
        conv.add_info_string("older history");
        let boundary = conv.items.len();
        conv.add_input_message(user_message("next prompt"));

        conv.insert_info_string(boundary, "compacted context starts here");

        assert!(matches!(
            &conv.items[boundary],
            MessageItem::Info(text) if text == "compacted context starts here"
        ));
        assert!(matches!(
            &conv.items[boundary + 1],
            MessageItem::Input(InputItem::Item(Item::Message(_)))
        ));
        assert_eq!(conv.mutation_version, 1);
    }

    #[test]
    fn compaction_cutoff_keeps_recent_complete_and_active_turns() {
        let mut conv = Conversation::new();
        for turn in 1..=3 {
            conv.add_input_message(user_message(&format!("turn {turn}")));
            conv.add_output(assistant_text(&format!("answer {turn}")));
            conv.add_usage(10, 2, 4);
            conv.flush_usage();
        }
        let stable_end = conv.items.len();
        conv.add_input_message(user_message("active turn"));

        let cutoff = conv
            .compaction_cutoff_before(1, stable_end)
            .expect("old prefix");
        assert!(matches!(
            conv.items[cutoff - 1],
            MessageItem::Usage(_, _, _, _)
        ));
        assert!(
            conv.items[cutoff..]
                .iter()
                .any(|item| { matches!(item, MessageItem::Input(_)) })
        );

        assert!(conv.apply_compaction_at(cutoff, "summary".to_string()));
        let InputParam::Items(items) = conv.to_input_param("test/model", None, None, None) else {
            panic!("expected item input");
        };
        let rendered = format!("{items:?}");
        assert!(rendered.contains("summary"));
        assert!(rendered.contains("turn 3"));
        assert!(rendered.contains("active turn"));
        assert!(!rendered.contains("turn 1"));
    }

    #[test]
    #[ignore]
    fn benchmark_compaction_prefix_locks() {
        let mut conversation = Conversation::new();
        for _ in 0..2000 {
            conversation.add_input_message(ApiMessageItem::Input(InputMessage {
                role: InputRole::User,
                content: vec![InputContent::InputText("x".repeat(10 * 1024).into())],
                status: None,
            }));
        }
        let shared = std::sync::Mutex::new(conversation);
        let start = std::time::Instant::now();
        let expected =
            shared
                .lock()
                .unwrap()
                .input_param_for_prefix(2000, "test/model", None, false);
        eprintln!(
            "20MB compaction old lock + conversion {:?}",
            start.elapsed()
        );
        let start = std::time::Instant::now();
        let snapshot = Conversation::prefix_snapshot(&shared, 2000);
        let actual = snapshot.input_param_for_prefix(2000, "test/model", None, false);
        eprintln!(
            "20MB compaction snapshot + unlocked conversion {:?}",
            start.elapsed()
        );
        assert_eq!(
            serde_json::to_vec(&expected).unwrap(),
            serde_json::to_vec(&actual).unwrap()
        );
        let mut maximum = std::time::Duration::ZERO;
        for index in 0..2000 {
            let start = std::time::Instant::now();
            let item = { shared.lock().unwrap().items[index].clone() };
            maximum = maximum.max(start.elapsed());
            std::hint::black_box(item);
        }
        eprintln!("20MB maximum one-item lock+clone {:?}", maximum);
    }

    #[test]
    fn prefix_snapshot_preserves_compaction_request_bytes() {
        let mut conversation = Conversation::new();
        conversation.add_meta("setup", "before");
        conversation.apply_compaction("previous summary".into());
        conversation.add_meta("tail", "retained");
        let shared = std::sync::Mutex::new(conversation);
        for cutoff in 0..=4 {
            let expected = shared.lock().unwrap().input_param_for_prefix(
                cutoff,
                "test/model",
                Some("soul"),
                false,
            );
            let snapshot = Conversation::prefix_snapshot(&shared, cutoff);
            let _guard = shared.try_lock().unwrap();
            let actual = snapshot.input_param_for_prefix(cutoff, "test/model", Some("soul"), false);
            assert_eq!(
                serde_json::to_vec(&expected).unwrap(),
                serde_json::to_vec(&actual).unwrap()
            );
        }
    }

    #[test]
    fn archive_availability_tracks_boundary_mutations() {
        let mut conversation = Conversation::new();
        assert!(!conversation.has_archived_history());
        conversation.add_meta("a", "b");
        conversation.apply_compaction("summary".into());
        assert!(conversation.has_archived_history());
        conversation.truncate(1);
        assert!(!conversation.has_archived_history());
        conversation.apply_compaction_at(0, "summary".into());
        assert!(conversation.has_archived_history());
        conversation.clear();
        assert!(!conversation.has_archived_history());
    }

    #[test]
    fn compaction_turn_count_only_includes_the_replaced_prefix() {
        let mut conv = Conversation::new();
        for turn in 1..=3 {
            conv.add_input_message(user_message(&format!("turn {turn}")));
            conv.add_output(assistant_text(&format!("answer {turn}")));
        }

        let cutoff = conv.compaction_cutoff(1).expect("old prefix");

        assert_eq!(conv.compaction_turn_count(cutoff), 2);
    }

    #[test]
    fn compaction_cutoff_advances_through_tool_only_continuations() {
        let mut conversation = Conversation::new();
        conversation.add_input_message(user_message("audit the entire history"));
        let mut previous_cutoff = 0;
        for index in 0..3 {
            let call_id = format!("history_{index}");
            conversation.add_output(call(&call_id));
            conversation.add_tool_output(output(&call_id));
            let end = conversation.items.len();
            assert_eq!(conversation.compaction_cutoff_before(0, end), Some(end));
            assert!(end > previous_cutoff);
            let prefix = format!(
                "{:?}",
                conversation.input_param_for_prefix(end, "test/model", None, false)
            );
            assert!(prefix.contains(&call_id));
            assert!(prefix.contains("FunctionCallOutput"));
            assert!(conversation.apply_compaction_at(end, format!("summary {index}")));
            assert_eq!(conversation.compaction_cutoff(0), None);
            previous_cutoff = end;
        }
    }

    #[test]
    fn compaction_cutoff_does_not_require_provider_usage() {
        let mut conv = Conversation::new();
        for turn in 1..=3 {
            conv.add_input_message(user_message(&format!("turn {turn}")));
            conv.add_output(assistant_text(&format!("answer {turn}")));
        }

        let cutoff = conv.compaction_cutoff(1).expect("old prefix");
        let prefix = format!(
            "{:?}",
            conv.input_param_for_prefix(cutoff, "test/model", None, false)
        );
        assert!(prefix.contains("turn 1"));
        assert!(prefix.contains("turn 2"));
        assert!(!prefix.contains("turn 3"));
    }

    #[test]
    fn function_call_outputs_stay_grouped_after_the_assistant_block() {
        let mut conv = Conversation::new();
        conv.add_input_message(user_message("hi"));
        // The model emitted text *after* the call within the same response, so
        // the recorded output ended up separated from its call by that text.
        conv.add_output(call("call_1"));
        conv.add_output(assistant_text("trailing text"));
        conv.add_tool_output(output("call_1"));
        // An orphaned call with no recorded output (cancelled mid-run).
        conv.add_output(call("call_2"));

        let InputParam::Items(items) = conv.to_input_param("test/model", None, None, None) else {
            panic!("expected an item list");
        };
        let kind = |item: &InputItem| match item {
            InputItem::Item(Item::FunctionCall(c)) => format!("call:{}", c.call_id),
            InputItem::Item(Item::FunctionCallOutput(o)) => format!("output:{}", o.call_id),
            InputItem::Item(Item::Message(_)) => "message".to_string(),
            _ => "other".to_string(),
        };
        let kinds: Vec<String> = items.iter().map(kind).collect();
        // Each call must be immediately followed by its output; a message the
        // model emitted after the call is pushed out to *after* that output.
        assert_eq!(
            kinds,
            vec![
                "message", // developer
                "message", // user
                "call:call_1",
                "output:call_1",
                "message", // trailing assistant text, moved after the output
                "call:call_2",
                "output:call_2", // synthesized for the orphaned call
            ]
        );
    }

    #[test]
    fn meta_sources_are_visible_without_duplicate_prefixes() {
        for (label, text, expected) in [
            (
                "▸ System",
                "feedback",
                "[Runtime note, not written by the user — ▸ System]\nfeedback",
            ),
            (
                "System",
                "[Runtime note, not written by the user] interrupted",
                "[Runtime note, not written by the user] interrupted",
            ),
            (
                "▸ Initializing project…",
                "initialize",
                "[Requested by the user via /init]\ninitialize",
            ),
            (
                "▸ Initializing project…",
                "[Requested by the user via /init]\ninitialize",
                "[Requested by the user via /init]\ninitialize",
            ),
        ] {
            let mut conversation = Conversation::new();
            conversation.add_meta(label, text);
            let saved: crate::session::SerializableMessageItem =
                conversation.items[0].clone().into();
            let encoded = serde_json::to_string(&saved).unwrap();
            let restored: crate::session::SerializableMessageItem =
                serde_json::from_str(&encoded).unwrap();
            conversation.restore_items(vec![restored.into()]);
            let InputParam::Items(items) =
                conversation.to_input_param("test/model", None, None, None)
            else {
                panic!("expected items")
            };
            let InputItem::Item(Item::Message(ApiMessageItem::Input(message))) = &items[1] else {
                panic!("expected message")
            };
            assert_eq!(message.role, InputRole::User);
            assert!(
                matches!(&message.content[0], InputContent::InputText(text) if text.text == expected)
            );
        }
    }

    #[test]
    fn compacted_request_preserves_live_call_pairing_and_archived_items() {
        let mut conversation = Conversation::new();
        conversation.add_output(call("archived"));
        conversation.add_tool_output(output("archived"));
        conversation.apply_compaction("summary".into());
        conversation.add_output(call("live"));
        conversation.add_meta("▸ System", "feedback");
        conversation.add_tool_output(output("live"));
        let InputParam::Items(items) = conversation.to_input_param("test/model", None, None, None)
        else {
            panic!("expected items");
        };
        assert_eq!(conversation.items().count(), 6);
        assert_eq!(items.len(), 5);
        assert!(
            matches!(&items[1], InputItem::Item(Item::Message(ApiMessageItem::Input(message))) if message.role == InputRole::User)
        );
        assert!(
            matches!(&items[2], InputItem::Item(Item::FunctionCall(call)) if call.call_id == "live")
        );
        assert!(
            matches!(&items[3], InputItem::Item(Item::FunctionCallOutput(output)) if output.call_id == "live")
        );
        assert!(matches!(&items[4], InputItem::Item(Item::Message(_))));
    }

    #[test]
    fn compaction_replaces_older_history_with_the_summary() {
        let mut conv = Conversation::new();
        conv.add_input_message(user_message("old message one"));
        conv.add_input_message(user_message("old message two"));
        assert!(conv.has_compactable_history());

        conv.apply_compaction("the compact summary".to_string());
        assert!(!conv.has_compactable_history(), "boundary resets history");

        conv.add_input_message(user_message("new message"));
        assert!(conv.has_compactable_history());

        let InputParam::Items(items) = conv.to_input_param("test/model", None, None, None) else {
            panic!("expected an item list");
        };
        let texts: Vec<String> = items
            .iter()
            .filter_map(|item| match item {
                InputItem::Item(Item::Message(ApiMessageItem::Input(m))) => {
                    m.content.iter().find_map(|c| match c {
                        InputContent::InputText(t) => Some(t.text.clone()),
                        _ => None,
                    })
                }
                _ => None,
            })
            .collect();
        // developer message, then the summary, then only post-boundary items.
        assert_eq!(texts.len(), 3, "got: {texts:#?}");
        assert!(texts[1].contains("the compact summary"));
        assert!(
            texts[1].starts_with(
                "[Runtime note, not written by the user] Earlier context was compacted;"
            )
        );
        assert!(texts[1].contains("re-read files before editing them"));
        assert!(
            texts[1].contains("conversation_history tool can search and read the archived items")
        );
        assert!(texts[2].contains("new message"));
        assert!(
            !texts.iter().any(|t| t.contains("old message")),
            "compacted history must not reach the API"
        );
    }

    #[test]
    fn parallel_call_outputs_are_not_interleaved_between_calls() {
        let mut conv = Conversation::new();
        conv.add_input_message(user_message("run two things"));
        // Two calls in one assistant block, then both outputs.
        conv.add_output(call("call_a"));
        conv.add_output(call("call_b"));
        conv.add_tool_output(output("call_a"));
        conv.add_tool_output(output("call_b"));

        let InputParam::Items(items) = conv.to_input_param("test/model", None, None, None) else {
            panic!("expected an item list");
        };
        let kind = |item: &InputItem| match item {
            InputItem::Item(Item::FunctionCall(c)) => format!("call:{}", c.call_id),
            InputItem::Item(Item::FunctionCallOutput(o)) => format!("output:{}", o.call_id),
            InputItem::Item(Item::Message(_)) => "message".to_string(),
            _ => "other".to_string(),
        };
        let kinds: Vec<String> = items.iter().map(kind).collect();
        assert_eq!(
            kinds,
            vec![
                "message", // developer
                "message", // user
                "call:call_a",
                "call:call_b",
                "output:call_a",
                "output:call_b",
            ]
        );
    }

    #[test]
    fn vision_off_omits_but_retains_images() {
        use async_openai::types::responses::{ImageDetail, InputImageContent};

        let mut conv = Conversation::new();
        conv.add_input_message(ApiMessageItem::Input(InputMessage {
            content: vec![
                InputContent::InputText("inspect @cat.png".into()),
                InputContent::InputImage(InputImageContent {
                    detail: ImageDetail::Auto,
                    file_id: None,
                    image_url: Some("data:image/png;base64,AAAA".to_string()),
                }),
            ],
            role: InputRole::User,
            status: Some(OutputStatus::Completed),
        }));
        assert_eq!(conv.image_count(), 1);

        let InputParam::Items(off) =
            conv.to_input_param_with_vision("test/model", None, None, None, false)
        else {
            panic!("expected items");
        };
        let off_content = off
            .iter()
            .find_map(|item| match item {
                InputItem::Item(Item::Message(ApiMessageItem::Input(message)))
                    if message.role == InputRole::User =>
                {
                    Some(&message.content)
                }
                _ => None,
            })
            .unwrap();
        assert!(
            !off_content
                .iter()
                .any(|part| matches!(part, InputContent::InputImage(_)))
        );
        assert!(off_content.iter().any(|part| matches!(
            part,
            InputContent::InputText(text) if text.text.contains("image omitted")
        )));

        let InputParam::Items(on) =
            conv.to_input_param_with_vision("test/model", None, None, None, true)
        else {
            panic!("expected items");
        };
        assert!(on.iter().any(|item| matches!(
            item,
            InputItem::Item(Item::Message(ApiMessageItem::Input(message)))
                if message.content.iter().any(|part| matches!(part, InputContent::InputImage(_)))
        )));
    }

    #[test]
    fn vision_switch_filters_images_returned_by_tools() {
        use async_openai::types::responses::{ImageDetail, InputImageContent};

        let mut conv = Conversation::new();
        conv.add_output(call("read_image_call"));
        conv.add_tool_output(crate::tools::ToolOutput {
            param: FunctionCallOutputItemParam {
                call_id: "read_image_call".to_string(),
                output: FunctionCallOutput::Content(vec![
                    InputContent::InputText("Read image cat.png (1x1).".into()),
                    InputContent::InputImage(InputImageContent {
                        detail: ImageDetail::Auto,
                        file_id: None,
                        image_url: Some("data:image/png;base64,AAAA".to_string()),
                    }),
                ]),
                id: None,
                status: None,
            },
            failed: false,
            approval_label: None,
        });
        assert_eq!(conv.image_count(), 1);

        let InputParam::Items(off) =
            conv.to_input_param_with_vision("test/model", None, None, None, false)
        else {
            panic!("expected items");
        };
        let off_content = tool_output_content(&off).expect("multimodal tool output");
        assert!(
            !off_content
                .iter()
                .any(|part| matches!(part, InputContent::InputImage(_)))
        );
        assert!(off_content.iter().any(|part| matches!(
            part,
            InputContent::InputText(text) if text.text.contains("image omitted")
        )));

        let InputParam::Items(on) =
            conv.to_input_param_with_vision("test/model", None, None, None, true)
        else {
            panic!("expected items");
        };
        assert!(
            tool_output_content(&on)
                .expect("multimodal tool output")
                .iter()
                .any(|part| matches!(part, InputContent::InputImage(_)))
        );
    }

    #[test]
    fn unavailable_usage_is_visible_and_does_not_erase_context_size() {
        let mut conv = Conversation::new();
        conv.add_usage(100, 5, 20);
        conv.flush_usage();
        conv.record_response_usage(Some((0, 0, 0)));
        conv.record_response_usage(None);
        assert_eq!(conv.last_request_input_tokens, Some(100));
        assert!(conv.flush_usage());
        let Some(MessageItem::Info(message)) = conv.items.last() else {
            panic!("usage notice")
        };
        assert!(message.starts_with("Usage unavailable:"));
        assert!(message.contains("1 response(s) omitted"));
        assert!(message.contains("1 response(s) reported all-zero"));
        assert!(!conv.flush_usage());
    }

    #[test]
    fn mixed_usage_is_marked_incomplete_and_reset_clears_notices() {
        let mut conv = Conversation::new();
        conv.record_response_usage(None);
        conv.add_usage(10, 5, 0);
        assert!(conv.flush_usage());
        assert!(matches!(&conv.items[0], MessageItem::Usage(10, 5, 0, _)));
        assert!(
            matches!(&conv.items[1], MessageItem::Info(s) if s.starts_with("Usage incomplete:"))
        );
        conv.record_response_usage(None);
        conv.reset_accumulated_usage();
        assert!(!conv.flush_usage());
    }

    #[test]
    fn usage_accumulates_and_flushes_once() {
        let mut conv = Conversation::new();
        conv.add_usage(10, 5, 4);
        conv.add_usage(3, 2, 2);
        assert_eq!(conv.accumulated_usage, (13, 7, 6));
        assert!(conv.flush_usage());
        assert_eq!(conv.accumulated_usage, (0, 0, 0));
        assert!(matches!(
            conv.items.last(),
            Some(MessageItem::Usage(13, 7, 6, None))
        ));
        // A second flush with nothing accumulated pushes nothing.
        assert!(!conv.flush_usage());
    }

    #[test]
    fn usage_summary_includes_finished_and_current_turns() {
        let mut conv = Conversation::new();
        conv.add_usage(10, 5, 4);
        assert!(conv.flush_usage());
        conv.add_usage(3, 2, 2);

        assert_eq!(
            conv.usage_summary(),
            UsageSummary {
                input_tokens: 13,
                output_tokens: 7,
                cached_input_tokens: 6,
                turns: 2,
                last_turn: Some((3, 2, 2)),
                last_request_input_tokens: Some(3),
            }
        );
        assert_eq!(conv.usage_summary().total_tokens(), 20);
    }

    #[test]
    fn cooldown_turn_count_ignores_developer_messages() {
        let mut conv = Conversation::new();
        conv.add_input_message(user_message("old"));
        let start = conv.items.len();
        conv.add_input_message(ApiMessageItem::Input(InputMessage {
            content: vec![InputContent::InputText("maintenance".into())],
            role: InputRole::Developer,
            status: Some(OutputStatus::Completed),
        }));
        conv.add_input_message(user_message("first"));
        conv.add_input_message(user_message("second"));
        assert_eq!(conv.user_turns_after(start), 2);
    }
}
