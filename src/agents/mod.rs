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
use crate::ui::event::{AppEvent, Event};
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
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{Notify, mpsc, oneshot};

pub(crate) const MAX_CONCURRENT_AGENTS: usize = 3;
const DEFAULT_MAX_STEPS: usize = 50;
static NEXT_FILE_SCOPE: AtomicU64 = AtomicU64::new(1);
static NEXT_MANAGER_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentStatus {
    Running,
    WaitingForParent,
    Completed,
    Failed,
    Cancelled,
}

impl AgentStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::WaitingForParent => "waiting_for_parent",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Requested child configuration; effective capabilities also obey the parent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AgentSettings {
    pub(crate) model: String,
    pub(crate) thinking: crate::thinking::ThinkingLevel,
    pub(crate) workspace: std::path::PathBuf,
    pub(crate) tools: Option<Vec<String>>,
    pub(crate) filesystem: crate::security::FilesystemScope,
}

struct AgentBinding {
    tasks: crate::tasks::TaskManager,
    settings: AgentSettings,
    parent_filter: crate::runner::ToolFilter,
    parent_security: Arc<crate::security::SecurityHandle>,
    security: Arc<crate::security::SecurityHandle>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedAgent {
    #[serde(default)]
    pub(crate) settings: Option<AgentSettings>,
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) prompt: String,
    pub(crate) status: String,
    pub(crate) elapsed_secs: u64,
    pub(crate) result: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AgentSnapshot {
    pub(crate) settings: Option<AgentSettings>,
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) prompt: String,
    pub(crate) status: AgentStatus,
    pub(crate) elapsed: Duration,
    pub(crate) result: Option<String>,
    /// What the sub-agent is doing right now, while it is still running.
    pub(crate) phase: Option<RunnerPhase>,
    pub(crate) pending_question: Option<String>,
    pub(crate) message_summary: String,
}

struct AgentEntry {
    settings: Option<AgentSettings>,
    binding: Option<AgentBinding>,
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
    restored: bool,
    pending_question: Option<String>,
    reply: Option<oneshot::Sender<String>>,
    changed: Arc<Notify>,
    notify_parent: Arc<AtomicBool>,
}

impl AgentEntry {
    fn snapshot(&self) -> AgentSnapshot {
        AgentSnapshot {
            settings: self.settings.clone(),
            id: self.id,
            name: self.name.clone(),
            prompt: self.prompt.clone(),
            status: self.status,
            elapsed: self.finished.unwrap_or_else(Instant::now) - self.started,
            result: self.result.clone(),
            pending_question: self.pending_question.clone(),
            message_summary: if self.pending_question.is_some() {
                "Awaiting parent reply".into()
            } else {
                String::new()
            },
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
    inboxes: BTreeMap<Option<u64>, Vec<String>>,
    message_history: BTreeMap<(Option<u64>, Option<u64>), (usize, SystemTime)>,
    events: Option<mpsc::UnboundedSender<Event>>,
    parent_finished: bool,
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
    pub(crate) fn settings(&self, id: u64) -> Result<AgentSettings, String> {
        self.state
            .lock()
            .unwrap()
            .entries
            .get(&id)
            .and_then(|entry| entry.settings.clone())
            .ok_or_else(|| format!("error: no saved settings for sub-agent {id}"))
    }

    pub(crate) fn current_tool_filter(&self, id: u64) -> Option<crate::runner::ToolFilter> {
        let state = self.state.lock().unwrap();
        let binding = state.entries.get(&id)?.binding.as_ref()?;
        let child = match &binding.settings.tools {
            None => crate::runner::ToolFilter::default(),
            Some(tools) if tools.is_empty() => crate::runner::ToolFilter {
                allowed: Vec::new(),
                disallowed: vec!["*".into()],
            },
            Some(tools) => crate::runner::ToolFilter {
                allowed: tools.clone(),
                disallowed: Vec::new(),
            },
        };
        let mut filter = binding.parent_filter.intersect(&child);
        let narrowed = binding.settings.filesystem.read.is_some()
            || binding.settings.filesystem.write.is_some()
            || binding.settings.workspace != binding.parent_security.snapshot().workspace_path();
        if narrowed && binding.settings.tools.is_none() {
            filter.disallowed.push("mcp__*".into());
        }
        if narrowed
            && binding.security.snapshot().sandbox_mode() == crate::security::SandboxMode::Off
        {
            for name in ["command", "task"] {
                if !binding
                    .settings
                    .tools
                    .as_ref()
                    .is_some_and(|tools| tools.iter().any(|tool| tool == name))
                {
                    filter.disallowed.push(name.into());
                }
            }
        }
        Some(filter)
    }

    pub(crate) fn parent_security(&self, id: u64) -> Option<Arc<crate::security::SecurityHandle>> {
        self.state
            .lock()
            .unwrap()
            .entries
            .get(&id)?
            .binding
            .as_ref()
            .map(|binding| binding.parent_security.clone())
    }

    pub(crate) fn child_tasks(&self, id: u64) -> Option<crate::tasks::TaskManager> {
        self.state
            .lock()
            .unwrap()
            .entries
            .get(&id)?
            .binding
            .as_ref()
            .map(|binding| binding.tasks.clone())
    }

    fn child_security(&self, id: u64) -> Option<Arc<crate::security::SecurityHandle>> {
        self.state
            .lock()
            .unwrap()
            .entries
            .get(&id)?
            .binding
            .as_ref()
            .map(|binding| binding.security.clone())
    }

    pub(crate) fn configure(
        &self,
        id: u64,
        tools: Option<Vec<String>>,
        filesystem: Option<crate::security::FilesystemScope>,
    ) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let entry = state
            .entries
            .get_mut(&id)
            .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
        if entry.status.is_terminal() {
            return Err(
                "error: configure requires an active child; use continue for a terminal child"
                    .into(),
            );
        }
        let binding = entry
            .binding
            .as_mut()
            .ok_or_else(|| "error: child has no runtime settings".to_string())?;
        let running_tasks: Vec<_> = binding
            .tasks
            .snapshot_all()
            .into_iter()
            .filter(|task| task.status == crate::tasks::TaskStatus::Running)
            .map(|task| task.id.to_string())
            .collect();
        let filesystem_broadens = match &filesystem {
            None => true,
            Some(next) => binding
                .security
                .snapshot()
                .scope_change_only_broadens(next.clone())?,
        };
        if !(running_tasks.is_empty() || filesystem_broadens) {
            return Err(format!(
                "error: cannot prove this capability change only broadens access; kill this child's running task ids [{}] with task action=kill before tightening capabilities. Existing processes retain their original sandbox",
                running_tasks.join(", ")
            ));
        }
        // Validate and apply the fallible boundary before changing any settings.
        if let Some(filesystem) = filesystem {
            binding
                .security
                .snapshot()
                .update_filesystem_scope(filesystem.clone())?;
            binding.settings.filesystem = filesystem;
        }
        if let Some(tools) = tools {
            binding.settings.tools = Some(tools);
        }
        entry.settings = Some(binding.settings.clone());
        self.notify_state(&state, id);
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn spawn(
        &self,
        prompt: String,
        name: Option<String>,
        runtime: AgentRuntime,
        events: mpsc::UnboundedSender<Event>,
    ) -> Result<u64, String> {
        let settings = runtime.default_settings();
        self.spawn_configured(prompt, name, runtime, events, settings)
    }

    pub(crate) fn spawn_configured(
        &self,
        prompt: String,
        name: Option<String>,
        runtime: AgentRuntime,
        events: mpsc::UnboundedSender<Event>,
        settings: AgentSettings,
    ) -> Result<u64, String> {
        let binding = runtime.bind(settings)?;
        self.state.lock().unwrap().events = Some(events.clone());
        let manager = self.clone();
        self.spawn_run_bound(
            prompt.clone(),
            name,
            Some(binding),
            move |start| async move {
                let id = start.id;
                start.conversation.lock().unwrap().initialize_workspace(
                    manager
                        .settings(id)
                        .expect("bound child settings")
                        .workspace,
                );
                seed_conversation(&start.conversation, prompt);
                let surface = SubagentSurface {
                    manager: manager.clone(),
                    id,
                    generation: manager.generation,
                    tx: events.clone(),
                    skill_prompt: runtime.skill_prompt.clone(),
                    approval_label: runtime.approval_label.clone(),
                    cancel: start.cancel.clone(),
                };
                let result = runtime
                    .build_runner(
                        start.file_scope,
                        start.conversation.clone(),
                        manager.clone(),
                        id,
                    )
                    .run_turn(&start.conversation, &start.cancel, &surface)
                    .await;
                manager
                    .child_security(id)
                    .unwrap_or_else(|| runtime.security.clone())
                    .snapshot()
                    .clear_file_scope(start.file_scope);
                if let Some(tasks) = manager.child_tasks(id) {
                    tasks.kill_all();
                }
                manager.finish(id, result);
                let _ = events.send(Event::App(AppEvent::AgentStateChanged {
                    generation: manager.generation,
                    id,
                }));
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn continue_agent(
        &self,
        id: u64,
        prompt: String,
        runtime: AgentRuntime,
        events: mpsc::UnboundedSender<Event>,
    ) -> Result<(), String> {
        let settings = self
            .settings(id)
            .unwrap_or_else(|_| runtime.default_settings());
        let runtime =
            runtime.with_overrides(Some(&settings.model), Some(settings.thinking.label()))?;
        self.continue_configured(id, prompt, runtime, events, settings)
    }

    pub(crate) fn continue_configured(
        &self,
        id: u64,
        prompt: String,
        runtime: AgentRuntime,
        events: mpsc::UnboundedSender<Event>,
        settings: AgentSettings,
    ) -> Result<(), String> {
        let mut binding = runtime.bind(settings)?;
        let mut state = self.state.lock().unwrap();
        let start = Self::continue_locked_in_workspace(
            &mut state,
            id,
            prompt,
            Some(binding.settings.workspace.clone()),
        )?;
        let entry = state.entries.get_mut(&id).unwrap();
        if let Some(previous) = &entry.binding {
            binding.tasks = previous.tasks.clone();
        }
        entry.settings = Some(binding.settings.clone());
        entry.binding = Some(binding);
        state.events = Some(events.clone());
        let manager = self.clone();
        let completion = tokio::spawn(async move {
            let surface = SubagentSurface {
                manager: manager.clone(),
                id,
                generation: manager.generation,
                tx: events.clone(),
                skill_prompt: runtime.skill_prompt.clone(),
                approval_label: runtime.approval_label.clone(),
                cancel: start.cancel.clone(),
            };
            let result = runtime
                .build_runner(
                    start.file_scope,
                    start.conversation.clone(),
                    manager.clone(),
                    id,
                )
                .run_turn(&start.conversation, &start.cancel, &surface)
                .await;
            manager
                .child_security(id)
                .unwrap_or_else(|| runtime.security.clone())
                .snapshot()
                .clear_file_scope(start.file_scope);
            if let Some(tasks) = manager.child_tasks(id) {
                tasks.kill_all();
            }
            manager.finish(id, result);
            let _ = events.send(Event::App(AppEvent::AgentStateChanged {
                generation: manager.generation,
                id,
            }));
        })
        .map(|result| result.map_err(Arc::new))
        .boxed()
        .shared();
        state.completions.push(completion);
        Ok(())
    }

    #[cfg(test)]
    fn continue_locked(
        state: &mut AgentState,
        id: u64,
        prompt: String,
    ) -> Result<AgentStart, String> {
        Self::continue_locked_in_workspace(state, id, prompt, None)
    }

    fn continue_locked_in_workspace(
        state: &mut AgentState,
        id: u64,
        prompt: String,
        workspace: Option<std::path::PathBuf>,
    ) -> Result<AgentStart, String> {
        if state.closing {
            return Err("error: sub-agent manager is shutting down".into());
        }
        let entry = state
            .entries
            .get(&id)
            .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
        if entry.restored {
            return Err("error: restored session context was not saved; use agent spawn with the prior result to start a new agent.".into());
        }
        if !entry.status.is_terminal() {
            return Err(format!(
                "error: sub-agent {id} is still active; use agent send to message it."
            ));
        }
        if state
            .entries
            .values()
            .filter(|entry| !entry.status.is_terminal())
            .count()
            >= MAX_CONCURRENT_AGENTS
        {
            return Err(format!(
                "error: at most {MAX_CONCURRENT_AGENTS} sub-agents may run concurrently"
            ));
        }
        let entry = state.entries.get_mut(&id).unwrap();
        if let Some(workspace) = workspace {
            let changed = entry
                .settings
                .as_ref()
                .is_some_and(|settings| settings.workspace != workspace);
            let mut conversation = entry.conversation.lock().unwrap();
            conversation.set_workspace(workspace.clone());
            if changed {
                conversation.add_input_message(input_message(
                    format!("[Runtime note, not written by the user]\nThe effective workspace is now {}. The system message's Working directory is outdated until the next context compaction; this note takes precedence. All relative tool paths resolve against this new workspace.", workspace.display()),
                    InputRole::Developer,
                ));
            }
        }
        entry
            .conversation
            .lock()
            .unwrap()
            .add_delegated_input(prompt);
        entry.status = AgentStatus::Running;
        entry.started = Instant::now();
        entry.finished = None;
        entry.result = None;
        entry.phase = None;
        entry.cancel = CancellationToken::new();
        entry.cancellation_reason = None;
        entry.notify_parent.store(true, Ordering::Release);
        Ok(AgentStart {
            id,
            file_scope: NEXT_FILE_SCOPE.fetch_add(1, Ordering::Relaxed),
            conversation: entry.conversation.clone(),
            cancel: entry.cancel.clone(),
        })
    }

    fn notify_state(&self, state: &AgentState, id: u64) {
        if let Some(events) = &state.events {
            let _ = events.send(Event::App(AppEvent::AgentStateChanged {
                generation: self.generation,
                id,
            }));
        }
    }

    pub(crate) async fn ask_parent(&self, id: u64, message: String) -> Result<String, String> {
        let (receiver, cancel) = {
            let mut state = self.state.lock().unwrap();
            if state.closing || state.parent_finished {
                return Err("[Runtime note, not written by the user] Not executed: the parent turn ended or the session is shutting down; no parent reply is available.".into());
            }
            let entry = state
                .entries
                .get_mut(&id)
                .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
            if entry.status != AgentStatus::Running || entry.cancel.is_cancelled() {
                return Err(format!(
                    "[Runtime note, not written by the user] Not executed: sub-agent cannot ask in its current state. {}",
                    entry
                        .cancellation_reason
                        .as_deref()
                        .unwrap_or("The sub-agent is not running.")
                ));
            }
            let (sender, receiver) = oneshot::channel();
            entry.reply = Some(sender);
            entry.pending_question = Some(message);
            entry.status = AgentStatus::WaitingForParent;
            entry.notify_parent.store(true, Ordering::Release);
            entry.changed.notify_waiters();
            let cancel = entry.cancel.clone();
            self.notify_state(&state, id);
            (receiver, cancel)
        };
        // The runner may drop this future when cancellation wins its outer select.
        // Cleanup must therefore run on drop, not only after the reply await.
        struct PendingQuestion<'a> {
            manager: &'a AgentManager,
            id: u64,
        }
        impl Drop for PendingQuestion<'_> {
            fn drop(&mut self) {
                let mut state = self.manager.state.lock().unwrap();
                if let Some(entry) = state.entries.get_mut(&self.id) {
                    entry.pending_question = None;
                    entry.reply = None;
                    if entry.status == AgentStatus::WaitingForParent {
                        entry.status = AgentStatus::Running;
                    }
                }
                self.manager.notify_state(&state, self.id);
            }
        }
        let question = PendingQuestion { manager: self, id };
        let result: Result<String, String> = tokio::select! {
            biased;
            _ = cancel.wait() => Err("error: sub-agent cancelled while waiting for parent".into()),
            reply = receiver => reply.map_err(|_| "error: parent is no longer available to reply".into()),
        };
        drop(question);
        let state = self.state.lock().unwrap();
        result.map_err(|_| {
            let reason = state.entries.get(&id)
                .and_then(|entry| entry.cancellation_reason.as_deref())
                .unwrap_or(if state.closing {
                    "The application/session is shutting down."
                } else if state.parent_finished {
                    "The parent turn ended before replying."
                } else {
                    "The parent reply channel closed before a reply was received."
                });
            format!("[Runtime note, not written by the user] Interrupted: {reason} No parent reply was received; this is not a user decision.")
        })
    }

    pub(crate) fn reply(&self, id: u64, message: String) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let entry = state
            .entries
            .get_mut(&id)
            .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
        if entry.cancel.is_cancelled() || entry.status != AgentStatus::WaitingForParent {
            return Err(format!("error: sub-agent {id} is no longer waiting"));
        }
        let sender = entry
            .reply
            .take()
            .ok_or_else(|| format!("error: sub-agent {id} has no pending question"))?;
        entry.pending_question = None;
        entry.status = AgentStatus::Running;
        entry.notify_parent.store(true, Ordering::Release);
        let result = sender
            .send(message)
            .map_err(|_| "error: sub-agent is no longer waiting".into());
        self.notify_state(&state, id);
        result
    }

    pub(crate) fn send(
        &self,
        from: Option<u64>,
        to: Option<u64>,
        message: String,
    ) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state.closing || (to.is_none() && state.parent_finished) {
            return Err("error: message not delivered: recipient is no longer active; the parent must use agent continue for an ended sub-agent.".into());
        }
        for id in [from, to].into_iter().flatten() {
            let entry = state
                .entries
                .get(&id)
                .ok_or_else(|| format!("error: no sub-agent with id {id}"))?;
            if entry.status.is_terminal() || entry.cancel.is_cancelled() {
                return Err(format!(
                    "error: message not delivered: sub-agent {id} is no longer active; the parent must use agent continue id={id} with a follow-up prompt."
                ));
            }
        }
        let source = from.map_or_else(
            || "the parent agent".into(),
            |id| format!("sub-agent #{id} ({})", state.entries[&id].name),
        );
        let history = state
            .message_history
            .entry((from, to))
            .or_insert((0, SystemTime::now()));
        history.0 += 1;
        history.1 = SystemTime::now();
        state.inboxes.entry(to).or_default().push(format!(
            "[Runtime note, not written by the user]\n[Message from {source}, not written by the user]\n{message}"
        ));
        if let Some(id) = to.or(from) {
            if to.is_none() {
                state.entries[&id]
                    .notify_parent
                    .store(true, Ordering::Release);
            }
            self.notify_state(&state, id);
        }
        Ok(())
    }

    pub(crate) fn drain_inbox(&self, id: Option<u64>) -> Vec<String> {
        let mut state = self.state.lock().unwrap();
        let mut messages = state.inboxes.remove(&id).unwrap_or_default();
        if id.is_none() {
            for entry in state.entries.values() {
                if let Some(question) = &entry.pending_question {
                    messages.push(format!(
                        "[Runtime note, not written by the user] Sub-agent #{} ({}) is waiting for a parent reply. Use agent reply id={} with your answer.\n{question}",
                        entry.id, entry.name, entry.id
                    ));
                }
            }
        }
        messages
    }

    /// Release questions when the parent turn exits, including headless completion.
    pub(crate) fn parent_finished(&self) {
        let mut state = self.state.lock().unwrap();
        state.parent_finished = true;
        for entry in state.entries.values_mut() {
            entry.reply = None;
        }
    }

    pub(crate) fn parent_started(&self) {
        self.state.lock().unwrap().parent_finished = false;
    }

    #[cfg(test)]
    fn spawn_run<F>(
        &self,
        prompt: String,
        name: Option<String>,
        run: impl FnOnce(AgentStart) -> F,
    ) -> Result<u64, String>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_run_bound(prompt, name, None, run)
    }

    fn spawn_run_bound<F>(
        &self,
        prompt: String,
        name: Option<String>,
        binding: Option<AgentBinding>,
        run: impl FnOnce(AgentStart) -> F,
    ) -> Result<u64, String>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        // Admission and join registration are atomic with respect to shutdown.
        let mut state = self.state.lock().unwrap();
        let start = Self::reserve_locked(&mut state, prompt, name)?;
        let id = start.id;
        let entry = state.entries.get_mut(&id).unwrap();
        entry.settings = binding.as_ref().map(|binding| binding.settings.clone());
        entry.binding = binding;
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
            .filter(|entry| !entry.status.is_terminal())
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
                settings: None,
                binding: None,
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
                restored: false,
                pending_question: None,
                reply: None,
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
        entry.pending_question = None;
        entry.reply = None;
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
                    "failed: reached the turn/step limit ({limit}); the delegated task may be incomplete. It may have made partial changes. Use agent continue id={id} with a follow-up prompt to resume with full context."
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
        let state = self.state.lock().unwrap();
        state
            .entries
            .get(&id)
            .map(|entry| Self::snapshot_entry(&state, entry))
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
        let state = self.state.lock().unwrap();
        state
            .entries
            .values()
            .map(|entry| Self::snapshot_entry(&state, entry))
            .collect()
    }

    fn snapshot_entry(state: &AgentState, entry: &AgentEntry) -> AgentSnapshot {
        let mut snapshot = entry.snapshot();
        let count = state.inboxes.get(&Some(entry.id)).map_or(0, Vec::len);
        if count > 0 {
            if !snapshot.message_summary.is_empty() {
                snapshot.message_summary.push_str("; ");
            }
            snapshot
                .message_summary
                .push_str(&format!("{count} unread message(s)"));
        }
        let history = state
            .message_history
            .iter()
            .filter(|((sender, recipient), _)| {
                *sender == Some(entry.id) || *recipient == Some(entry.id)
            })
            .map(|((sender, recipient), (count, time))| {
                let label = |id: &Option<u64>| {
                    id.map_or_else(|| "parent".into(), |id| format!("sub-agent #{id}"))
                };
                format!(
                    "{} → {}: {count} message(s), last sent {time:?}",
                    label(sender),
                    label(recipient)
                )
            })
            .collect::<Vec<_>>();
        if !history.is_empty() {
            if !snapshot.message_summary.is_empty() {
                snapshot.message_summary.push_str("; ");
            }
            snapshot.message_summary.push_str(&history.join("; "));
        }
        snapshot
    }

    pub(crate) fn persist_all(&self) -> Vec<PersistedAgent> {
        self.snapshot_all()
            .into_iter()
            .map(|agent| PersistedAgent {
                settings: agent.settings,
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
                    settings: agent.settings.clone(),
                    binding: None,
                    id: agent.id,
                    name: agent.name.clone(),
                    prompt: agent.prompt.clone(),
                    status,
                    started,
                    finished: Some(now),
                    result: if matches!(agent.status.as_str(), "running" | "waiting_for_parent") {
                        Some("cancelled: the previous session process ended; this sub-agent was not resumed. partial work may remain in the project.".to_string())
                    } else {
                        agent.result.clone()
                    },
                    phase: None,
                    conversation: Arc::new(Mutex::new(Conversation::new())),
                    cancel: CancellationToken::new(),
                    cancellation_reason: None,
                    restored: true,
                    pending_question: None,
                    reply: None,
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
        notified.as_mut().enable();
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
            if !entry.status.is_terminal() {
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
        self.cancel_and_join(true).await
    }

    /// Reap a failed ACP turn without closing admission for subsequent prompts.
    /// The caller must prevent new parent tool batches until this barrier returns.
    pub(crate) async fn cancel_and_reap(&self) -> Result<(), String> {
        self.cancel_and_join(false).await
    }

    async fn cancel_and_join(&self, close_admission: bool) -> Result<(), String> {
        let completions = {
            let mut state = self.state.lock().unwrap();
            state.closing |= close_admission;
            for entry in state.entries.values_mut() {
                if !entry.status.is_terminal() {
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
        let tasks: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .entries
            .values()
            .filter_map(|entry| entry.binding.as_ref().map(|binding| binding.tasks.clone()))
            .collect();
        for tasks in tasks {
            if let Err(error) = tasks.shutdown(Duration::from_secs(5)).await {
                failure.get_or_insert(error);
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
        if let Some(entry) = self.state.lock().unwrap().entries.get(&id)
            && entry.pending_question.is_none()
        {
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
    pub(crate) fn default_settings(&self) -> AgentSettings {
        AgentSettings {
            model: self.model_str.clone(),
            thinking: self.thinking_level,
            workspace: self.security.snapshot().workspace_path(),
            tools: None,
            filesystem: crate::security::FilesystemScope::default(),
        }
    }

    fn bind(&self, mut settings: AgentSettings) -> Result<AgentBinding, String> {
        let workspace = if settings.workspace.is_absolute() {
            settings.workspace.clone()
        } else {
            self.security
                .snapshot()
                .workspace_path()
                .join(&settings.workspace)
        };
        let security = crate::security::SecurityManager::child_view(
            self.security.clone(),
            workspace,
            settings.filesystem.clone(),
        )?;
        settings.workspace = security.workspace_path();
        Ok(AgentBinding {
            tasks: crate::tasks::TaskManager::default(),
            settings,
            parent_filter: self.tool_filter.clone(),
            parent_security: self.security.clone(),
            security: Arc::new(crate::security::SecurityHandle::new(Arc::new(security))),
        })
    }
    pub(crate) fn with_overrides(
        &self,
        model: Option<&str>,
        thinking: Option<&str>,
    ) -> Result<Self, String> {
        let mut runtime = self.clone();
        if let Some(model) = model.filter(|model| *model != self.model_str) {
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

    fn build_runner(
        &self,
        file_scope: u64,
        conversation: Arc<Mutex<Conversation>>,
        manager: AgentManager,
        id: u64,
    ) -> TurnRunner {
        use crate::runner::assembly::{AgentSpec, resolve_memory_model};
        use crate::tools::provider::LocalToolProvider;
        if let Ok(settings) = manager.settings(id) {
            conversation.lock().unwrap().add_input_message(input_message(
                format!("[Runtime note, not written by the user]\nThis child's effective working directory is {}. Resolve all relative tool paths against this effective root, not against any process-wide environment directory. Background tasks are private to this child and stopped when its turn ends. Capabilities remain intersected with the parent.", settings.workspace.display()),
                InputRole::Developer,
            ));
        }
        let memory_model = resolve_memory_model(
            &self.provider_manager,
            self.memory_config.enabled,
            self.memory_model.as_deref(),
            &self.model_str,
        );
        let diagnostics_state =
            Arc::new(Mutex::new(crate::diagnostics::DiagnosticsState::default()));
        let security = manager
            .child_security(id)
            .unwrap_or_else(|| self.security.clone());
        let parent_security = manager
            .parent_security(id)
            .unwrap_or_else(|| self.security.clone());
        let local = LocalToolProvider::new_scoped(self.todos.clone(), security.clone(), file_scope)
            .with_diagnostics_state(diagnostics_state.clone())
            .with_tasks(
                manager
                    .child_tasks(id)
                    .unwrap_or_else(|| self.tasks.clone()),
            )
            .with_checkpoint(self.checkpoint.clone())
            .with_memory_enabled(self.memory_config.enabled)
            .with_memory_context(Some(conversation))
            .with_conversation_history(self.conversation_history.clone())
            .with_subagent(manager.clone(), id, parent_security);
        let mut runner = AgentSpec {
            client: self.client.clone(),
            model_name: self.model_name.clone(),
            model_str: self.model_str.clone(),
            local,
            skills: self.skill_registry.clone(),
            mcp: self.mcp_manager.clone(),
            extra_providers: vec![Arc::new(crate::tools::provider::TeamToolProvider::new(
                manager.clone(),
                id,
            ))],
            policy: self.policy.clone(),
            soul: self.soul.clone(),
            coauthor: self.coauthor.clone(),
            vision_enabled: self.vision_enabled,
            thinking_level: self.thinking_level,
            memory_model,
            hooks: crate::runner::hooks::standard_hooks_with_security(diagnostics_state, security),
            stream_retrying: Arc::new(AtomicBool::new(false)),
            max_steps: Some(DEFAULT_MAX_STEPS),
        }
        .build();
        let filter = manager
            .current_tool_filter(id)
            .unwrap_or_else(|| self.tool_filter.clone());
        runner.team_inbox = Some((manager, Some(id)));
        runner.set_tool_filter(filter);
        runner
    }
}

struct SubagentSurface {
    manager: AgentManager,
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
        _position: (usize, usize),
    ) -> ReviewDecision {
        if self.cancel.is_cancelled() {
            return ReviewDecision::Deny {
                output: crate::runner::classify::subagent_review_cancelled_output(call),
            };
        }
        let message = format!(
            "Sub-agent #{} cannot run {}: {reason}. Children cannot request user approval directly. Review the blocker and perform any required privileged operation in the parent; text replies do not authorize execution.",
            self.id, call.name
        );
        let _ = self.manager.send(Some(self.id), None, message.clone());
        ReviewDecision::Deny {
            output: crate::tools::make_tool_output_for_call(
                call,
                Err(format!("Not run: {message}")),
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

    fn mock_turn(item: Option<serde_json::Value>) -> String {
        let mut body = String::new();
        if let Some(item) = item {
            body.push_str(&format!(
                "data: {}\n\n",
                serde_json::json!({
                    "type": "response.output_item.done", "sequence_number": 0,
                    "output_index": 0, "item": item,
                })
            ));
        }
        body.push_str(&format!(
            "data: {}\n\n",
            serde_json::json!({
                "type": "response.completed", "sequence_number": 1,
                "response": {"created_at": 0, "id": "response_mock", "model": "mock",
                    "object": "response", "output": [], "status": "completed"}
            })
        ));
        body
    }

    fn mock_text(text: &str) -> String {
        mock_turn(Some(serde_json::json!({
            "type": "message", "id": "message_mock", "role": "assistant",
            "status": "completed", "content": [{"type": "output_text", "text": text,
                "annotations": [], "logprobs": []}]
        })))
    }

    fn mock_team(arguments: serde_json::Value) -> String {
        mock_turn(Some(serde_json::json!({
            "type": "function_call", "id": "function_mock", "call_id": "call_mock",
            "name": "team", "arguments": arguments.to_string(), "status": "completed"
        })))
    }

    // Closing each response keeps the fixture single-task and makes abort complete cleanup.
    async fn mock_runtime(
        bodies: Vec<String>,
    ) -> (
        AgentRuntime,
        mpsc::UnboundedReceiver<serde_json::Value>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (requests, received) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut index = 0;
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let request = loop {
                    let mut buffer = [0; 4096];
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert_ne!(count, 0, "request ended before its body");
                    bytes.extend_from_slice(&buffer[..count]);
                    let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&bytes[..end]);
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap())
                        })
                        .expect("request content length");
                    if bytes.len() >= end + 4 + length {
                        break serde_json::from_slice(&bytes[end + 4..end + 4 + length]).unwrap();
                    }
                };
                requests.send(request).unwrap();
                let body = &bodies[index.min(bodies.len() - 1)];
                index += 1;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                // Cancellation may close the client while the fixture is replying.
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let mut runtime = memory_runtime(false);
        runtime.client = Client::with_config(
            OpenAIConfig::new()
                .with_api_base(format!("http://{address}"))
                .with_api_key("synthetic-test-key"),
        );
        (runtime, received, server)
    }

    async fn await_status(manager: &AgentManager, id: u64, status: AgentStatus) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = manager.snapshot(id).unwrap();
                if snapshot.status == status {
                    return;
                }
                assert!(
                    !snapshot.status.is_terminal(),
                    "unexpected terminal state: {snapshot:?}"
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("agent reached expected state");
    }

    #[tokio::test]
    async fn real_continuation_preserves_context_after_completed_failed_and_step_limit() {
        for (first, status, count) in [
            (mock_text("original answer"), AgentStatus::Completed, 1),
            (
                format!(
                    "data: {}\n\n",
                    serde_json::json!({
                        "type": "response.failed", "sequence_number": 0,
                        "response": {"created_at": 0, "id": "failed_mock", "model": "mock",
                            "object": "response", "output": [], "status": "failed",
                            "error": {"code": "server_error", "message": "synthetic failure"}}
                    })
                ),
                AgentStatus::Failed,
                1,
            ),
            (
                mock_team(serde_json::json!({"action": "list"})),
                AgentStatus::Failed,
                DEFAULT_MAX_STEPS,
            ),
        ] {
            let mut bodies = vec![first; count];
            bodies.push(mock_text("continued answer"));
            let (runtime, mut requests, server) = mock_runtime(bodies).await;
            let manager = AgentManager::default();
            let (events, _received) = mpsc::unbounded_channel();
            let id = manager
                .spawn(
                    "original context marker".into(),
                    None,
                    runtime.clone(),
                    events.clone(),
                )
                .unwrap();
            await_status(&manager, id, status).await;
            for _ in 0..count {
                requests.try_recv().unwrap();
            }
            if count == DEFAULT_MAX_STEPS {
                assert!(
                    manager
                        .snapshot(id)
                        .unwrap()
                        .result
                        .unwrap()
                        .contains("step")
                );
            }
            manager
                .continue_agent(id, "follow-up marker".into(), runtime, events)
                .unwrap();
            await_status(&manager, id, AgentStatus::Completed).await;
            let request = requests.try_recv().unwrap().to_string();
            assert!(request.contains("original context marker"));
            assert!(request.contains("follow-up marker"));
            if status == AgentStatus::Completed {
                assert!(request.contains("original answer"));
            }
            assert!(
                manager
                    .snapshot(id)
                    .unwrap()
                    .result
                    .unwrap()
                    .contains("continued answer")
            );
            manager.shutdown().await.unwrap();
            server.abort();
        }
    }

    #[tokio::test]
    async fn real_waiting_send_reply_and_cancelled_continuation() {
        for cancel in [false, true] {
            let (runtime, mut requests, server) = mock_runtime(vec![
                mock_team(
                    serde_json::json!({"action": "ask_parent", "message": "question marker"}),
                ),
                mock_text("continued answer"),
            ])
            .await;
            let manager = AgentManager::default();
            let (events, _received) = mpsc::unbounded_channel();
            let id = manager
                .spawn(
                    "original context marker".into(),
                    None,
                    runtime.clone(),
                    events.clone(),
                )
                .unwrap();
            await_status(&manager, id, AgentStatus::WaitingForParent).await;
            requests.try_recv().unwrap();
            manager
                .send(None, Some(id), "queued message marker".into())
                .unwrap();
            assert_eq!(
                manager.snapshot(id).unwrap().status,
                AgentStatus::WaitingForParent
            );
            assert!(
                requests.try_recv().is_err(),
                "send must not answer ask_parent"
            );
            if cancel {
                manager.cancel(id).unwrap();
                await_status(&manager, id, AgentStatus::Cancelled).await;
                assert!(manager.snapshot(id).unwrap().pending_question.is_none());
                assert!(manager.drain_inbox(None).is_empty());
                manager
                    .continue_agent(id, "follow-up marker".into(), runtime, events)
                    .unwrap();
            } else {
                manager.reply(id, "parent reply marker".into()).unwrap();
            }
            await_status(&manager, id, AgentStatus::Completed).await;
            let request = requests.try_recv().unwrap().to_string();
            assert!(request.contains("original context marker"));
            assert!(request.contains("queued message marker"));
            assert!(request.contains(if cancel {
                "follow-up marker"
            } else {
                "parent reply marker"
            }));
            manager.shutdown().await.unwrap();
            server.abort();
        }
    }

    #[tokio::test]
    async fn dropping_question_future_clears_waiting_state_and_reminder() {
        let manager = AgentManager::default();
        let start = manager.reserve("original".into(), None).unwrap();
        let mut question = Box::pin(manager.ask_parent(start.id, "question".into()));
        assert!(futures::poll!(&mut question).is_pending());
        drop(question);
        let snapshot = manager.snapshot(start.id).unwrap();
        assert_eq!(snapshot.status, AgentStatus::Running);
        assert!(snapshot.pending_question.is_none());
        assert!(manager.drain_inbox(None).is_empty());
        assert!(manager.reply(start.id, "too late".into()).is_err());
    }

    #[test]
    fn continuation_resets_each_terminal_state_without_losing_context() {
        for result in [
            Ok(crate::runner::TurnResult {
                steps: 1,
                tool_calls: 0,
                final_text: "done".into(),
                usage: (0, 0, 0),
            }),
            Err(crate::runner::RunnerError::EmptyResponse),
            Err(crate::runner::RunnerError::Cancelled),
        ] {
            let manager = AgentManager::default();
            let start = manager
                .reserve("original".into(), Some("worker".into()))
                .unwrap();
            seed_conversation(&start.conversation, "original context".into());
            start.cancel.cancel();
            manager.finish(start.id, result);
            manager.consume_notification(start.id);
            let continued = AgentManager::continue_locked(
                &mut manager.state.lock().unwrap(),
                start.id,
                "follow-up context".into(),
            )
            .unwrap();
            assert!(Arc::ptr_eq(&start.conversation, &continued.conversation));
            assert_ne!(start.file_scope, continued.file_scope);
            assert!(!continued.cancel.is_cancelled());
            assert!(start.cancel.is_cancelled());
            let snapshot = manager.snapshot(start.id).unwrap();
            assert_eq!(snapshot.status, AgentStatus::Running);
            assert_eq!(snapshot.name, "worker");
            assert!(snapshot.result.is_none());
            assert!(snapshot.phase.is_none());
            assert!(snapshot.pending_question.is_none());
            assert!(manager.should_notify_parent(start.id));
            let conversation = continued.conversation.lock().unwrap();
            let serialized = format!("{:?}", conversation.items().collect::<Vec<_>>());
            assert!(serialized.contains("original context"));
            assert!(serialized.contains("follow-up context"));
        }
    }

    #[tokio::test]
    async fn wait_wakes_for_question_and_waiting_agents_retain_capacity() {
        let manager = AgentManager::default();
        let start = manager.reserve("first".into(), None).unwrap();
        let wait = manager.wait(start.id, Duration::from_secs(30));
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        let question = manager.ask_parent(start.id, "question".into());
        tokio::pin!(question);
        assert!(futures::poll!(&mut question).is_pending());
        assert_eq!(wait.await.unwrap().status, AgentStatus::WaitingForParent);
        for _ in 1..MAX_CONCURRENT_AGENTS {
            manager.reserve("other".into(), None).unwrap();
        }
        assert!(manager.reserve("excess".into(), None).is_err());
        manager.cancel(start.id).unwrap();
        assert!(manager.reply(start.id, "too late".into()).is_err());
        assert!(
            manager
                .send(None, Some(start.id), "too late".into())
                .is_err()
        );
        assert!(
            manager
                .send(Some(start.id), None, "too late".into())
                .is_err()
        );
        assert!(
            question
                .await
                .unwrap_err()
                .contains("No parent reply was received")
        );
    }

    #[tokio::test]
    async fn snapshots_keep_question_and_unread_summaries_consistent() {
        let manager = AgentManager::default();
        let start = manager.reserve("task".into(), None).unwrap();
        let question = manager.ask_parent(start.id, "secret question".into());
        tokio::pin!(question);
        assert!(futures::poll!(&mut question).is_pending());
        manager
            .send(None, Some(start.id), "secret message".into())
            .unwrap();
        let snapshot = manager.snapshot(start.id).unwrap();
        assert!(snapshot.message_summary.contains("Awaiting parent reply"));
        assert!(snapshot.message_summary.contains("1 unread message(s)"));
        assert!(snapshot.message_summary.contains("parent → sub-agent #1"));
        assert!(!snapshot.message_summary.contains("secret"));
        assert_eq!(
            snapshot.message_summary,
            manager.snapshot_all()[0].message_summary
        );
        manager.drain_inbox(Some(start.id));
        assert!(
            !manager
                .snapshot(start.id)
                .unwrap()
                .message_summary
                .contains("unread")
        );
        manager.reply(start.id, "answer".into()).unwrap();
        assert_eq!(question.await.unwrap(), "answer");
        assert!(
            !manager
                .snapshot(start.id)
                .unwrap()
                .message_summary
                .contains("Awaiting")
        );
    }

    #[tokio::test]
    async fn shutdown_joins_a_worker_waiting_for_parent() {
        let manager = AgentManager::default();
        let worker = manager.clone();
        let (ready, ready_receiver) = oneshot::channel();
        let (finished, finished_receiver) = oneshot::channel();
        let id = manager
            .spawn_run("task".into(), None, move |start| async move {
                let question = worker.ask_parent(start.id, "question".into());
                tokio::pin!(question);
                assert!(futures::poll!(&mut question).is_pending());
                ready.send(()).unwrap();
                let error = question.await.unwrap_err();
                assert!(error.contains("application/session shutdown"));
                worker.finish(start.id, Err(crate::runner::RunnerError::Cancelled));
                finished.send(()).unwrap();
            })
            .unwrap();
        ready_receiver.await.unwrap();
        manager.shutdown().await.unwrap();
        finished_receiver.await.unwrap();
        assert_eq!(manager.snapshot(id).unwrap().status, AgentStatus::Cancelled);
        assert!(manager.snapshot(id).unwrap().pending_question.is_none());
        assert!(manager.drain_inbox(None).is_empty());
        assert!(manager.reserve("late".into(), None).is_err());
        manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn parent_restart_allows_new_questions_after_releasing_previous_one() {
        let manager = AgentManager::default();
        let start = manager.reserve("task".into(), None).unwrap();
        let question = manager.ask_parent(start.id, "first".into());
        tokio::pin!(question);
        assert!(futures::poll!(&mut question).is_pending());
        manager.parent_finished();
        assert!(question.await.unwrap_err().contains("parent turn ended"));
        assert!(
            manager
                .ask_parent(start.id, "blocked".into())
                .await
                .is_err()
        );
        manager.parent_started();
        let question = manager.ask_parent(start.id, "second".into());
        tokio::pin!(question);
        assert!(futures::poll!(&mut question).is_pending());
        manager.reply(start.id, "answer".into()).unwrap();
        assert_eq!(question.await.unwrap(), "answer");
    }

    #[test]
    fn continuation_guidance_and_validation_order() {
        let manager = AgentManager::default();
        let first = manager.reserve("task".into(), None).unwrap();
        for _ in 1..MAX_CONCURRENT_AGENTS {
            manager.reserve("other".into(), None).unwrap();
        }
        let error = AgentManager::continue_locked(
            &mut manager.state.lock().unwrap(),
            first.id,
            "next".into(),
        )
        .err()
        .unwrap();
        assert!(error.contains("use agent send"));
        manager.finish(
            first.id,
            Err(crate::runner::RunnerError::StepLimit { limit: 1 }),
        );
        assert!(
            manager
                .snapshot(first.id)
                .unwrap()
                .result
                .unwrap()
                .ends_with(&format!(
                    "Use agent continue id={} with a follow-up prompt to resume with full context.",
                    first.id
                ))
        );
        let error = manager
            .send(None, Some(first.id), "late".into())
            .unwrap_err();
        assert!(error.contains("not delivered"));
        assert!(error.contains("the parent must use agent continue"));
        assert!(manager.drain_inbox(Some(first.id)).is_empty());
        let restored = AgentManager::default();
        restored.restore(&manager.persist_all());
        let error = AgentManager::continue_locked(
            &mut restored.state.lock().unwrap(),
            first.id,
            "next".into(),
        )
        .err()
        .unwrap();
        assert!(error.contains("session context was not saved"));
        assert!(error.contains("spawn with the prior result"));
    }

    #[test]
    fn messages_preserve_authorship_and_body_free_delivery_history() {
        let manager = AgentManager::default();
        manager.reserve("one".into(), None).unwrap();
        manager.reserve("two".into(), None).unwrap();
        let reviewer = manager
            .reserve("review".into(), Some("reviewer".into()))
            .unwrap();
        manager
            .send(Some(reviewer.id), None, "private body".into())
            .unwrap();
        manager
            .send(Some(reviewer.id), None, "private body two".into())
            .unwrap();
        let messages = manager.drain_inbox(None);
        assert!(messages[0].starts_with("[Runtime note, not written by the user]"));
        assert!(
            messages[0].contains("[Message from sub-agent #3 (reviewer), not written by the user]")
        );
        manager
            .send(None, Some(reviewer.id), "parent body".into())
            .unwrap();
        let messages = manager.drain_inbox(Some(reviewer.id));
        assert!(messages[0].contains("[Message from the parent agent, not written by the user]"));
        let snapshot = manager
            .snapshot_all()
            .into_iter()
            .find(|entry| entry.id == reviewer.id)
            .unwrap();
        assert!(
            snapshot
                .message_summary
                .contains("sub-agent #3 → parent: 2 message(s), last sent")
        );
        assert!(
            snapshot
                .message_summary
                .contains("parent → sub-agent #3: 1 message(s), last sent")
        );
        assert!(!snapshot.message_summary.contains("body"));
        assert!(!snapshot.message_summary.contains("unread"));
    }

    #[tokio::test]
    async fn parent_boundaries_repeat_questions_until_reply_without_losing_idle_reminder() {
        let manager = AgentManager::default();
        let start = manager.reserve("task".into(), None).unwrap();
        let question = manager.ask_parent(start.id, "which file?".into());
        tokio::pin!(question);
        assert!(futures::poll!(&mut question).is_pending());
        for _ in 0..2 {
            let messages = manager.drain_inbox(None);
            assert_eq!(messages.len(), 1);
            assert!(messages[0].starts_with("[Runtime note, not written by the user]"));
            assert!(messages[0].contains(&format!("agent reply id={}", start.id)));
            assert!(messages[0].contains("which file?"));
            manager.consume_notification(start.id);
            assert!(manager.should_notify_parent(start.id));
        }
        manager.reply(start.id, "main.rs".into()).unwrap();
        assert_eq!(question.await.unwrap(), "main.rs");
        assert!(manager.drain_inbox(None).is_empty());
    }

    #[tokio::test]
    async fn interrupted_questions_explain_runtime_authorship_and_reason() {
        for (operation, reason) in [
            (0, "parent model through agent.cancel"),
            (1, "user/application"),
            (2, "application/session shutdown"),
            (3, "parent turn ended"),
        ] {
            let manager = AgentManager::default();
            let start = manager.reserve("task".into(), None).unwrap();
            let question = manager.ask_parent(start.id, "question".into());
            tokio::pin!(question);
            assert!(futures::poll!(&mut question).is_pending());
            match operation {
                0 => manager.cancel(start.id).unwrap(),
                1 => manager.cancel_all(),
                2 => manager.shutdown().await.unwrap(),
                _ => manager.parent_finished(),
            }
            let error = question.await.unwrap_err();
            assert!(error.starts_with("[Runtime note, not written by the user] Interrupted:"));
            assert!(error.contains(reason), "{error}");
            assert!(error.contains("No parent reply was received"));
        }
    }

    #[tokio::test]
    async fn questions_and_parent_messages_emit_state_events() {
        let manager = AgentManager::default();
        let start = manager.reserve("task".into(), None).unwrap();
        let (events, mut receiver) = mpsc::unbounded_channel();
        manager.state.lock().unwrap().events = Some(events);
        let question = manager.ask_parent(start.id, "question".into());
        tokio::pin!(question);
        assert!(futures::poll!(&mut question).is_pending());
        assert!(
            matches!(receiver.try_recv().unwrap(), Event::App(AppEvent::AgentStateChanged { generation, id }) if generation == manager.generation() && id == start.id)
        );
        manager.reply(start.id, "answer".into()).unwrap();
        assert_eq!(question.await.unwrap(), "answer");
        manager.send(Some(start.id), None, "update".into()).unwrap();
        assert!(
            matches!(receiver.try_recv().unwrap(), Event::App(AppEvent::AgentStateChanged { id, .. }) if id == start.id)
        );
        assert!(manager.should_notify_parent(start.id));
    }

    #[tokio::test]
    async fn question_reply_and_reminder() {
        let manager = AgentManager::default();
        let start = manager.reserve("task".into(), None).unwrap();
        let question = manager.ask_parent(start.id, "which file?".into());
        tokio::pin!(question);
        assert!(futures::poll!(&mut question).is_pending());
        assert_eq!(
            manager.snapshot(start.id).unwrap().status,
            AgentStatus::WaitingForParent
        );
        assert!(!AgentStatus::WaitingForParent.is_terminal());
        manager.consume_notification(start.id);
        assert!(manager.should_notify_parent(start.id));
        assert_eq!(
            manager
                .wait(start.id, Duration::ZERO)
                .await
                .unwrap()
                .pending_question
                .as_deref(),
            Some("which file?")
        );
        manager.reply(start.id, "main.rs".into()).unwrap();
        assert_eq!(question.await.unwrap(), "main.rs");
        assert!(manager.reply(start.id, "again".into()).is_err());
        assert_eq!(
            manager.snapshot(start.id).unwrap().status,
            AgentStatus::Running
        );
    }

    #[tokio::test]
    async fn questions_release_on_cancel_shutdown_and_parent_exit() {
        for operation in 0..4 {
            let manager = AgentManager::default();
            let start = manager.reserve("task".into(), None).unwrap();
            let question = manager.ask_parent(start.id, "question".into());
            tokio::pin!(question);
            assert!(futures::poll!(&mut question).is_pending());
            match operation {
                0 => manager.cancel(start.id).unwrap(),
                1 => manager.cancel_all(),
                2 => manager.shutdown().await.unwrap(),
                _ => manager.parent_finished(),
            }
            assert!(question.await.is_err());
            assert!(
                manager
                    .snapshot(start.id)
                    .unwrap()
                    .pending_question
                    .is_none()
            );
        }
    }

    #[test]
    fn messages_are_fifo_and_consumed_once() {
        let manager = AgentManager::default();
        let first = manager.reserve("one".into(), None).unwrap();
        let second = manager.reserve("two".into(), None).unwrap();
        manager.send(None, Some(first.id), "first".into()).unwrap();
        manager
            .send(Some(second.id), Some(first.id), "second".into())
            .unwrap();
        manager.send(Some(first.id), None, "parent".into()).unwrap();
        let messages = manager.drain_inbox(Some(first.id));
        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains("parent agent"));
        assert!(messages[0].ends_with("first"));
        assert!(messages[1].ends_with("second"));
        assert!(manager.drain_inbox(Some(first.id)).is_empty());
        assert_eq!(manager.drain_inbox(None).len(), 1);
        assert!(manager.send(None, Some(999), "invalid".into()).is_err());
        manager.parent_finished();
        assert!(manager.send(Some(first.id), None, "late".into()).is_err());
    }

    #[test]
    fn continuation_preserves_conversation_and_rejects_active_restored_and_closed() {
        let manager = AgentManager::default();
        let start = manager.reserve("task".into(), None).unwrap();
        seed_conversation(&start.conversation, "original".into());
        assert!(
            AgentManager::continue_locked(
                &mut manager.state.lock().unwrap(),
                start.id,
                "next".into()
            )
            .is_err()
        );
        manager.finish(
            start.id,
            Err(crate::runner::RunnerError::StepLimit { limit: 1 }),
        );
        let continued = AgentManager::continue_locked(
            &mut manager.state.lock().unwrap(),
            start.id,
            "next".into(),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&start.conversation, &continued.conversation));
        assert_ne!(start.file_scope, continued.file_scope);
        assert!(!continued.cancel.is_cancelled());
        let conversation = continued.conversation.lock().unwrap();
        let serialized = format!("{:?}", conversation.items().collect::<Vec<_>>());
        assert!(serialized.contains("Parent agent follow-up"));
        assert!(serialized.contains("Developer"));
        drop(conversation);
        manager.state.lock().unwrap().closing = true;
        assert!(
            AgentManager::continue_locked(
                &mut manager.state.lock().unwrap(),
                start.id,
                "closed".into()
            )
            .is_err()
        );
        let restored = AgentManager::default();
        restored.restore(&manager.persist_all());
        assert!(
            AgentManager::continue_locked(
                &mut restored.state.lock().unwrap(),
                start.id,
                "next".into()
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn spawn_wait_result_lifecycle_characterization() {
        let manager = AgentManager::default();
        let worker = manager.clone();
        let id = manager
            .spawn_run("task".into(), None, move |start| async move {
                worker.finish(
                    start.id,
                    Err(crate::runner::RunnerError::StepLimit { limit: 2 }),
                );
            })
            .unwrap();
        let snapshot = manager.wait(id, Duration::from_secs(5)).await.unwrap();
        assert_eq!(snapshot.status, AgentStatus::Failed);
        assert!(snapshot.result.unwrap().contains("limit (2)"));
        assert!(!manager.should_notify_parent(id));
        manager.shutdown().await.unwrap();
    }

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
            manager: AgentManager::default(),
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
        cancel.cancel();
        let review = surface.review(&call, "classifier review reason", (1, 1));
        assert!(
            receiver.try_recv().is_err(),
            "children never prompt the user"
        );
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

    #[tokio::test]
    async fn models_query_is_available_without_admitting_or_mutating_agents() {
        let manager = AgentManager::default();
        let runtime = memory_runtime(false);
        manager.shutdown().await.unwrap();
        let models = crate::tools::agent::run(r#"{"action":"models"}"#, &manager, &runtime)
            .await
            .unwrap();
        assert!(models.contains("Current: openai/memory-model"));
        assert!(models.contains("Default:"));
        assert!(models.contains("action=continue"));
        assert!(manager.snapshot_all().is_empty());
        assert!(manager.state.lock().unwrap().closing);
        assert_eq!(runtime.model_str, "openai/memory-model");
    }

    struct DefaultChildWorkspace(std::path::PathBuf);

    /// `cmd` has no `pwd`; Git's `pwd` prints MSYS paths such as `/c/Users`.
    const PRINT_CWD: &str = if cfg!(windows) { "cd" } else { "pwd -P" };

    /// How a shell prints a canonical path: without Windows' `\\?\` prefix.
    fn printed_path(path: &std::path::Path) -> String {
        let text = path.to_string_lossy();
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
    }

    impl DefaultChildWorkspace {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("programmer-default-child-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn runtime(&self, sandbox: bool) -> AgentRuntime {
            let mut runtime = memory_runtime(false);
            let mut configuration = crate::security::SecurityConfig::default();
            configuration.sandbox.enabled = sandbox;
            let security =
                crate::security::SecurityManager::new(configuration, self.0.clone()).unwrap();
            runtime.security = Arc::new(crate::security::SecurityHandle::new(Arc::new(security)));
            runtime
        }
    }

    impl Drop for DefaultChildWorkspace {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    async fn default_child_call(
        runner: &TurnRunner,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<String, String> {
        use crate::tools::provider::ToolCtx;
        let questions = crate::tools::ask_user::QuestionHandler::default();
        let cancel = CancellationToken::new();
        let context = ToolCtx {
            questions: &questions,
            cancel: &cancel,
            operation_id: crate::cancel::OperationId::UNTAGGED,
        };
        let call = FunctionToolCall {
            arguments: arguments.to_string(),
            call_id: format!("default-child-{name}"),
            namespace: None,
            name: name.into(),
            id: None,
            status: None,
        };
        match runner.tools.call(&call, &context).await? {
            async_openai::types::responses::FunctionCallOutput::Text(text) => Ok(text),
            _ => panic!("expected text output"),
        }
    }

    #[tokio::test]
    async fn two_workspace_children_keep_relative_tools_and_tasks_isolated() {
        let original = std::env::current_dir().unwrap();
        let first = DefaultChildWorkspace::new();
        let second = DefaultChildWorkspace::new();
        let first_runtime = first.runtime(false);
        let second_runtime = second.runtime(false);
        let first_child = first_runtime.with_overrides(None, None).unwrap();
        let second_child = second_runtime.with_overrides(None, None).unwrap();
        let first_runner = first_child.build_runner(
            405,
            Arc::new(Mutex::new(Conversation::new_in(first.0.clone()))),
            AgentManager::default(),
            1,
        );
        let second_runner = second_child.build_runner(
            406,
            Arc::new(Mutex::new(Conversation::new_in(second.0.clone()))),
            AgentManager::default(),
            1,
        );
        let (first_result, second_result) = tokio::join!(
            default_child_call(
                &first_runner,
                "write_file",
                serde_json::json!({"path":"same.txt", "content":"first"})
            ),
            default_child_call(
                &second_runner,
                "write_file",
                serde_json::json!({"path":"same.txt", "content":"second"})
            ),
        );
        first_result.unwrap();
        second_result.unwrap();
        for (runner, runtime, workspace, expected) in [
            (&first_runner, &first_runtime, &first.0, "first"),
            (&second_runner, &second_runtime, &second.0, "second"),
        ] {
            assert_eq!(
                std::fs::read_to_string(workspace.join("same.txt")).unwrap(),
                expected
            );
            assert_eq!(
                default_child_call(runner, "read_file", serde_json::json!({"path":"same.txt"}))
                    .await
                    .unwrap(),
                expected
            );
            default_child_call(
                runner,
                "task",
                serde_json::json!({"action":"create", "command":PRINT_CWD}),
            )
            .await
            .unwrap();
            let id = runtime.tasks.snapshot_all()[0].id;
            runtime.tasks.wait_until_finished(id).await.unwrap();
            let output = default_child_call(
                runner,
                "task",
                serde_json::json!({"action":"output", "id":id}),
            )
            .await
            .unwrap();
            assert!(output.contains(&printed_path(workspace)), "{output}");
            runtime
                .tasks
                .shutdown(std::time::Duration::from_secs(5))
                .await
                .unwrap();
        }
        assert_eq!(std::env::current_dir().unwrap(), original);
    }

    #[tokio::test]
    async fn default_child_preserves_workspace_files_and_isolates_read_scope() {
        let workspace = DefaultChildWorkspace::new();
        let runtime = workspace.runtime(false);
        let child = runtime.with_overrides(None, None).unwrap();
        assert!(Arc::ptr_eq(&runtime.security, &child.security));
        let runner = child.build_runner(
            401,
            Arc::new(Mutex::new(Conversation::new())),
            AgentManager::default(),
            1,
        );
        let path = workspace.0.join("existing.txt");
        std::fs::write(&path, "original").unwrap();
        runtime.security.snapshot().record_read(&path, b"original");
        let write = serde_json::json!({"path": "existing.txt", "content": "changed"});
        let error = default_child_call(&runner, "write_file", write.clone())
            .await
            .unwrap_err();
        assert!(error.contains("has not been read"), "{error}");
        assert_eq!(
            default_child_call(
                &runner,
                "read_file",
                serde_json::json!({"path": "./existing.txt"})
            )
            .await
            .unwrap(),
            "original"
        );
        default_child_call(&runner, "write_file", write)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed");
        default_child_call(
            &runner,
            "write_file",
            serde_json::json!({"path": "nested/new.txt", "content": "new"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.0.join("nested/new.txt")).unwrap(),
            "new"
        );
        assert_eq!(
            default_child_call(&runner, "read_file", serde_json::json!({"path": path}))
                .await
                .unwrap(),
            "changed"
        );
    }

    #[tokio::test]
    async fn default_child_grep_and_unsandboxed_task_preserve_current_workspace() {
        // The ordinary runtime workspace equals process cwd. Do not encode the
        // legacy mismatch when a security workspace is injected elsewhere.
        let runtime = memory_runtime(false);
        let runner = runtime.with_overrides(None, None).unwrap().build_runner(
            402,
            Arc::new(Mutex::new(Conversation::new())),
            AgentManager::default(),
            1,
        );
        let current = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(runtime.security.snapshot().workspace_path(), current);
        let default = default_child_call(
            &runner,
            "grep",
            serde_json::json!({"pattern": "^name", "include": "Cargo.toml"}),
        )
        .await
        .unwrap();
        let explicit = default_child_call(
            &runner,
            "grep",
            serde_json::json!({"pattern": "^name", "include": "Cargo.toml", "path": current}),
        )
        .await
        .unwrap();
        assert_eq!(default, explicit);
        default_child_call(
            &runner,
            "task",
            serde_json::json!({"action": "create", "command": PRINT_CWD}),
        )
        .await
        .unwrap();
        let id = runtime.tasks.snapshot_all()[0].id;
        runtime.tasks.wait_until_finished(id).await.unwrap();
        let output = default_child_call(
            &runner,
            "task",
            serde_json::json!({"action": "output", "id": id}),
        )
        .await
        .unwrap();
        assert!(output.contains(&printed_path(&current)), "{output}");
        runtime
            .tasks
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
    }

    #[test]
    fn default_child_inherits_tools_filter_and_sandbox_command_configuration() {
        let workspace = DefaultChildWorkspace::new();
        let mut runtime = workspace.runtime(true);
        let child = runtime.with_overrides(None, None).unwrap();
        let runner = child.build_runner(
            403,
            Arc::new(Mutex::new(Conversation::new())),
            AgentManager::default(),
            1,
        );
        let names: Vec<_> = runner
            .available_tools()
            .into_iter()
            .filter_map(|tool| match tool {
                async_openai::types::responses::Tool::Function(function) => Some(function.name),
                _ => None,
            })
            .collect();
        for name in [
            "read_file",
            "write_file",
            "edit_file",
            "grep",
            "task",
            "command",
            "team",
        ] {
            assert!(
                names.iter().any(|candidate| candidate == name),
                "missing {name}"
            );
        }
        for name in ["agent", "peer_session", "memory"] {
            assert!(
                !names.iter().any(|candidate| candidate == name),
                "unexpected {name}"
            );
        }
        let security = child.security.snapshot();
        let invocation = security
            .sandbox_invocation("echo child", None)
            .unwrap()
            .unwrap();
        assert_eq!(invocation.cwd, workspace.0);
        let (shell, flag) = crate::tools::shell();
        assert_eq!(
            invocation.args,
            ["--sandbox-worker", "--", shell, flag, "echo child"]
        );
        let mut command = tokio::process::Command::new(&invocation.program);
        crate::security::sandbox::configure_tokio_command(&mut command, invocation);
        assert_eq!(
            command.as_std().get_current_dir(),
            Some(workspace.0.as_path())
        );
        assert!(
            command.as_std().get_envs().any(|(name, value)| name
                == crate::security::sandbox::POLICY_ENV
                && value.is_some())
        );
        runtime.tool_filter = crate::runner::ToolFilter {
            allowed: vec!["read_*".into(), "team".into()],
            disallowed: vec!["read_image".into()],
        };
        let filtered = runtime.with_overrides(None, None).unwrap().build_runner(
            404,
            Arc::new(Mutex::new(Conversation::new())),
            AgentManager::default(),
            1,
        );
        assert_eq!(filtered.tool_filter, runtime.tool_filter);
        let names: Vec<_> = filtered
            .available_tools()
            .into_iter()
            .filter_map(|tool| match tool {
                async_openai::types::responses::Tool::Function(function) => Some(function.name),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["read_file", "team"]);
    }

    #[test]
    fn child_inherits_filter_and_disabled_memory_and_mcp() {
        let mut runtime = memory_runtime(false);
        runtime.tool_filter = crate::runner::ToolFilter {
            allowed: vec!["read_*".into(), "memory".into(), "mcp__*".into()],
            disallowed: vec!["read_image".into()],
        };
        let overridden = runtime.with_overrides(Some("openai/child"), None).unwrap();
        let runner = overridden.build_runner(
            0,
            Arc::new(Mutex::new(Conversation::new())),
            AgentManager::default(),
            1,
        );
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
    async fn turn_error_reaping_waits_for_cleanup_without_closing_admission() {
        let manager = AgentManager::default();
        let child_manager = manager.clone();
        let (cancelled, cancellation_seen) = tokio::sync::oneshot::channel();
        let (release, cleanup_allowed) = tokio::sync::oneshot::channel();
        let id = manager
            .spawn_run("failed-turn-child".into(), None, move |start| async move {
                start.cancel.wait().await;
                cancelled.send(()).unwrap();
                cleanup_allowed.await.unwrap();
                child_manager.finish(start.id, Err(crate::runner::RunnerError::Cancelled));
            })
            .unwrap();
        let mut cleanup = Box::pin(manager.cancel_and_reap());
        assert!(futures::poll!(&mut cleanup).is_pending());
        cancellation_seen.await.unwrap();
        release.send(()).unwrap();
        cleanup.await.unwrap();
        assert_eq!(manager.snapshot(id).unwrap().status, AgentStatus::Cancelled);
        manager
            .spawn_run("next-turn-child".into(), None, |_| async {})
            .unwrap();
        manager.shutdown().await.unwrap();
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
        let runner = memory_runtime(true).build_runner(
            0,
            Arc::new(Mutex::new(Conversation::new())),
            AgentManager::default(),
            1,
        );
        assert!(
            runner.memory_model.is_some(),
            "a sub-agent runner should associate memories"
        );

        // Disabling the store disables recall, not just the tool.
        let disabled = memory_runtime(false).build_runner(
            0,
            Arc::new(Mutex::new(Conversation::new())),
            AgentManager::default(),
            1,
        );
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
                .build_runner(
                    0,
                    Arc::new(Mutex::new(Conversation::new())),
                    AgentManager::default(),
                    1
                )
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
            manager: AgentManager::default(),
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

    fn configured_entry(runtime: &AgentRuntime, settings: AgentSettings) -> (AgentManager, u64) {
        let manager = AgentManager::default();
        let start = manager.reserve("configured task".into(), None).unwrap();
        let binding = runtime.bind(settings).unwrap();
        {
            let mut state = manager.state.lock().unwrap();
            let entry = state.entries.get_mut(&start.id).unwrap();
            entry.settings = Some(binding.settings.clone());
            entry.binding = Some(binding);
        }
        (manager, start.id)
    }

    #[tokio::test]
    async fn real_continue_switches_tool_workspace_without_changing_system_until_compaction() {
        use async_openai::types::responses::{InputItem, InputParam, Item};
        let system = |conversation: &Conversation| {
            let InputParam::Items(items) = conversation.to_input_param("model", None, None, None)
            else {
                panic!("items")
            };
            let InputItem::Item(Item::Message(ApiMessageItem::Input(message))) = &items[0] else {
                panic!("system")
            };
            let InputContent::InputText(text) = &message.content[0] else {
                panic!("text")
            };
            text.text.clone()
        };
        let workspace = DefaultChildWorkspace::new();
        let next = workspace.0.join("next");
        std::fs::create_dir(&next).unwrap();
        std::fs::write(workspace.0.join("value.txt"), "old").unwrap();
        std::fs::write(next.join("value.txt"), "new").unwrap();
        let runtime = workspace.runtime(false);
        let (manager, id) = configured_entry(&runtime, runtime.default_settings());
        let conversation = manager.conversation(id).unwrap();
        conversation
            .lock()
            .unwrap()
            .initialize_workspace(workspace.0.clone());
        let before = system(&conversation.lock().unwrap());
        manager.finish(
            id,
            Ok(crate::runner::TurnResult {
                steps: 0,
                tool_calls: 0,
                final_text: "done".into(),
                usage: (0, 0, 0),
            }),
        );
        crate::tools::agent::run(&serde_json::json!({"action":"continue", "id":id, "prompt":"continued unique task", "workspace": next, "tools":["read_file", "command", "task"]}).to_string(), &manager, &runtime).await.unwrap();
        assert_eq!(system(&conversation.lock().unwrap()), before);
        let runner = runtime.build_runner(999, conversation.clone(), manager.clone(), id);
        assert_eq!(
            default_child_call(
                &runner,
                "read_file",
                serde_json::json!({"path":"value.txt"})
            )
            .await
            .unwrap(),
            "new"
        );
        manager.wait(id, Duration::from_secs(5)).await.unwrap();
        default_child_call(
            &runner,
            "task",
            serde_json::json!({"action":"create", "command":PRINT_CWD}),
        )
        .await
        .unwrap();
        let tasks = manager.child_tasks(id).unwrap();
        let task_id = tasks.snapshot_all()[0].id;
        tasks.wait_until_finished(task_id).await.unwrap();
        let task_output = default_child_call(
            &runner,
            "task",
            serde_json::json!({"action":"output", "id":task_id}),
        )
        .await
        .unwrap();
        assert!(task_output.contains(&printed_path(&next)), "{task_output}");
        let output =
            default_child_call(&runner, "command", serde_json::json!({"command":PRINT_CWD}))
                .await
                .unwrap();
        assert!(output.contains(&printed_path(&next)), "{output}");
        {
            let mut conversation = conversation.lock().unwrap();
            assert_eq!(system(&conversation), before);
            let items = format!("{:?}", conversation.items().collect::<Vec<_>>());
            assert!(
                items.find("is outdated until").unwrap()
                    < items.find("continued unique task").unwrap()
            );
            // `items` is Debug-formatted, which escapes Windows backslashes.
            let expected = format!(
                "{:?}",
                format!("effective workspace is now {}", next.display())
            );
            assert!(items.contains(expected.trim_matches('"')));
            assert!(items.contains("All relative tool paths resolve against this new workspace"));
            conversation.apply_compaction("summary".into());
            assert_eq!(
                system(&conversation),
                before.replace(
                    &workspace.0.to_string_lossy().to_string(),
                    &next.to_string_lossy()
                )
            );
        }
        manager.shutdown().await.unwrap();
    }

    #[test]
    fn narrowed_scope_requires_explicit_mcp_tools() {
        let runtime = memory_runtime(false);
        let mut settings = runtime.default_settings();
        settings.filesystem.write = Some(Vec::new());
        let (manager, id) = configured_entry(&runtime, settings);
        assert!(
            !manager
                .current_tool_filter(id)
                .unwrap()
                .permits("mcp__server__read")
        );
        manager
            .configure(id, Some(vec!["mcp__server__*".into()]), None)
            .unwrap();
        let filter = manager.current_tool_filter(id).unwrap();
        assert!(filter.permits("mcp__server__read"));
        assert!(!filter.permits("mcp__other__read"));
        manager.configure(id, Some(vec!["*".into()]), None).unwrap();
        assert!(
            manager
                .current_tool_filter(id)
                .unwrap()
                .permits("mcp__other__read")
        );
    }

    #[tokio::test]
    async fn running_tasks_allow_proven_widening_but_reject_tightening_atomically() {
        let workspace = DefaultChildWorkspace::new();
        std::fs::create_dir(workspace.0.join("sub")).unwrap();
        let runtime = workspace.runtime(false);
        let mut settings = runtime.default_settings();
        settings.tools = Some(vec!["read_file".into()]);
        settings.filesystem = crate::security::FilesystemScope {
            read: Some(vec!["sub".into()]),
            write: Some(vec!["sub".into()]),
        };
        let (manager, id) = configured_entry(&runtime, settings);
        let tasks = manager.child_tasks(id).unwrap();
        let task = tasks.spawn("sleep 30", None, None).unwrap();
        manager
            .configure(
                id,
                Some(vec!["*".into()]),
                Some(crate::security::FilesystemScope {
                    read: Some(vec![".".into()]),
                    write: Some(vec![".".into()]),
                }),
            )
            .unwrap();
        assert_eq!(
            tasks.snapshot(task).unwrap().status,
            crate::tasks::TaskStatus::Running
        );
        let before = serde_json::to_value(manager.settings(id).unwrap()).unwrap();
        let error = manager
            .configure(
                id,
                Some(vec![]),
                Some(crate::security::FilesystemScope {
                    read: Some(vec![]),
                    write: Some(vec![]),
                }),
            )
            .unwrap_err();
        assert!(
            error.contains(&task.to_string()) && error.contains("kill"),
            "{error}"
        );
        assert_eq!(
            serde_json::to_value(manager.settings(id).unwrap()).unwrap(),
            before
        );
        tasks.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn real_children_cannot_observe_parent_tasks_and_shutdown_joins_private_tasks() {
        let runtime = memory_runtime(false);
        let parent_id = runtime
            .tasks
            .spawn("sleep 30", None, Some("parent-only"))
            .unwrap();
        let (manager, id) = configured_entry(&runtime, runtime.default_settings());
        let tasks = manager.child_tasks(id).unwrap();
        assert!(tasks.snapshot(parent_id).is_none());
        let child_id = tasks.spawn("sleep 30", None, Some("child-only")).unwrap();
        let before = serde_json::to_value(manager.settings(id).unwrap()).unwrap();
        assert!(
            manager
                .configure(
                    id,
                    Some(Vec::new()),
                    Some(crate::security::FilesystemScope {
                        read: Some(vec![]),
                        write: Some(vec![])
                    })
                )
                .unwrap_err()
                .contains("running task ids")
        );
        assert_eq!(
            serde_json::to_value(manager.settings(id).unwrap()).unwrap(),
            before
        );
        manager.shutdown().await.unwrap();
        assert_ne!(
            tasks.snapshot(child_id).unwrap().status,
            crate::tasks::TaskStatus::Running
        );
        assert_eq!(
            runtime.tasks.snapshot(parent_id).unwrap().status,
            crate::tasks::TaskStatus::Running
        );
        runtime
            .tasks
            .shutdown(Duration::from_secs(5))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn permission_request_requires_parent_grant_and_child_reconfiguration() {
        use crate::security::AccessKind;
        let workspace = DefaultChildWorkspace::new();
        let outside = DefaultChildWorkspace::new();
        let runtime = workspace.runtime(false);
        let mut settings = runtime.default_settings();
        settings.filesystem.write = Some(Vec::new());
        let (manager, id) = configured_entry(&runtime, settings);
        let child = manager.child_security(id).unwrap();
        let parent = manager.parent_security(id).unwrap();
        let target = outside.0.join("allowed.txt");
        let scope = crate::security::FilesystemScope {
            read: None,
            write: Some(vec![target.to_string_lossy().into_owned()]),
        };
        let request = serde_json::json!({"kind":"filesystem", "operation":"write", "path":target, "reason":"complete delegated work"}).to_string();
        let run_request = || {
            let manager = manager.clone();
            let child = child.clone();
            let parent = parent.clone();
            let request = request.clone();
            tokio::spawn(async move {
                crate::tools::request_permission::run_for_subagent(
                    &request, &manager, id, &child, &parent,
                )
                .await
                .unwrap()
            })
        };
        // Text from the parent is not an approval or a scope update.
        let pending = run_request();
        await_status(&manager, id, AgentStatus::WaitingForParent).await;
        manager.reply(id, "approved, go ahead".into()).unwrap();
        assert!(pending.await.unwrap().contains("Permission not granted"));
        assert!(
            child
                .snapshot()
                .authorize_path(AccessKind::Write, &target)
                .is_err()
        );
        // A denial also leaves both boundaries untouched.
        let pending = run_request();
        await_status(&manager, id, AgentStatus::WaitingForParent).await;
        manager.reply(id, "denied".into()).unwrap();
        assert!(pending.await.unwrap().contains("Permission not granted"));
        // Parent lacks the capability: updating the child must fail atomically.
        let pending = run_request();
        await_status(&manager, id, AgentStatus::WaitingForParent).await;
        assert!(manager.configure(id, None, Some(scope.clone())).is_err());
        parent
            .snapshot()
            .grant_path(AccessKind::Read, &outside.0, true)
            .unwrap();
        parent
            .snapshot()
            .grant_path(AccessKind::Write, &outside.0, true)
            .unwrap();
        assert!(
            child
                .snapshot()
                .authorize_path(AccessKind::Write, &target)
                .is_err()
        );
        manager.configure(id, None, Some(scope)).unwrap();
        manager
            .reply(
                id,
                "parent permission acquired and child scope updated".into(),
            )
            .unwrap();
        assert!(pending.await.unwrap().contains("Permission granted"));
        child
            .snapshot()
            .authorize_path(AccessKind::Write, &target)
            .unwrap();
    }

    #[test]
    fn child_settings_persist_and_empty_tools_never_broaden_parent() {
        let mut runtime = memory_runtime(false);
        runtime.tool_filter = crate::runner::ToolFilter {
            allowed: vec!["read_*".into()],
            disallowed: vec!["read_image".into()],
        };
        let mut settings = runtime.default_settings();
        settings.tools = Some(vec!["*".into()]);
        let (manager, id) = configured_entry(&runtime, settings);
        let filter = manager.current_tool_filter(id).unwrap();
        assert!(filter.permits("read_file"));
        assert!(!filter.permits("read_image"));
        assert!(!filter.permits("write_file"));
        manager.configure(id, Some(Vec::new()), None).unwrap();
        assert!(
            !manager
                .current_tool_filter(id)
                .unwrap()
                .permits("read_file")
        );
        let serialized = serde_json::to_string(&manager.persist_all()).unwrap();
        let saved: Vec<PersistedAgent> = serde_json::from_str(&serialized).unwrap();
        let restored = AgentManager::default();
        restored.restore(&saved);
        let settings = restored.settings(id).unwrap();
        assert_eq!(settings.tools, Some(Vec::new()));
        assert_eq!(settings.model, runtime.model_str);
        assert_eq!(settings.thinking, runtime.thinking_level);
        assert!(restored.current_tool_filter(id).is_none());
    }

    #[test]
    fn configure_failure_is_atomic_and_terminal_children_reject_it() {
        let runtime = memory_runtime(false);
        let (manager, id) = configured_entry(&runtime, runtime.default_settings());
        let before = serde_json::to_value(manager.settings(id).unwrap()).unwrap();
        let invalid = crate::security::FilesystemScope {
            read: Some(vec![String::new()]),
            write: None,
        };
        assert!(
            manager
                .configure(id, Some(Vec::new()), Some(invalid))
                .is_err()
        );
        assert_eq!(
            serde_json::to_value(manager.settings(id).unwrap()).unwrap(),
            before
        );
        assert!(
            manager
                .current_tool_filter(id)
                .unwrap()
                .permits("read_file")
        );
        manager.finish(
            id,
            Ok(crate::runner::TurnResult {
                steps: 1,
                tool_calls: 0,
                final_text: "done".into(),
                usage: (0, 0, 0),
            }),
        );
        assert!(manager.configure(id, Some(Vec::new()), None).is_err());
    }

    #[test]
    fn narrowed_unsandboxed_child_requires_literal_process_tool_opt_in() {
        let workspace = DefaultChildWorkspace::new();
        let runtime = workspace.runtime(false);
        let mut settings = runtime.default_settings();
        settings.filesystem.write = Some(Vec::new());
        settings.tools = Some(vec!["*".into()]);
        let (manager, id) = configured_entry(&runtime, settings);
        let filter = manager.current_tool_filter(id).unwrap();
        assert!(!filter.permits("command"));
        assert!(!filter.permits("task"));
        manager
            .configure(id, Some(vec!["command".into()]), None)
            .unwrap();
        let filter = manager.current_tool_filter(id).unwrap();
        assert!(filter.permits("command"));
        assert!(!filter.permits("task"));
    }

    #[tokio::test]
    async fn omitted_continuation_fields_retain_every_setting() {
        let (runtime, mut requests, server) = mock_runtime(vec![mock_text("done")]).await;
        let manager = AgentManager::default();
        let mut settings = runtime.default_settings();
        settings.thinking = crate::thinking::ThinkingLevel::High;
        settings.tools = Some(Vec::new());
        settings.filesystem.write = Some(Vec::new());
        let runtime = runtime.with_overrides(None, Some("high")).unwrap();
        let id = manager
            .spawn_configured(
                "first".into(),
                None,
                runtime.clone(),
                runtime.events.clone(),
                settings,
            )
            .unwrap();
        await_status(&manager, id, AgentStatus::Completed).await;
        requests.recv().await.unwrap();
        let before = serde_json::to_value(manager.settings(id).unwrap()).unwrap();
        let arguments = serde_json::json!({"action":"continue", "id":id, "prompt":"next"});
        crate::tools::agent::run(&arguments.to_string(), &manager, &runtime)
            .await
            .unwrap();
        await_status(&manager, id, AgentStatus::Completed).await;
        let request = requests.recv().await.unwrap();
        assert_eq!(
            serde_json::to_value(manager.settings(id).unwrap()).unwrap(),
            before
        );
        assert_eq!(request["reasoning"]["effort"], "high");
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["name"] == "team")
        );
        manager.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn child_classifier_review_notifies_parent_without_prompting_user() {
        let manager = AgentManager::default();
        let start = manager.reserve("review".into(), None).unwrap();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let surface = SubagentSurface {
            manager: manager.clone(),
            id: start.id,
            generation: manager.generation(),
            tx: sender,
            skill_prompt: None,
            approval_label: "normal".into(),
            cancel: CancellationToken::new(),
        };
        let call = serde_json::from_value(serde_json::json!({
            "type":"function_call", "call_id":"blocked", "name":"command", "arguments":"{}"
        }))
        .unwrap();
        assert!(matches!(
            surface.review(&call, "requires approval", (1, 1)).await,
            ReviewDecision::Deny { .. }
        ));
        assert!(receiver.try_recv().is_err());
        let messages = manager.drain_inbox(None);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("text replies do not authorize"));
    }

    #[tokio::test]
    async fn tool_continuation_keeps_settings_and_invalid_updates_do_not_mutate_conversation() {
        let runtime = memory_runtime(false);
        let mut settings = runtime.default_settings();
        settings.thinking = crate::thinking::ThinkingLevel::High;
        settings.tools = Some(Vec::new());
        let (manager, id) = configured_entry(&runtime, settings);
        manager.finish(
            id,
            Ok(crate::runner::TurnResult {
                steps: 1,
                tool_calls: 0,
                final_text: "done".into(),
                usage: (0, 0, 0),
            }),
        );
        let conversation = manager.conversation(id).unwrap();
        let before = format!(
            "{:?}",
            conversation.lock().unwrap().items().collect::<Vec<_>>()
        );
        let arguments = serde_json::json!({"action":"continue", "id":id, "prompt":"next", "workspace":"/nonexistent-programmer-child-directory"});
        assert!(
            crate::tools::agent::run(&arguments.to_string(), &manager, &runtime)
                .await
                .is_err()
        );
        assert_eq!(manager.snapshot(id).unwrap().status, AgentStatus::Completed);
        assert_eq!(
            manager.settings(id).unwrap().thinking,
            crate::thinking::ThinkingLevel::High
        );
        assert_eq!(manager.settings(id).unwrap().tools, Some(Vec::new()));
        assert_eq!(
            format!(
                "{:?}",
                conversation.lock().unwrap().items().collect::<Vec<_>>()
            ),
            before
        );
    }

    #[test]
    fn restored_running_agent_is_not_resumed() {
        let manager = AgentManager::default();
        manager.restore(&[PersistedAgent {
            settings: None,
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
