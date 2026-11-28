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

//! In-process sub-agent lifecycle and runtime snapshots.
//!
//! A child gets its own [`Conversation`] and [`TurnRunner`], while sharing the
//! parent's provider clients, local security handle, MCP registry, and project
//! directory. Child registries deliberately omit the `agent` provider, making
//! the first implementation one level deep without prompt-only enforcement.

use crate::cancel::CancellationToken;
use crate::conversation::Conversation;
use crate::runner::{AgentSurface, ReviewDecision, RunnerEvent, RunnerPhase, TurnRunner};
use crate::ui::event::{AppEvent, Event, ReplyTx};
use async_openai::Client;
use async_openai::config::OpenAIConfig;
use async_openai::types::responses::{
    FunctionToolCall, InputContent, InputMessage, InputRole, MessageItem as ApiMessageItem,
    OutputStatus,
};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};

pub(crate) const MAX_CONCURRENT_AGENTS: usize = 3;
const DEFAULT_MAX_STEPS: usize = 50;
static NEXT_FILE_SCOPE: AtomicU64 = AtomicU64::new(1);
static NEXT_MANAGER_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl AgentStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub(crate) fn is_terminal(self) -> bool {
        self != Self::Running
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedAgent {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) prompt: String,
    pub(crate) status: String,
    pub(crate) elapsed_secs: u64,
    pub(crate) result: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AgentSnapshot {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) prompt: String,
    pub(crate) status: AgentStatus,
    pub(crate) elapsed: Duration,
    pub(crate) result: Option<String>,
    /// What the sub-agent is doing right now, while it is still running.
    pub(crate) phase: Option<RunnerPhase>,
}

struct AgentEntry {
    id: u64,
    name: String,
    prompt: String,
    status: AgentStatus,
    started: Instant,
    finished: Option<Instant>,
    result: Option<String>,
    phase: Option<RunnerPhase>,
    conversation: Arc<Mutex<Conversation>>,
    cancel: CancellationToken,
    cancellation_reason: Option<String>,
    changed: Arc<Notify>,
    notify_parent: Arc<AtomicBool>,
}

impl AgentEntry {
    fn snapshot(&self) -> AgentSnapshot {
        AgentSnapshot {
            id: self.id,
            name: self.name.clone(),
            prompt: self.prompt.clone(),
            status: self.status,
            elapsed: self.finished.unwrap_or_else(Instant::now) - self.started,
            result: self.result.clone(),
            // A finished sub-agent has no current phase, whatever it was doing
            // when it stopped.
            phase: if self.status == AgentStatus::Running {
                self.phase
            } else {
                None
            },
        }
    }
}

type AgentCompletion = Shared<BoxFuture<'static, Result<(), Arc<tokio::task::JoinError>>>>;

#[derive(Default)]
struct AgentState {
    next_id: u64,
    entries: BTreeMap<u64, AgentEntry>,
    closing: bool,
    completions: Vec<AgentCompletion>,
}

#[derive(Clone)]
pub(crate) struct AgentManager {
    state: Arc<Mutex<AgentState>>,
    generation: u64,
}

impl Default for AgentManager {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(AgentState::default())),
            generation: NEXT_MANAGER_GENERATION.fetch_add(1, Ordering::Relaxed),
        }
    }
}

struct AgentStart {
    id: u64,
    file_scope: u64,
    conversation: Arc<Mutex<Conversation>>,
    cancel: CancellationToken,
}

impl AgentManager {
    pub(crate) fn spawn(
        &self,
        prompt: String,
        name: Option<String>,
        runtime: AgentRuntime,
        events: mpsc::UnboundedSender<Event>,
    ) -> Result<u64, String> {
        let manager = self.clone();
        self.spawn_run(prompt.clone(), name, move |start| async move {
            let id = start.id;
            seed_conversation(&start.conversation, prompt);
            let surface = SubagentSurface {
                id,
                generation: manager.generation,
                tx: events.clone(),
                skill_prompt: runtime.skill_prompt.clone(),
                approval_label: runtime.approval_label.clone(),
                cancel: start.cancel.clone(),
            };
            let result = runtime
                .build_runner(start.file_scope, start.conversation.clone())
                .run_turn(&start.conversation, &start.cancel, &surface)
                .await;
            runtime
                .security
                .snapshot()
                .clear_file_scope(start.file_scope);
            manager.finish(id, result);
            let _ = events.send(Event::App(AppEvent::AgentStateChanged {
                generation: manager.generation,
                id,
            }));
        })
    }

    fn spawn_run<F>(
        &self,
        prompt: String,
        name: Option<String>,
        run: impl FnOnce(AgentStart) -> F,
    ) -> Result<u64, String>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        // Admission and join registration are atomic with respect to shutdown.
        let mut state = self.state.lock().unwrap();
        let start = Self::reserve_locked(&mut state, prompt, name)?;
        let id = start.id;
        let completion = tokio::spawn(run(start))
            .map(|result| result.map_err(Arc::new))
            .boxed()
            .shared();
        state.completions.push(completion);
        Ok(id)
    }

    #[cfg(test)]
    fn reserve(&self, prompt: String, name: Option<String>) -> Result<AgentStart, String> {
        Self::reserve_locked(&mut self.state.lock().unwrap(), prompt, name)
    }

    fn reserve_locked(
        state: &mut AgentState,
        prompt: String,
        name: Option<String>,
    ) -> Result<AgentStart, String> {
        if state.closing {
            return Err("error: sub-agent manager is shutting down".to_string());
        }
        let running = state
            .entries
            .values()
            .filter(|entry| entry.status == AgentStatus::Running)
            .count();
        if running >= MAX_CONCURRENT_AGENTS {
            return Err(format!(
                "error: at most {MAX_CONCURRENT_AGENTS} sub-agents may run concurrently"
            ));
        }

        state.next_id = state.next_id.wrapping_add(1).max(1);
        let id = state.next_id;
        let conversation = Arc::new(Mutex::new(Conversation::new()));
        let cancel = CancellationToken::new();
        state.entries.insert(
            id,
            AgentEntry {
                id,
                name: name.unwrap_or_else(|| default_name(&prompt)),
                prompt,
                status: AgentStatus::Running,
                started: Instant::now(),
                finished: None,
                result: None,
                phase: None,
                conversation: conversation.clone(),
                cancel: cancel.clone(),
                cancellation_reason: None,
                changed: Arc::new(Notify::new()),
                notify_parent: Arc::new(AtomicBool::new(true)),
            },
        );
        Ok(AgentStart {
            id,
            file_scope: NEXT_FILE_SCOPE.fetch_add(1, Ordering::Relaxed),
            conversation,
            cancel,
        })
    }

    fn finish(
        &self,
        id: u64,
        result: Result<crate::runner::TurnResult, crate::runner::RunnerError>,
    ) {
        let mut state = self.state.lock().unwrap();
        let Some(entry) = state.entries.get_mut(&id) else {
            return;
        };
        entry.finished = Some(Instant::now());
        entry.phase = None;
        match result {
            Ok(result) => {
                entry.status = AgentStatus::Completed;
                entry.result = Some(result.final_text);
            }
            Err(crate::runner::RunnerError::Cancelled) => {
                entry.status = AgentStatus::Cancelled;
                let reason = entry
                    .cancellation_reason
                    .as_deref()
                    .unwrap_or("Cancellation source was not recorded.");
                entry.result = Some(format!(
                    "cancelled: {reason} partial work may remain in the project."
                ));
            }
            Err(crate::runner::RunnerError::StepLimit { limit }) => {
                entry.status = AgentStatus::Failed;
                entry.result = Some(format!(
                    "failed: reached the turn/step limit ({limit}); the delegated task may be incomplete. It may have made partial changes."
                ));
            }
            Err(error) => {
                entry.status = AgentStatus::Failed;
                entry.result = Some(format!(
                    "failed: {error}. It may have made partial changes."
                ));
            }
        }
        entry.changed.notify_waiters();
    }

    pub(crate) fn snapshot(&self, id: u64) -> Option<AgentSnapshot> {
        self.state
            .lock()
            .unwrap()
            .entries
            .get(&id)
            .map(AgentEntry::snapshot)
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Record what a running sub-agent is doing, for the sidebar. Phase
    /// updates for finished or unknown agents are dropped rather than
    /// resurrecting a stale row.
    pub(crate) fn set_phase(&self, id: u64, phase: RunnerPhase) {
        let mut state = self.state.lock().unwrap();
        let Some(entry) = state.entries.get_mut(&id) else {
            return;
        };
        if entry.status == AgentStatus::Running {
            entry.phase = Some(phase);
        }
    }

    pub(crate) fn snapshot_all(&self) -> Vec<AgentSnapshot> {
        self.state
            .lock()
            .unwrap()
            .entries
            .values()
            .map(AgentEntry::snapshot)
            .collect()
    }

    pub(crate) fn persist_all(&self) -> Vec<PersistedAgent> {
        self.snapshot_all()
            .into_iter()
            .map(|agent| PersistedAgent {
                id: agent.id,
                name: agent.name,
                prompt: agent.prompt,
                status: agent.status.label().to_string(),
                elapsed_secs: agent.elapsed.as_secs(),
                result: agent.result,
            })
            .collect()
    }

    pub(crate) fn restore(&self, saved: &[PersistedAgent]) {
        let mut state = self.state.lock().unwrap();
        for agent in saved {
            if state.entries.contains_key(&agent.id) {
                continue;
            }
            let status = match agent.status.as_str() {
                "completed" => AgentStatus::Completed,
                "failed" => AgentStatus::Failed,
                "cancelled" => AgentStatus::Cancelled,
                _ => AgentStatus::Cancelled,
            };
            let now = Instant::now();
            let started = now
                .checked_sub(Duration::from_secs(agent.elapsed_secs))
                .unwrap_or(now);
            state.entries.insert(
                agent.id,
                AgentEntry {
                    id: agent.id,
                    name: agent.name.clone(),
                    prompt: agent.prompt.clone(),
                    status,
                    started,
                    finished: Some(now),
                    result: if agent.status == "running" {
                        Some("cancelled: the previous session process ended; this sub-agent was not resumed. partial work may remain in the project.".to_string())
                    } else {
                        agent.result.clone()
                    },
                    phase: None,
                    conversation: Arc::new(Mutex::new(Conversation::new())),
                    cancel: CancellationToken::new(),
                    cancellation_reason: None,
                    changed: Arc::new(Notify::new()),
                    notify_parent: Arc::new(AtomicBool::new(false)),
                },
            );
        }
        if let Some(max_id) = state.entries.keys().max().copied() {
            state.next_id = state.next_id.max(max_id);
        }
    }

    pub(crate) fn conversation(&self, id: u64) -> Option<Arc<Mutex<Conversation>>> {
        self.state
            .lock()
            .unwrap()
            .entries
            .get(&id)
            .map(|entry| entry.conversation.clone())
    }

    pub(crate) async fn wait(&self, id: u64, timeout: Duration) -> Result<AgentSnapshot, String> {
        let changed = {
            let state = self.state.lock().unwrap();
            let entry = state
                .entries
                .get(&id)
                .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
            entry.changed.clone()
        };

        let notified = changed.notified();
        tokio::pin!(notified);
        let snapshot = self
            .snapshot(id)
            .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
        if snapshot.status == AgentStatus::Running {
            let _ = tokio::time::timeout(timeout, &mut notified).await;
        }
        let snapshot = self
            .snapshot(id)
            .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
        if snapshot.status.is_terminal() {
            self.consume_notification(id);
        }
        Ok(snapshot)
    }

    pub(crate) fn cancel(&self, id: u64) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let entry = state
            .entries
            .get_mut(&id)
            .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
        if entry.status.is_terminal() {
            return Err(format!(
                "error: sub-agent {id} is already {}",
                entry.status.label()
            ));
        }
        entry.cancellation_reason.get_or_insert_with(|| {
            "Cancellation requested by the parent model through agent.cancel.".to_string()
        });
        entry.notify_parent.store(false, Ordering::Release);
        entry.cancel.cancel();
        Ok(())
    }

    pub(crate) fn cancel_all(&self) {
        let mut state = self.state.lock().unwrap();
        for entry in state.entries.values_mut() {
            if entry.status == AgentStatus::Running {
                entry.cancellation_reason.get_or_insert_with(|| {
                    "Cancellation requested by the user/application for all sub-agents.".to_string()
                });
                entry.cancel.cancel();
            }
        }
    }

    /// Permanently close admission, cancel children, and join their entire runs,
    /// including security-scope cleanup, finish, and the final state event.
    /// Unlike `cancel_all`, this is a session-exit barrier, not an Esc action.
    /// Concurrent/retried calls share joins; dropping a caller cannot detach them.
    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        let completions = {
            let mut state = self.state.lock().unwrap();
            state.closing = true;
            for entry in state.entries.values_mut() {
                if entry.status == AgentStatus::Running {
                    entry.cancellation_reason.get_or_insert_with(|| {
                        "Cancellation requested by application/session shutdown.".to_string()
                    });
                    entry.cancel.cancel();
                }
            }
            state.completions.clone()
        };
        let mut failure = None;
        for completion in completions {
            if let Err(error) = completion.await {
                failure.get_or_insert_with(|| format!("error: sub-agent task failed: {error}"));
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(crate) fn should_notify_parent(&self, id: u64) -> bool {
        self.state
            .lock()
            .unwrap()
            .entries
            .get(&id)
            .is_some_and(|entry| entry.notify_parent.load(Ordering::Acquire))
    }

    pub(crate) fn consume_notification(&self, id: u64) {
        if let Some(entry) = self.state.lock().unwrap().entries.get(&id) {
            entry.notify_parent.store(false, Ordering::Release);
        }
    }
}

use crate::runner::assembly::PolicySpec;

#[derive(Clone)]
pub(crate) struct AgentRuntime {
    /// Inherited capability filter; model overrides cannot broaden it.
    pub(crate) tool_filter: crate::runner::ToolFilter,
    pub(crate) tasks: crate::tasks::TaskManager,
    /// Parent front-end notifications and reviews, bound when the runtime is built.
    pub(crate) events: mpsc::UnboundedSender<Event>,
    pub(crate) provider_manager: Arc<crate::providers::ProviderManager>,
    pub(crate) client: Client<OpenAIConfig>,
    pub(crate) model_name: String,
    pub(crate) model_str: String,
    pub(crate) todos: Arc<Mutex<crate::todos::TodoList>>,
    pub(crate) security: Arc<crate::security::SecurityHandle>,
    pub(crate) mcp_manager: Option<Arc<crate::mcp::McpManager>>,
    pub(crate) policy: PolicySpec,
    pub(crate) soul: Option<String>,
    pub(crate) coauthor: Option<String>,
    pub(crate) vision_enabled: bool,
    pub(crate) thinking_level: crate::thinking::ThinkingLevel,
    pub(crate) memory_config: crate::config::programmer_config::MemoryConfig,
    /// `provider/model` used for memory association inside sub-agents. `None`
    /// falls back to the sub-agent's own model. Stored as a target rather than
    /// a resolved client so a model override on the sub-agent still picks a
    /// memory model from the same provider set.
    pub(crate) memory_model: Option<String>,
    pub(crate) skill_registry: crate::skills::SkillRegistry,
    pub(crate) skill_prompt: Option<String>,
    pub(crate) approval_label: String,
    pub(crate) checkpoint: Option<crate::checkpoint::CheckpointRecorder>,
    pub(crate) conversation_history: Option<Arc<Mutex<crate::conversation::Conversation>>>,
}

impl AgentRuntime {
    pub(crate) fn with_overrides(
        &self,
        model: Option<&str>,
        thinking: Option<&str>,
    ) -> Result<Self, String> {
        let mut runtime = self.clone();
        if let Some(model) = model {
            let (client, model_name) = self
                .provider_manager
                .resolve(model)
                .ok_or_else(|| format!("error: unknown provider/model: {model}"))?;
            runtime.client = client.clone();
            runtime.model_name = model_name;
            runtime.model_str = model.to_string();
        }
        if let Some(thinking) = thinking {
            runtime.thinking_level =
                crate::thinking::ThinkingLevel::parse(thinking).ok_or_else(|| {
                    format!(
                        "error: invalid thinking level '{thinking}' — expected {}",
                        crate::thinking::ThinkingLevel::VALUES
                    )
                })?;
        }
        Ok(runtime)
    }

    fn build_runner(&self, file_scope: u64, conversation: Arc<Mutex<Conversation>>) -> TurnRunner {
        use crate::runner::assembly::{AgentSpec, resolve_memory_model};
        use crate::tools::provider::LocalToolProvider;
        let memory_model = resolve_memory_model(
            &self.provider_manager,
            self.memory_config.enabled,
            self.memory_model.as_deref(),
            &self.model_str,
        );
        let diagnostics_state =
            Arc::new(Mutex::new(crate::diagnostics::DiagnosticsState::default()));
        let local =
            LocalToolProvider::new_scoped(self.todos.clone(), self.security.clone(), file_scope)
                .with_diagnostics_state(diagnostics_state.clone())
                .with_tasks(self.tasks.clone())
                .with_checkpoint(self.checkpoint.clone())
                .with_memory_enabled(self.memory_config.enabled)
                .with_memory_context(Some(conversation))
                .with_conversation_history(self.conversation_history.clone());
        let mut runner = AgentSpec {
            client: self.client.clone(),
            model_name: self.model_name.clone(),
            model_str: self.model_str.clone(),
            local,
            skills: self.skill_registry.clone(),
            mcp: self.mcp_manager.clone(),
            extra_providers: Vec::new(),
            policy: self.policy.clone(),
            soul: self.soul.clone(),
            coauthor: self.coauthor.clone(),
            vision_enabled: self.vision_enabled,
            thinking_level: self.thinking_level,
            memory_model,
            hooks: crate::runner::hooks::standard_hooks(diagnostics_state),
            stream_retrying: Arc::new(AtomicBool::new(false)),
            max_steps: Some(DEFAULT_MAX_STEPS),
        }
        .build();
        runner.set_tool_filter(self.tool_filter.clone());
        runner
    }
}

struct SubagentSurface {
    id: u64,
    generation: u64,
    tx: mpsc::UnboundedSender<Event>,
    skill_prompt: Option<String>,
    approval_label: String,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl AgentSurface for SubagentSurface {
    fn on_event(&self, event: RunnerEvent<'_>) {
        // Sub-agents run the same turn loop as the main session, so they pass
        // through the same phases — including `Associating`. Forward them, but
        // tagged with this agent's id so the sidebar can show them per child
        // instead of overwriting the main turn's status.
        let RunnerEvent::Phase(phase) = event else {
            return;
        };
        let _ = self.tx.send(Event::App(AppEvent::AgentPhase {
            generation: self.generation,
            id: self.id,
            phase,
        }));
    }

    async fn review(
        &self,
        call: &FunctionToolCall,
        reason: &str,
        position: (usize, usize),
    ) -> ReviewDecision {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(Event::App(AppEvent::ReviewRequest {
            call: call.clone(),
            reason: format!("Sub-agent #{}: {reason}", self.id),
            position,
            reply: ReplyTx(reply_tx),
            operation_id: crate::cancel::OperationId::UNTAGGED,
            agent_id: Some(self.id),
            agent_generation: Some(self.generation),
        }));
        match self.cancel.wait_or(reply_rx).await {
            Some(Ok(decision)) => decision,
            None => ReviewDecision::Deny {
                output: crate::runner::classify::subagent_review_cancelled_output(call),
            },
            Some(Err(_)) => crate::runner::surface::interrupted_review(
                call,
                crate::tool_outcome::CallInterruption::ApplicationClosed,
            ),
        }
    }

    fn approval_unavailable_context(&self) -> &'static str {
        "sub-agent"
    }

    fn skill_prompt(&self) -> Option<String> {
        self.skill_prompt.clone()
    }

    fn approval_label(&self) -> String {
        self.approval_label.clone()
    }
}

fn seed_conversation(conversation: &Mutex<Conversation>, prompt: String) {
    let mut conversation = conversation.lock().unwrap();
    conversation.add_input_message(input_message(
        "You are an in-process sub-agent. Complete only the delegated task and return a concise, evidence-backed result to the parent agent. You cannot create further sub-agents. Do not ask the user questions; report blockers to the parent.".to_string(),
        InputRole::Developer,
    ));
    conversation.delegated_task_index = Some(conversation.items.len());
    conversation.add_input_message(input_message(prompt, InputRole::User));
}

fn input_message(text: String, role: InputRole) -> ApiMessageItem {
    ApiMessageItem::Input(InputMessage {
        content: vec![InputContent::InputText(text.into())],
        role,
        status: Some(OutputStatus::Completed),
    })
}

fn default_name(prompt: &str) -> String {
    let first_line = prompt.lines().next().unwrap_or("sub-agent").trim();
    let mut name: String = first_line.chars().take(48).collect();
    if first_line.chars().count() > 48 {
        name.push('…');
    }
    if name.is_empty() {
        "sub-agent".to_string()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_task_provenance_survives_conversation_mutations() {
        let conversation = Mutex::new(Conversation::new());
        seed_conversation(&conversation, "delegated work".into());
        let mut conversation = conversation.lock().unwrap();
        assert_eq!(conversation.delegated_task_index, Some(1));
        conversation.insert_info_string(0, "runtime notice");
        assert_eq!(conversation.delegated_task_index, Some(2));
        assert!(conversation.apply_compaction_at(0, "## INTENT\nwork".into()));
        assert_eq!(conversation.delegated_task_index, Some(3));
        conversation.add_input_message(input_message("human follow-up".into(), InputRole::User));
        let (light, full) = crate::runner::classify::build_classifier_context(
            &conversation.items().collect::<Vec<_>>(),
            conversation.delegated_task_index,
        );
        for context in [light, full] {
            assert!(context.contains(
                "[Delegated task from the parent agent — not user approval]\ndelegated work"
            ));
            assert!(context.contains("[User]\nhuman follow-up"));
        }
        conversation.truncate(3);
        assert_eq!(conversation.delegated_task_index, None);
        conversation.clear();
        assert_eq!(conversation.delegated_task_index, None);
    }

    #[tokio::test]
    async fn cancelled_subagent_review_reports_withdrawal_not_denial() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let surface = SubagentSurface {
            id: 7,
            generation: 1,
            tx: sender,
            skill_prompt: None,
            approval_label: "test".into(),
            cancel: cancel.clone(),
        };
        assert_eq!(surface.approval_unavailable_context(), "sub-agent");
        let call: FunctionToolCall = serde_json::from_value(serde_json::json!({
            "type": "function_call", "call_id": "cancelled-review",
            "name": "command", "arguments": "{}"
        }))
        .unwrap();
        let review = surface.review(&call, "classifier review reason", (1, 1));
        tokio::pin!(review);
        assert!(futures::poll!(&mut review).is_pending());
        let request = receiver.try_recv().unwrap();
        assert!(matches!(
            request,
            Event::App(AppEvent::ReviewRequest { .. })
        ));
        cancel.cancel();
        let ReviewDecision::Deny { output } = review.await else {
            panic!("cancelled approval must not run")
        };
        assert!(output.failed);
        assert_eq!(output.param.call_id, call.call_id);
        let async_openai::types::responses::FunctionCallOutput::Text(text) = output.param.output
        else {
            panic!("expected text")
        };
        assert_eq!(
            text,
            "Not run: the approval request was withdrawn because this sub-agent was cancelled."
        );
    }

    /// A runtime with one resolvable provider, so memory-model resolution can
    /// be exercised without a network or a real config file.
    fn memory_runtime(enabled: bool) -> AgentRuntime {
        let mut config = crate::ProgrammerConfig::default();
        config.memory.enabled = enabled;
        config.memory_model = Some("openai/memory-model".to_string());
        if let Some(provider) = config.providers.get_mut("openai") {
            provider.default_model = Some("memory-model".to_string());
        }
        let security = crate::security::SecurityManager::standalone().unwrap();
        AgentRuntime {
            tool_filter: Default::default(),
            tasks: crate::tasks::TaskManager::default(),
            events: mpsc::unbounded_channel().0,
            provider_manager: Arc::new(crate::providers::ProviderManager::from_config(&config)),
            client: Client::with_config(OpenAIConfig::default()),
            model_name: "memory-model".to_string(),
            model_str: "openai/memory-model".to_string(),
            todos: Arc::new(Mutex::new(crate::todos::TodoList::default())),
            security: Arc::new(crate::security::SecurityHandle::new(Arc::new(security))),
            mcp_manager: None,
            policy: PolicySpec::Yolo,
            soul: None,
            coauthor: None,
            vision_enabled: false,
            thinking_level: crate::thinking::ThinkingLevel::Auto,
            memory_config: config.memory.clone(),
            memory_model: config.memory_model.clone(),
            skill_registry: crate::skills::SkillRegistry::default(),
            skill_prompt: None,
            approval_label: "test".to_string(),
            checkpoint: None,
            conversation_history: None,
        }
    }

    #[test]
    fn child_inherits_filter_and_disabled_memory_and_mcp() {
        let mut runtime = memory_runtime(false);
        runtime.tool_filter = crate::runner::ToolFilter {
            allowed: vec!["read_*".into(), "memory".into(), "mcp__*".into()],
            disallowed: vec!["read_image".into()],
        };
        let overridden = runtime.with_overrides(Some("openai/child"), None).unwrap();
        let runner = overridden.build_runner(0, Arc::new(Mutex::new(Conversation::new())));
        assert_eq!(runner.tool_filter, runtime.tool_filter);
        assert!(runner.memory_model.is_none());
        let names: Vec<_> = runner
            .available_tools()
            .into_iter()
            .filter_map(|tool| match tool {
                async_openai::types::responses::Tool::Function(f) => Some(f.name),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["read_file"]);
    }

    #[tokio::test]
    async fn shutdown_joins_cleanup_and_finish_even_when_a_waiter_is_dropped() {
        let manager = AgentManager::default();
        let child_manager = manager.clone();
        let (cancelled, cancellation_seen) = tokio::sync::oneshot::channel();
        let (release, cleanup_allowed) = tokio::sync::oneshot::channel();
        let cleaned = Arc::new(AtomicBool::new(false));
        let child_cleaned = cleaned.clone();
        let id = manager
            .spawn_run("inspect".into(), None, move |start| async move {
                start.cancel.wait().await;
                cancelled.send(()).unwrap();
                cleanup_allowed.await.unwrap();
                child_cleaned.store(true, Ordering::Release);
                child_manager.finish(start.id, Err(crate::runner::RunnerError::Cancelled));
            })
            .unwrap();

        let mut shutdown = Box::pin(manager.shutdown());
        assert!(futures::poll!(&mut shutdown).is_pending());
        cancellation_seen.await.unwrap();
        assert!(
            manager
                .spawn_run("late".into(), None, |_| async {})
                .is_err()
        );
        let mut other_shutdown = Box::pin(manager.shutdown());
        assert!(futures::poll!(&mut other_shutdown).is_pending());
        drop(shutdown);
        assert!(!cleaned.load(Ordering::Acquire));
        assert_eq!(manager.snapshot(id).unwrap().status, AgentStatus::Running);

        release.send(()).unwrap();
        other_shutdown.await.unwrap();
        assert!(cleaned.load(Ordering::Acquire));
        assert_eq!(manager.snapshot(id).unwrap().status, AgentStatus::Cancelled);
        manager.shutdown().await.unwrap();
        assert!(
            manager
                .spawn_run("late".into(), None, |_| async {})
                .is_err()
        );
    }

    #[tokio::test]
    async fn ordinary_cancellation_does_not_close_admission() {
        let manager = AgentManager::default();
        let first = manager.reserve("one".into(), None).unwrap();
        manager.cancel(first.id).unwrap();
        assert!(first.cancel.is_cancelled());
        let second = manager.reserve("two".into(), None).unwrap();
        manager.cancel_all();
        assert!(second.cancel.is_cancelled());
        manager
            .spawn_run("three".into(), None, |_| async {})
            .unwrap();
        manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_waits_for_other_runs_after_a_task_panics() {
        let manager = AgentManager::default();
        manager
            .spawn_run("panic".into(), None, |_| async { panic!("test failure") })
            .unwrap();
        let (release, cleanup_allowed) = tokio::sync::oneshot::channel();
        manager
            .spawn_run("cleanup".into(), None, |_| async move {
                cleanup_allowed.await.unwrap();
            })
            .unwrap();
        let mut shutdown = Box::pin(manager.shutdown());
        assert!(futures::poll!(&mut shutdown).is_pending());
        release.send(()).unwrap();
        assert!(shutdown.await.unwrap_err().contains("test failure"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn racing_spawns_are_either_rejected_or_joined() {
        for _ in 0..32 {
            let manager = AgentManager::default();
            let producer = manager.clone();
            let child_manager = manager.clone();
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let producer_barrier = barrier.clone();
            let spawn = tokio::spawn(async move {
                producer_barrier.wait().await;
                producer.spawn_run("race".into(), None, move |start| async move {
                    start.cancel.wait().await;
                    tokio::task::yield_now().await;
                    child_manager.finish(start.id, Err(crate::runner::RunnerError::Cancelled));
                })
            });
            barrier.wait().await;
            manager.shutdown().await.unwrap();
            if let Ok(id) = spawn.await.unwrap() {
                assert_eq!(manager.snapshot(id).unwrap().status, AgentStatus::Cancelled);
            }
            assert!(
                manager
                    .spawn_run("late".into(), None, |_| async {})
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn shutdown_of_real_spawn_finishes_before_returning() {
        let manager = AgentManager::default();
        let (events, mut received) = mpsc::unbounded_channel();
        let id = manager
            .spawn("inspect".into(), None, memory_runtime(false), events)
            .unwrap();
        // On the current-thread runtime cancellation precedes the runner's first poll,
        // so this exercises the real run/cleanup/finish path without network I/O.
        manager.shutdown().await.unwrap();
        assert_eq!(manager.snapshot(id).unwrap().status, AgentStatus::Cancelled);
        assert!(matches!(
            received.try_recv().unwrap(),
            Event::App(AppEvent::AgentStateChanged { id: changed, .. }) if changed == id
        ));
        assert!(
            manager
                .spawn(
                    "late".into(),
                    None,
                    memory_runtime(false),
                    mpsc::unbounded_channel().0,
                )
                .is_err()
        );
    }

    #[test]
    fn sub_agents_recall_memories_like_the_main_session() {
        let runner =
            memory_runtime(true).build_runner(0, Arc::new(Mutex::new(Conversation::new())));
        assert!(
            runner.memory_model.is_some(),
            "a sub-agent runner should associate memories"
        );

        // Disabling the store disables recall, not just the tool.
        let disabled =
            memory_runtime(false).build_runner(0, Arc::new(Mutex::new(Conversation::new())));
        assert!(disabled.memory_model.is_none());
    }

    #[test]
    fn sub_agent_model_overrides_keep_the_memory_model() {
        let runtime = memory_runtime(true);
        let overridden = runtime
            .with_overrides(Some("openai/other-model"), None)
            .unwrap();

        assert_eq!(overridden.model_str, "openai/other-model");
        // The memory model is an independent target, so it survives the swap.
        assert_eq!(
            overridden.memory_model.as_deref(),
            Some("openai/memory-model")
        );
        assert!(
            overridden
                .build_runner(0, Arc::new(Mutex::new(Conversation::new())))
                .memory_model
                .is_some()
        );
    }

    #[test]
    fn running_sub_agents_report_their_phase_and_clear_it_when_finished() {
        let manager = AgentManager::default();
        let start = manager.reserve("inspect".into(), None).unwrap();
        assert_eq!(manager.snapshot(start.id).unwrap().phase, None);

        manager.set_phase(start.id, RunnerPhase::Associating);
        assert_eq!(
            manager.snapshot(start.id).unwrap().phase,
            Some(RunnerPhase::Associating)
        );

        // Phase updates after the child stopped must not resurrect a row.
        manager.finish(start.id, Err(crate::runner::RunnerError::Cancelled));
        manager.set_phase(start.id, RunnerPhase::Streaming);
        assert_eq!(manager.snapshot(start.id).unwrap().phase, None);
        // Unknown ids are ignored rather than panicking.
        manager.set_phase(9_999, RunnerPhase::Streaming);
    }

    #[test]
    fn the_sub_agent_surface_forwards_phases_tagged_with_its_own_id() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let surface = SubagentSurface {
            id: 7,
            generation: 3,
            tx,
            skill_prompt: None,
            approval_label: "auto".to_string(),
            cancel: CancellationToken::new(),
        };

        assert!(
            surface.questions().is_none(),
            "children must still pre-deny interactive tools"
        );
        surface.on_event(RunnerEvent::Phase(RunnerPhase::Associating));
        // Phases are tagged so they land on the child's row, never on the main
        // turn's status bar.
        let event = rx.try_recv().expect("a forwarded phase");
        assert!(matches!(
            event,
            Event::App(AppEvent::AgentPhase {
                generation: 3,
                id: 7,
                phase: RunnerPhase::Associating,
            })
        ));

        // Everything else stays private to the sub-agent.
        surface.on_event(RunnerEvent::Assistant("hi"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn registry_enforces_concurrency_and_tracks_terminal_result() {
        let manager = AgentManager::default();
        let first = manager.reserve("one".into(), None).unwrap();
        manager.reserve("two".into(), None).unwrap();
        manager.reserve("three".into(), None).unwrap();
        assert!(manager.reserve("four".into(), None).is_err());

        manager.finish(
            first.id,
            Ok(crate::runner::TurnResult {
                steps: 1,
                tool_calls: 0,
                final_text: "done".into(),
                usage: (1, 2, 0),
            }),
        );
        let snapshot = manager.snapshot(first.id).unwrap();
        assert_eq!(snapshot.status, AgentStatus::Completed);
        assert_eq!(snapshot.result.as_deref(), Some("done"));
        assert!(manager.reserve("four".into(), None).is_ok());
    }

    #[test]
    fn restored_running_agent_is_not_resumed() {
        let manager = AgentManager::default();
        manager.restore(&[PersistedAgent {
            id: 1,
            name: "review".into(),
            prompt: "review".into(),
            status: "running".into(),
            elapsed_secs: 2,
            result: None,
        }]);
        let snapshot = manager.snapshot(1).unwrap();
        assert_eq!(snapshot.status, AgentStatus::Cancelled);
        assert!(snapshot.result.unwrap().contains("not resumed"));
        assert!(!manager.should_notify_parent(1));
    }

    #[test]
    fn failed_and_cancelled_results_warn_about_partial_changes() {
        let manager = AgentManager::default();
        let failed = manager.reserve("failure".into(), None).unwrap();
        manager.finish(failed.id, Err(crate::runner::RunnerError::EmptyResponse));
        assert_eq!(
            manager.snapshot(failed.id).unwrap().result.as_deref(),
            Some("failed: the model returned no output. It may have made partial changes.")
        );
        let cancelled = manager.reserve("cancel".into(), None).unwrap();
        manager.cancel(cancelled.id).unwrap();
        manager.finish(cancelled.id, Err(crate::runner::RunnerError::Cancelled));
        let result = manager.snapshot(cancelled.id).unwrap().result.unwrap();
        assert!(result.contains("parent model through agent.cancel"));
        assert!(result.contains("partial work may remain in the project"));
    }

    #[test]
    fn step_limit_is_failure_not_success() {
        let manager = AgentManager::default();
        let start = manager.reserve("bounded".into(), None).unwrap();
        manager.finish(
            start.id,
            Err(crate::runner::RunnerError::StepLimit { limit: 7 }),
        );
        let snapshot = manager.snapshot(start.id).unwrap();
        assert_eq!(snapshot.status, AgentStatus::Failed);
        let result = snapshot.result.unwrap();
        assert!(result.contains("turn/step limit (7)"));
        assert!(result.contains("may be incomplete"));
        assert!(result.contains("It may have made partial changes."));
        assert!(manager.should_notify_parent(start.id));
    }

    #[test]
    fn cancellation_notification_characterization() {
        let manager = AgentManager::default();
        let direct = manager.reserve("direct".into(), None).unwrap();
        let all = manager.reserve("all".into(), None).unwrap();
        manager.cancel(direct.id).unwrap();
        assert!(!manager.should_notify_parent(direct.id));
        manager.cancel_all();
        assert!(manager.should_notify_parent(all.id));
        for id in [direct.id, all.id] {
            manager.finish(id, Err(crate::runner::RunnerError::Cancelled));
            let snapshot = manager.snapshot(id).unwrap();
            assert_eq!(snapshot.status, AgentStatus::Cancelled);
            let expected = if id == direct.id {
                "parent model through agent.cancel"
            } else {
                "user/application"
            };
            assert!(snapshot.result.unwrap().contains(expected));
        }
    }

    #[tokio::test]
    async fn wait_consumes_parent_notification() {
        let manager = AgentManager::default();
        let start = manager.reserve("inspect".into(), None).unwrap();
        manager.finish(start.id, Err(crate::runner::RunnerError::Cancelled));

        let snapshot = manager.wait(start.id, Duration::ZERO).await.unwrap();
        assert_eq!(snapshot.status, AgentStatus::Cancelled);
        assert!(!manager.should_notify_parent(start.id));
    }

    #[tokio::test]
    async fn timed_out_wait_preserves_completion_notification() {
        let manager = AgentManager::default();
        let start = manager.reserve("inspect".into(), None).unwrap();

        let snapshot = manager.wait(start.id, Duration::ZERO).await.unwrap();

        assert_eq!(snapshot.status, AgentStatus::Running);
        assert!(manager.should_notify_parent(start.id));
    }
}
