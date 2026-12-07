// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-session assembly for ACP. No process-wide cwd or security installation.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema as acp;
use color_eyre::eyre::{Result, eyre};

use crate::cancel::CancellationToken;
use crate::classifier::WorkMode;
use crate::config::programmer_config::ProgrammerConfig;
use crate::conversation::Conversation;
use crate::runner::assembly::PolicySpec;
use crate::runner::runtime_assembly::{RuntimeAssembly, RuntimeStartup};
use crate::runner::{AgentSurface, RunnerError, TurnResult};
use crate::session::{SessionLock, SessionManager, SessionSnapshot};

pub(crate) struct AcpRuntime {
    pub(crate) conversation: Arc<Mutex<Conversation>>,
    pub(crate) skill_prompt: Option<String>,
    assembly: RuntimeAssembly,
    pub(crate) compactor: Arc<crate::runner::runtime_assembly::compaction::Compactor>,
    configuration: ProgrammerConfig,
    diagnostics_enabled: bool,
    mcp_startup: Option<tokio::task::JoinHandle<()>>,
    session: SavedSession,
    pub(crate) todos: Arc<Mutex<crate::todos::TodoList>>,
    tasks: crate::tasks::TaskManager,
    mcp_updates: tokio::sync::mpsc::UnboundedReceiver<crate::mcp::McpManager>,
    mcp_manager: crate::mcp::McpManager,
    background: BackgroundStatus,
    security: Arc<crate::security::SecurityHandle>,
    activated_skills: Vec<String>,
    mode: WorkMode,
    providers: crate::providers::ProviderManager,
    classifier_model: Option<String>,
    classifier_top_logprobs: u8,
    allow_yolo: bool,
    skills: crate::skills::SkillRegistry,
}

pub(crate) struct BackgroundNotice {
    pub source: &'static str,
    pub level: &'static str,
    pub message: String,
}

#[derive(Clone)]
pub(crate) struct BackgroundStatus {
    state: Arc<Mutex<BackgroundState>>,
    notices: Arc<Mutex<Vec<BackgroundNotice>>>,
    agents: crate::agents::AgentManager,
}

struct BackgroundState {
    task_events: tokio::sync::mpsc::UnboundedReceiver<crate::tasks::TaskLifecycleEvent>,
    pending_tasks: Vec<crate::tasks::TaskLifecycleEvent>,
    reported_agents: HashSet<(u64, std::time::Duration)>,
}

impl BackgroundStatus {
    pub(crate) fn drain_statuses(&self) -> Vec<BackgroundNotice> {
        let mut notices = std::mem::take(&mut *self.notices.lock().unwrap());
        let mut state = self.state.lock().unwrap();
        while let Ok(event) = state.task_events.try_recv() {
            if event.new_status == crate::tasks::TaskStatus::Running {
                continue;
            }
            notices.push(BackgroundNotice {
                source: "task",
                level: "info",
                message: format!(
                    "Task #{} ({}) {}.",
                    event.task_id,
                    event.name,
                    event.new_status.label()
                ),
            });
            state.pending_tasks.push(event);
        }
        for agent in self.agents.snapshot_all() {
            if agent.status.is_terminal() && state.reported_agents.insert((agent.id, agent.elapsed))
            {
                notices.push(BackgroundNotice {
                    source: "agent",
                    level: "info",
                    message: format!(
                        "Sub-agent #{} ({}) {}.",
                        agent.id,
                        agent.name,
                        agent.status.label()
                    ),
                });
            }
        }
        notices
    }

    fn append_completions(&self, conversation: &Mutex<Conversation>) {
        // Collect events even when the idle status pump has not polled yet.
        let notices = self.drain_statuses();
        self.notices.lock().unwrap().extend(notices);
        let events = std::mem::take(&mut self.state.lock().unwrap().pending_tasks);
        for event in events {
            if !event.should_notify_agent() {
                continue;
            }
            conversation.lock().unwrap().add_meta("Background task", format!(
                "[Runtime note, not written by the user] Task #{} ({}) {:?}; exit code {:?}.\n{}\n{}",
                event.task_id, event.name, event.new_status, event.exit_code, event.stdout_tail, event.stderr_tail,
            ));
        }
        for agent in self.agents.snapshot_all() {
            if !agent.status.is_terminal() || !self.agents.should_notify_parent(agent.id) {
                continue;
            }
            conversation.lock().unwrap().add_meta(
                "Sub-agent",
                format!(
                    "[Runtime note, not written by the user] Sub-agent #{} ({}) {}.\n{}",
                    agent.id,
                    agent.name,
                    agent.status.label(),
                    agent.result.unwrap_or_default(),
                ),
            );
            self.agents.consume_notification(agent.id);
        }
    }
}

impl AcpRuntime {
    pub(crate) fn background_status(&self) -> BackgroundStatus {
        self.background.clone()
    }
    #[cfg(test)]
    pub(crate) fn test_runner(&self) -> &crate::runner::TurnRunner {
        &self.assembly.runner
    }

    #[cfg(test)]
    pub(crate) fn test_security(&self) -> &Arc<crate::security::SecurityHandle> {
        &self.security
    }

    #[cfg(test)]
    pub(crate) async fn build(
        cwd: PathBuf,
        args: &crate::cli::AcpArgs,
        config: ProgrammerConfig,
    ) -> Result<Self> {
        Self::build_with_servers(cwd, args, config, &[]).await
    }

    pub(crate) async fn build_with_servers(
        cwd: PathBuf,
        args: &crate::cli::AcpArgs,
        config: ProgrammerConfig,
        servers: &[acp::McpServer],
    ) -> Result<Self> {
        Self::assemble(cwd, args, config, None, servers).await
    }

    pub(crate) async fn load(
        cwd: PathBuf,
        args: &crate::cli::AcpArgs,
        config: ProgrammerConfig,
        id: &str,
        servers: &[acp::McpServer],
    ) -> Result<Self> {
        Self::assemble(cwd, args, config, Some(id), servers).await
    }

    async fn assemble(
        cwd: PathBuf,
        args: &crate::cli::AcpArgs,
        mut config: ProgrammerConfig,
        id: Option<&str>,
        servers: &[acp::McpServer],
    ) -> Result<Self> {
        if !cwd.is_absolute() {
            return Err(eyre!("ACP session cwd must be absolute"));
        }
        let cwd = cwd.canonicalize()?;
        if !cwd.is_dir() {
            return Err(eyre!("ACP session cwd must be a directory"));
        }
        let allow_yolo = config.allow_yolo || args.agent.work_mode == Some(WorkMode::Yolo);
        let session = SavedSession::open(&cwd, id)?;
        let mut inherited_args = args.agent.clone();
        if id.is_some() {
            let saved = &session.snapshot;
            if inherited_args.model.is_none() {
                inherited_args.model = saved.current_model.clone();
            }
            if inherited_args.work_mode.is_none() {
                inherited_args.work_mode = saved.work_mode;
            }
            inherited_args.thinking.get_or_insert(saved.thinking_level);
            if !inherited_args.vision && !inherited_args.no_vision {
                config.vision_enabled = saved.vision_enabled;
            }
        }
        let args = &inherited_args;
        if args.no_mcp && !servers.is_empty() {
            return Err(eyre!("client MCP servers conflict with --no-mcp"));
        }
        for server in servers {
            let server = client_server_configuration(server)?;
            if !args.mcp.is_empty() && !args.mcp.contains(&server.name) {
                return Err(eyre!(
                    "client MCP server {} is excluded by --mcp",
                    server.name
                ));
            }
            if config
                .mcp_servers
                .iter()
                .any(|existing| existing.name == server.name)
            {
                return Err(eyre!("duplicate MCP server name: {}", server.name));
            }
            config.mcp_servers.push(server);
        }
        if args.no_compact {
            config.auto_compact_tokens = 0;
            config.mandatory_compact_tokens = 0;
        } else {
            if let Some(tokens) = args.compact_tokens {
                config.auto_compact_tokens = tokens;
            }
            if let Some(tokens) = args.mandatory_compact_tokens {
                config.mandatory_compact_tokens = tokens;
            }
        }
        if args.no_memory {
            config.memory.enabled = false;
        }
        if args.vision || args.no_vision {
            config.vision_enabled = args.vision;
        }
        if args.no_coauthor {
            config.git_coauthor = None;
        } else if let Some(coauthor) = &args.coauthor {
            config.git_coauthor = Some(coauthor.clone());
        }
        if let Some(path) = &args.soul_file {
            config.soul = Some(std::fs::read_to_string(cwd.join(path))?);
        }
        for name in &args.mcp {
            if !config.mcp_servers.iter().any(|server| &server.name == name) {
                return Err(eyre!("unknown MCP server: {name}"));
            }
        }
        if args.no_mcp {
            config.mcp_servers.clear();
        } else if !args.mcp.is_empty() {
            config
                .mcp_servers
                .retain(|server| args.mcp.contains(&server.name));
        }
        let configuration =
            crate::headless_security::resolve_security(&config, &args.security, &cwd)?;
        let security = crate::security::SecurityManager::new(configuration, cwd.clone())
            .map_err(|error| eyre!(error))?;
        if id.is_some() {
            security.restore_snapshots(&session.snapshot.file_snapshots);
        }
        let security = Arc::new(crate::security::SecurityHandle::new(Arc::new(security)));
        let mode = args.work_mode.unwrap_or(WorkMode::Auto);
        if mode == WorkMode::Yolo && !allow_yolo {
            return Err(eyre!("saved YOLO mode requires explicit authorization"));
        }
        let classifier_override = args
            .classifier_model
            .clone()
            .or(config.classifier_model.clone());
        let mut skills = crate::skills::SkillRegistry::load_for_workspace(&cwd);
        if id.is_some()
            && (session.snapshot.skill_selection_saved
                || !session.snapshot.activated_skills.is_empty())
        {
            skills.set_activated(&session.snapshot.activated_skills);
        }
        let assembly = RuntimeAssembly::build(
            args,
            config.clone(),
            security.clone(),
            id.map(|_| session.snapshot.clone()),
            Some(session.snapshot.uuid.clone()),
            RuntimeStartup::ConfiguredOnly,
            |_| {},
        )
        .await?;
        // Each server connects independently; slow handshakes cannot hide tools
        // from servers that are already ready.
        let (mcp_sender, mcp_updates) = tokio::sync::mpsc::unbounded_channel();
        let notices = Arc::new(Mutex::new(
            assembly
                .startup_warnings
                .iter()
                .map(|message| BackgroundNotice {
                    source: "startup",
                    level: "warning",
                    message: message.clone(),
                })
                .collect::<Vec<_>>(),
        ));
        let startup_notices = notices.clone();
        let mcp_startup = if config.mcp_servers.is_empty() {
            None
        } else {
            let servers = config.mcp_servers.clone();
            let security = security.clone();
            Some(tokio::spawn(async move {
                use futures::stream::{FuturesUnordered, StreamExt};
                let workspace = cwd.to_string_lossy().into_owned();
                let security = security.snapshot();
                let mut pending: FuturesUnordered<_> = servers
                    .iter()
                    .map(|server| {
                        crate::mcp::McpManager::from_config_with_security(
                            std::slice::from_ref(server),
                            &workspace,
                            &security,
                        )
                    })
                    .collect();
                while let Some(manager) = pending.next().await {
                    let mut notices = startup_notices.lock().unwrap();
                    for error in &manager.startup_errors {
                        notices.push(BackgroundNotice {
                            source: "mcp",
                            level: "warning",
                            message: error.clone(),
                        });
                    }
                    if manager.startup_errors.is_empty() {
                        notices.push(BackgroundNotice { source: "mcp", level: "info", message: "MCP server connected; tools will be available at the next model request.".into() });
                    }
                    drop(notices);
                    if mcp_sender.send(manager).is_err() {
                        break;
                    }
                }
            }))
        };
        let (task_sender, task_events) = tokio::sync::mpsc::unbounded_channel();
        assembly.tasks.install_event_sink(task_sender);
        let mut runtime = Self {
            mcp_updates,
            mcp_manager: crate::mcp::McpManager::default(),
            background: BackgroundStatus {
                state: Arc::new(Mutex::new(BackgroundState {
                    task_events,
                    pending_tasks: Vec::new(),
                    reported_agents: assembly
                        .agents
                        .snapshot_all()
                        .into_iter()
                        .filter(|agent| agent.status.is_terminal())
                        .map(|agent| (agent.id, agent.elapsed))
                        .collect(),
                })),
                notices,
                agents: assembly.agents.clone(),
            },
            conversation: assembly.conversation.clone(),
            skill_prompt: assembly.skill_prompt.clone(),
            compactor: assembly.compactor.clone(),
            todos: assembly.todos.clone(),
            tasks: assembly.tasks.clone(),
            activated_skills: assembly.activated_skills.clone(),
            providers: assembly.provider_manager.clone(),
            assembly,
            session,
            security,
            mode,
            classifier_model: classifier_override,
            classifier_top_logprobs: config.classifier_top_logprobs,
            allow_yolo,
            skills,
            configuration: config,
            diagnostics_enabled: !args.no_diagnostics,
            mcp_startup,
        };
        runtime.persist()?;
        Ok(runtime)
    }

    pub(crate) fn discovery_configuration(&self) -> ProgrammerConfig {
        self.configuration.clone()
    }

    pub(crate) fn apply_discovery(&mut self, providers: crate::providers::ProviderManager) {
        self.providers = providers.clone();
        self.assembly.provider_manager = providers.clone();
        self.assembly
            .configure_children(|child| child.provider_manager = Arc::new(providers));
        self.refresh_compactor();
    }

    fn refresh_compactor(&mut self) {
        self.compactor = Arc::new(crate::runner::runtime_assembly::compaction::Compactor::new(
            &self.configuration,
            self.model(),
            &self.providers,
            self.assembly.runner.thinking_level,
        ));
        self.assembly.compactor = self.compactor.clone();
    }

    fn refresh_children(&mut self, policy: PolicySpec) {
        let client = self.assembly.runner.client.clone();
        let model_name = self.assembly.runner.model_name.clone();
        let model = self.model().to_owned();
        let label = format!("approved by {} mode (ACP sub-agent)", self.mode.label());
        self.assembly.configure_children(|child| {
            child.client = client;
            child.model_name = model_name;
            child.model_str = model;
            child.policy = policy;
            child.approval_label = label;
        });
    }

    pub(crate) fn mode(&self) -> WorkMode {
        self.mode
    }

    pub(crate) fn modes(&self) -> acp::SessionModeState {
        use acp::{SessionMode, SessionModeState};
        let mut modes = vec![WorkMode::Manual, WorkMode::Auto, WorkMode::Plan];
        if self.allow_yolo {
            modes.push(WorkMode::Yolo);
        }
        SessionModeState::new(
            self.mode.label().to_lowercase(),
            modes
                .into_iter()
                .map(|mode| SessionMode::new(mode.label().to_lowercase(), mode.label()))
                .collect(),
        )
    }

    pub(crate) fn set_mode(&mut self, mode: WorkMode) -> Result<()> {
        if mode == WorkMode::Yolo && !self.allow_yolo {
            return Err(eyre!("YOLO mode is disabled by configuration"));
        }
        let policy = self.policy(mode, self.model())?;
        let previous_mode = self.mode;
        let previous_policy = std::mem::replace(&mut self.assembly.runner.policy, policy.build());
        self.mode = mode;
        if let Err(error) = self.persist() {
            self.mode = previous_mode;
            self.assembly.runner.policy = previous_policy;
            return Err(error);
        }
        self.refresh_children(policy);
        Ok(())
    }

    fn policy(&self, mode: WorkMode, model: &str) -> Result<PolicySpec> {
        PolicySpec::resolve(
            mode,
            &self.providers,
            self.classifier_model.as_deref().unwrap_or(model),
            self.classifier_top_logprobs,
            Arc::new(Mutex::new(HashSet::new())),
        )
        .ok_or_else(|| eyre!("unknown classifier provider/model"))
    }

    pub(crate) fn model(&self) -> &str {
        &self.assembly.runner.model_str
    }

    pub(crate) fn models(&self) -> Vec<String> {
        let mut models: Vec<_> = self
            .providers
            .provider_names()
            .into_iter()
            .flat_map(|provider| {
                self.providers
                    .models_for(provider)
                    .into_iter()
                    .map(move |model| format!("{provider}/{model}"))
            })
            .collect();
        models.push(self.model().to_owned());
        models.sort();
        models.dedup();
        models
    }

    pub(crate) fn config_options(&self) -> Vec<acp::SessionConfigOption> {
        use acp::{
            SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
            SessionConfigSelectOptions,
        };
        let options = self
            .models()
            .into_iter()
            .map(|model| SessionConfigSelectOption::new(model.clone(), model))
            .collect();
        vec![
            SessionConfigOption::select(
                "model",
                "Model",
                self.model().to_owned(),
                SessionConfigSelectOptions::Ungrouped(options),
            )
            .category(SessionConfigOptionCategory::Model),
        ]
    }

    pub(crate) fn set_model(&mut self, model: &str) -> Result<()> {
        if !self.models().iter().any(|available| available == model) {
            return Err(eyre!("unknown model selection: {model}"));
        }
        let (client, name) = self
            .providers
            .resolve(model)
            .ok_or_else(|| eyre!("unknown provider/model: {model}"))?;
        let client = client.clone();
        let policy = self.policy(self.mode, model)?;
        let previous = (
            self.assembly.runner.client.clone(),
            self.assembly.runner.model_name.clone(),
            self.assembly.runner.model_str.clone(),
        );
        let previous_policy = std::mem::replace(&mut self.assembly.runner.policy, policy.build());
        self.assembly.runner.client = client;
        self.assembly.runner.model_name = name;
        self.assembly.runner.model_str = model.to_owned();
        if let Err(error) = self.persist() {
            (
                self.assembly.runner.client,
                self.assembly.runner.model_name,
                self.assembly.runner.model_str,
            ) = previous;
            self.assembly.runner.policy = previous_policy;
            return Err(error);
        }
        self.refresh_children(policy);
        self.refresh_compactor();
        Ok(())
    }

    pub(crate) fn commands(&self) -> Vec<acp::AvailableCommand> {
        let mut commands = vec![acp::AvailableCommand::new(
            "init",
            "Initialize project instructions and diagnostics",
        )];
        for name in self.skills.names() {
            if name == "init" {
                continue;
            }
            if let Some(skill) = self.skills.get(name) {
                commands.push(acp::AvailableCommand::new(
                    name.clone(),
                    skill.description.clone(),
                ));
            }
        }
        commands
    }

    pub(crate) fn expand_command(&self, text: &str) -> Result<Option<String>> {
        let Some(command) = text.trim_start().strip_prefix('/') else {
            return Ok(None);
        };
        let (name, arguments) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));
        let skill = if name == "init" {
            crate::skills::INITIALIZE_PROJECT_SKILL
        } else {
            name
        };
        let Some(prompt) = self.skills.prompt(skill) else {
            return Ok(None);
        };
        Ok(Some(format!(
            "[Requested by the user via /{name}]\n{prompt}\n{}",
            arguments.trim()
        )))
    }

    pub(crate) async fn shutdown(&self) -> Result<()> {
        self.queue_for_dream();
        if let Some(startup) = &self.mcp_startup {
            startup.abort();
        }
        self.assembly.agents.parent_finished();
        let agents = self.assembly.agents.shutdown().await;
        if let Some(peers) = &self.assembly.peers {
            peers.close().await;
        }
        let tasks = self
            .tasks
            .shutdown(std::time::Duration::from_secs(10))
            .await;
        agents.and(tasks).map_err(|error| eyre!(error))
    }

    fn queue_for_dream(&self) {
        self.queue_for_dream_with(crate::memory::MemoryManager::for_workspace);
    }

    fn queue_for_dream_with(
        &self,
        manager: impl FnOnce(&std::path::Path) -> Result<crate::memory::MemoryManager, String>,
    ) {
        if !self.assembly.memory_enabled {
            return;
        }
        let items = self
            .conversation
            .lock()
            .unwrap()
            .items()
            .cloned()
            .collect::<Vec<_>>();
        let transcript = crate::app::dream_transcript(&items);
        if transcript.trim().is_empty() {
            return;
        }
        let workspace = self.security.snapshot().workspace_path().to_path_buf();
        if let Ok(manager) = manager(&workspace) {
            let _ = manager.enqueue_dream(self.session_id(), &transcript);
        }
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.session.snapshot.uuid
    }

    pub(crate) async fn run(
        &mut self,
        surface: &dyn AgentSurface,
        cancel: CancellationToken,
    ) -> Result<TurnResult, RunnerError> {
        self.apply_mcp_updates();
        if self.diagnostics_enabled
            && self
                .assembly
                .diagnostics_state
                .lock()
                .unwrap()
                .baseline
                .is_none()
        {
            let workspace = self.security.snapshot().workspace_path().to_path_buf();
            let generation = self
                .assembly
                .diagnostics_state
                .lock()
                .unwrap()
                .begin_update();
            let snapshot = cancel
                .wait_or(crate::diagnostics::collect(&workspace, &cancel))
                .await
                .flatten();
            self.assembly
                .diagnostics_state
                .lock()
                .unwrap()
                .publish(generation, snapshot.as_ref());
        }
        self.drain_agent_completions();
        self.assembly.agents.parent_started();
        let mut result = self.run_at_boundaries(surface, &cancel).await;
        if result.is_ok()
            && let Err(error) = self.wait_for_agents(surface, &cancel).await
        {
            result = Err(error);
        }
        if result.is_ok()
            && let Err(error) = self.follow_up_peers(surface, &cancel).await
        {
            result = Err(error);
        }
        self.assembly.agents.parent_finished();
        if result.is_err() || cancel.is_cancelled() {
            self.assembly.agents.cancel_all();
            if let Err(error) = self.assembly.agents.cancel_and_reap().await {
                surface.on_event(crate::runner::RunnerEvent::Notice(&error));
            }
        }
        self.apply_mcp_updates();
        result
    }

    fn apply_mcp_updates(&mut self) {
        let mut changed = false;
        while let Ok(manager) = self.mcp_updates.try_recv() {
            self.mcp_manager.merge(manager);
            changed = true;
        }
        if changed {
            self.assembly
                .install_mcp(Arc::new(self.mcp_manager.clone()));
        }
    }

    async fn wait_for_agents(
        &self,
        surface: &dyn AgentSurface,
        cancel: &CancellationToken,
    ) -> Result<(), RunnerError> {
        self.assembly.agents.parent_finished();
        let agents = self.assembly.agents.snapshot_all();
        if agents.iter().any(|agent| !agent.status.is_terminal()) {
            surface.on_event(crate::runner::RunnerEvent::Notice(
                "Waiting for active sub-agents to finish.",
            ));
        }
        for agent in agents {
            while self
                .assembly
                .agents
                .snapshot(agent.id)
                .is_some_and(|agent| !agent.status.is_terminal())
            {
                cancel
                    .wait_or(tokio::time::sleep(std::time::Duration::from_millis(50)))
                    .await
                    .ok_or(RunnerError::Cancelled)?;
            }
        }
        Ok(())
    }

    async fn follow_up_peers(
        &mut self,
        surface: &dyn AgentSurface,
        cancel: &CancellationToken,
    ) -> Result<(), RunnerError> {
        for _ in 0..3 {
            let Some(peers) = &self.assembly.peers else {
                return Ok(());
            };
            let exchanges = cancel
                .wait_or(peers.ready())
                .await
                .ok_or(RunnerError::Cancelled)?
                .map_err(runtime_error)?;
            if exchanges.is_empty() {
                return Ok(());
            }
            let text = crate::peers::inbox::follow_up_text(
                &exchanges.iter().collect::<Vec<_>>(),
                crate::peers::online::is_online,
            );
            use async_openai::types::responses::{
                InputContent, InputMessage, InputRole, OutputStatus,
            };
            self.conversation.lock().unwrap().add_input_message(
                async_openai::types::responses::MessageItem::Input(InputMessage {
                    content: vec![InputContent::InputText(text.into())],
                    role: InputRole::Developer,
                    status: Some(OutputStatus::Completed),
                }),
            );
            self.apply_mcp_updates();
            self.assembly.agents.parent_started();
            self.run_at_boundaries(surface, cancel).await?;
            self.wait_for_agents(surface, cancel).await?;
            self.drain_agent_completions();
            self.persist()
                .map_err(|error| runtime_error(error.to_string()))?;
            self.assembly
                .peers
                .as_ref()
                .expect("peer runtime remains installed")
                .acknowledge(&exchanges)
                .map_err(runtime_error)?;
        }
        Ok(())
    }

    fn drain_agent_completions(&mut self) {
        self.background.append_completions(&self.conversation);
    }

    async fn run_at_boundaries(
        &mut self,
        surface: &dyn AgentSurface,
        cancel: &CancellationToken,
    ) -> Result<TurnResult, RunnerError> {
        let conversation = &self.conversation;
        let background = &self.background;
        let updates = &mut self.mcp_updates;
        let manager = &mut self.mcp_manager;
        let tool_state = &mut self.assembly.tool_state;
        let mut tools = self.assembly.runner.tools.clone();
        let result = self
            .assembly
            .runner
            .run_turn_with_boundary(conversation, cancel, surface, &mut || {
                let mut changed = false;
                while let Ok(update) = updates.try_recv() {
                    manager.merge(update);
                    changed = true;
                }
                if changed {
                    tools = tool_state.install_mcp(Arc::new(manager.clone()));
                }
                background.append_completions(conversation);
                tools.clone()
            })
            .await;
        self.assembly.runner.tools = tools;
        result
    }

    /// Call after each turn, including cancellation and runner failures.
    pub(crate) fn persist(&mut self) -> Result<()> {
        crate::runner::ensure_tool_output_pairing(
            &self.conversation,
            &crate::tool_outcome::CallInterruption::ApplicationClosed,
        );
        let conversation = self.conversation.lock().unwrap();
        let items: Vec<_> = conversation.items().cloned().collect();
        let snapshot = &mut self.session.snapshot;
        if snapshot.first_message.is_empty()
            && let Some(text) = crate::app::helpers::first_user_text(&items)
        {
            snapshot.first_message = crate::session::truncate_first_line(&text, 80);
            snapshot.title = snapshot.first_message.clone();
        }
        snapshot.last_request_input_tokens = conversation.usage_summary().last_request_input_tokens;
        crate::session::SessionManager::set_items(snapshot, items);
        snapshot.current_model = Some(self.assembly.runner.model_str.clone());
        snapshot.work_mode = Some(self.mode);
        snapshot.thinking_level = self.assembly.runner.thinking_level;
        snapshot.vision_enabled = self.assembly.runner.vision_enabled;
        snapshot.todos = self.todos.lock().unwrap().todos.clone();
        snapshot.tasks = self.tasks.persist_all();
        snapshot.agents = self.assembly.agents.persist_all();
        snapshot.activated_skills = self.activated_skills.clone();
        snapshot.skill_selection_saved = true;
        snapshot.file_snapshots = self.security.snapshot().persisted_snapshots();
        self.session.save()
    }
}

fn runtime_error(message: String) -> RunnerError {
    RunnerError::Api {
        code: None,
        message,
    }
}

impl Drop for AcpRuntime {
    fn drop(&mut self) {
        if let Some(startup) = &self.mcp_startup {
            startup.abort();
        }
        self.assembly.agents.cancel_all();
    }
}

/// ACP owns a lock independently of process cwd and never moves saved workspaces.
struct SavedSession {
    snapshot: SessionSnapshot,
    manager: SessionManager,
    _lock: SessionLock,
}

impl SavedSession {
    fn open(workspace: &std::path::Path, id: Option<&str>) -> Result<Self> {
        #[cfg(test)]
        let manager = Some(SessionManager::for_test(workspace.join("sessions")));
        #[cfg(not(test))]
        let manager = SessionManager::new();
        let manager = manager.ok_or_else(|| eyre!("session persistence unavailable"))?;
        let (snapshot, lock) = if let Some(id) = id {
            let id = uuid::Uuid::parse_str(id)?.to_string();
            let lock = manager.try_lock(&id).map_err(|error| eyre!("{error:?}"))?;
            let snapshot = manager
                .load(&id)
                .map_err(|error| eyre!(error))?
                .ok_or_else(|| eyre!("saved session not found: {id}"))?;
            if snapshot.uuid != id {
                return Err(eyre!("saved session identity does not match requested id"));
            }
            if std::path::Path::new(&snapshot.working_dir).canonicalize()? != workspace {
                return Err(eyre!("saved session belongs to a different workspace"));
            }
            if snapshot.headless_pending.is_some() {
                return Err(eyre!(
                    "session has a pending headless approval; resume it in headless mode first"
                ));
            }
            (snapshot, lock)
        } else {
            let mut snapshot = manager.create();
            snapshot.working_dir = workspace.display().to_string();
            let lock = manager
                .try_lock(&snapshot.uuid)
                .map_err(|error| eyre!("{error:?}"))?;
            (snapshot, lock)
        };
        Ok(Self {
            snapshot,
            manager,
            _lock: lock,
        })
    }

    fn save(&mut self) -> Result<()> {
        self.manager
            .save(&mut self.snapshot)
            .map_err(|error| eyre!(error))
    }
}

fn client_server_configuration(
    server: &acp::McpServer,
) -> Result<crate::mcp::types::McpServerConfig> {
    use crate::mcp::types::McpServerConfig;
    use acp::McpServer;
    let configuration = match server {
        McpServer::Stdio(server) => McpServerConfig {
            name: server.name.clone(),
            command: server
                .command
                .to_str()
                .ok_or_else(|| eyre!("MCP executable path is not UTF-8"))?
                .to_owned(),
            args: server.args.clone(),
            env: server
                .env
                .iter()
                .map(|entry| (entry.name.clone(), entry.value.clone()))
                .collect(),
            url: None,
        },
        McpServer::Http(server) => McpServerConfig {
            name: server.name.clone(),
            command: String::new(),
            args: Vec::new(),
            env: server
                .headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect(),
            url: Some(server.url.clone()),
        },
        McpServer::Sse(_) => {
            return Err(eyre!(
                "legacy SSE MCP transport is unsupported; use streamable HTTP"
            ));
        }
        _ => return Err(eyre!("unsupported MCP transport")),
    };
    if configuration.name.trim().is_empty() {
        return Err(eyre!("MCP server name must not be empty"));
    }
    Ok(configuration)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    struct Workspace(PathBuf);
    impl Workspace {
        fn new() -> Self {
            let path = std::env::current_dir()
                .unwrap()
                .join(".programmer")
                .join(format!("acp-runtime-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }
    impl Drop for Workspace {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn arguments() -> crate::cli::AcpArgs {
        let parsed = crate::cli::Args::parse_from([
            "programmer",
            "acp",
            "--no-memory",
            "--no-mcp",
            "--no-diagnostics",
        ]);
        let Some(crate::cli::Command::Acp(arguments)) = parsed.command else {
            panic!()
        };
        arguments
    }

    #[test]
    fn explicit_workspace_is_persisted_without_changing_process_directory() {
        let workspace = Workspace::new();
        let original = std::env::current_dir().unwrap();
        let mut session = SavedSession::open(&workspace.0, None).unwrap();
        assert_eq!(std::env::current_dir().unwrap(), original);
        assert_eq!(PathBuf::from(&session.snapshot.working_dir), workspace.0);
        session.save().unwrap();
        let saved = session
            .manager
            .load(&session.snapshot.uuid)
            .unwrap()
            .unwrap();
        assert_eq!(saved.working_dir, session.snapshot.working_dir);
        assert!(SavedSession::open(&workspace.0, Some(&session.snapshot.uuid)).is_err());
        let id = session.snapshot.uuid.clone();
        drop(session);
        let restored = SavedSession::open(&workspace.0, Some(&id)).unwrap();
        assert_eq!(restored.snapshot.working_dir, saved.working_dir);
        assert_eq!(std::env::current_dir().unwrap(), original);
    }

    #[test]
    fn saved_session_lock_and_workspace_are_enforced() {
        let workspace = Workspace::new();
        let mut session = SavedSession::open(&workspace.0, None).unwrap();
        session.save().unwrap();
        let id = session.snapshot.uuid.clone();
        assert!(SavedSession::open(&workspace.0, Some(&id)).is_err());
        let other = Workspace::new();
        session.snapshot.working_dir = other.0.display().to_string();
        session.save().unwrap();
        drop(session);
        assert!(SavedSession::open(&workspace.0, Some(&id)).is_err());
        assert!(SavedSession::open(&workspace.0, Some("../escape")).is_err());
    }

    #[tokio::test]
    async fn mode_model_skills_and_history_survive_reload() {
        let workspace = Workspace::new();
        let arguments = arguments();
        let mut configuration = ProgrammerConfig::default();
        configuration
            .providers
            .get_mut(&configuration.default_provider)
            .unwrap()
            .models = Some(vec!["default".into(), "alternate".into()]);
        let mut runtime = AcpRuntime::build(workspace.0.clone(), &arguments, configuration.clone())
            .await
            .unwrap();
        let input = runtime
            .conversation
            .lock()
            .unwrap()
            .to_input_param("model", None, None, None);
        let serialized = serde_json::to_string(&input).unwrap();
        // Compare JSON-escaped: Windows paths' backslashes are doubled.
        let expected =
            serde_json::to_string(&format!("- Working directory: {}", workspace.0.display()))
                .unwrap();
        assert!(serialized.contains(expected.trim_matches('"')));
        runtime.set_mode(WorkMode::Plan).unwrap();
        assert!(matches!(
            runtime.assembly.runner.policy,
            crate::runner::RunnerPolicy::Sync(_)
        ));
        assert!(runtime.set_mode(WorkMode::Yolo).is_err());
        let provider = runtime.model().split('/').next().unwrap().to_owned();
        runtime.set_model(&format!("{provider}/alternate")).unwrap();
        assert!(runtime.set_model("missing-provider/model").is_err());
        runtime
            .conversation
            .lock()
            .unwrap()
            .add_info_string("retained history");
        runtime.persist().unwrap();
        let id = runtime.session_id().to_owned();
        assert!(
            runtime
                .expand_command("/init")
                .unwrap()
                .unwrap()
                .contains("[Requested by the user via /init]")
        );
        assert!(runtime.expand_command("ordinary input").unwrap().is_none());
        assert!(
            runtime
                .commands()
                .iter()
                .any(|command| command.name == "initialize-project")
        );
        drop(runtime);
        let restored = AcpRuntime::load(workspace.0.clone(), &arguments, configuration, &id, &[])
            .await
            .unwrap();
        let input = restored
            .conversation
            .lock()
            .unwrap()
            .to_input_param("model", None, None, None);
        assert!(
            serde_json::to_string(&input)
                .unwrap()
                .contains(&format!("- Working directory: {}", workspace.0.display()))
        );
        assert_eq!(restored.mode(), WorkMode::Plan);
        assert_eq!(restored.model(), format!("{provider}/alternate"));
        assert!(restored.conversation.lock().unwrap().items().count() > 0);
    }

    #[tokio::test]
    async fn restoration_preserves_todos_and_task_records() {
        let workspace = Workspace::new();
        let arguments = arguments();
        let configuration = ProgrammerConfig::default();
        let mut runtime = AcpRuntime::build(workspace.0.clone(), &arguments, configuration.clone())
            .await
            .unwrap();
        let original = std::env::current_dir().unwrap();
        super::super::input::append_prompt(
            &mut runtime.conversation.lock().unwrap(),
            vec![acp::ContentBlock::from("restoration marker")],
        )
        .unwrap();
        runtime.persist().unwrap();
        let id = runtime.session_id().to_owned();
        let tasks = serde_json::to_value(&runtime.session.snapshot.tasks).unwrap();
        let todos = serde_json::to_value(&runtime.session.snapshot.todos).unwrap();
        drop(runtime);
        let restored = AcpRuntime::load(workspace.0.clone(), &arguments, configuration, &id, &[])
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&restored.session.snapshot.tasks).unwrap(),
            tasks
        );
        assert_eq!(
            serde_json::to_value(&restored.session.snapshot.todos).unwrap(),
            todos
        );
        assert_eq!(std::env::current_dir().unwrap(), original);
        assert!(
            serde_json::to_string(
                &restored
                    .conversation
                    .lock()
                    .unwrap()
                    .to_input_param("model", None, None, None)
            )
            .unwrap()
            .contains("restoration marker")
        );
        restored.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_creation_does_not_wait_for_mcp_handshake() {
        let workspace = Workspace::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut arguments = arguments();
        arguments.agent.no_mcp = false;
        let server = acp::McpServer::Http(acp::McpServerHttp::new(
            "delayed",
            format!("http://{address}/mcp"),
        ));
        let runtime = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            AcpRuntime::build_with_servers(
                workspace.0.clone(),
                &arguments,
                ProgrammerConfig::default(),
                &[server],
            ),
        )
        .await
        .expect("session creation must not wait for MCP")
        .unwrap();
        assert!(runtime.mcp_startup.is_some());
        assert!(!runtime.mcp_startup.as_ref().unwrap().is_finished());
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn compaction_and_memory_overrides_reach_shared_assembly() {
        let workspace = Workspace::new();
        let mut arguments = arguments();
        arguments.agent.compact_tokens = Some(1234);
        arguments.agent.mandatory_compact_tokens = Some(5678);
        let runtime =
            AcpRuntime::build(workspace.0.clone(), &arguments, ProgrammerConfig::default())
                .await
                .unwrap();
        assert_eq!(runtime.configuration.auto_compact_tokens, 1234);
        assert_eq!(runtime.configuration.mandatory_compact_tokens, 5678);
        assert!(!runtime.assembly.memory_enabled);
        assert!(runtime.assembly.runner.team_inbox.is_some());
        assert!(runtime.assembly.peers.is_some());
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn completion_status_is_idle_and_model_delivery_is_once_at_boundary() {
        let workspace = Workspace::new();
        let runtime = AcpRuntime::build(
            workspace.0.clone(),
            &arguments(),
            ProgrammerConfig::default(),
        )
        .await
        .unwrap();
        runtime
            .tasks
            .spawn(
                "printf boundary-completion",
                Some(workspace.0.to_str().unwrap()),
                Some("boundary-test"),
            )
            .unwrap();
        let status = runtime.background_status();
        let notices = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let notices = status.drain_statuses();
                if !notices.is_empty() {
                    break notices;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].source, "task");
        assert!(notices[0].message.contains("completed"));
        assert!(
            runtime
                .conversation
                .lock()
                .unwrap()
                .items()
                .next()
                .is_none()
        );
        status.append_completions(&runtime.conversation);
        let count = runtime.conversation.lock().unwrap().items().count();
        assert_eq!(count, 1);
        status.append_completions(&runtime.conversation);
        assert_eq!(runtime.conversation.lock().unwrap().items().count(), count);
        assert!(status.drain_statuses().is_empty());
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dream_close_obeys_memory_prose_dedup_and_workspace() {
        let workspace = Workspace::new();
        let other_workspace = Workspace::new();
        // Memory identity follows the nearest repository root. Both temporary
        // directories live inside this repository, so give each its own root.
        std::fs::create_dir(workspace.0.join(".git")).unwrap();
        std::fs::create_dir(other_workspace.0.join(".git")).unwrap();
        let mut runtime = AcpRuntime::build(
            workspace.0.clone(),
            &arguments(),
            ProgrammerConfig::default(),
        )
        .await
        .unwrap();
        let manager =
            crate::memory::MemoryManager::new(other_workspace.0.clone(), workspace.0.clone());
        let factory = |path: &std::path::Path| {
            assert_eq!(path, workspace.0);
            Ok(crate::memory::MemoryManager::new(
                other_workspace.0.clone(),
                path.to_path_buf(),
            ))
        };
        runtime.queue_for_dream_with(factory);
        assert!(manager.dream_queue_snapshot().unwrap().is_empty());
        use async_openai::types::responses::{InputContent, InputMessage, InputRole, OutputStatus};
        runtime.conversation.lock().unwrap().add_input_message(
            async_openai::types::responses::MessageItem::Input(InputMessage {
                role: InputRole::User,
                content: vec![InputContent::InputText(
                    "Explain the workspace lifecycle.".into(),
                )],
                status: Some(OutputStatus::Completed),
            }),
        );
        runtime.queue_for_dream_with(factory);
        assert!(manager.dream_queue_snapshot().unwrap().is_empty());
        runtime.assembly.memory_enabled = true;
        runtime.queue_for_dream_with(factory);
        runtime.queue_for_dream_with(factory);
        let queued = manager.dream_queue_snapshot().unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].session_id, runtime.session_id());
        assert!(queued[0].transcript.contains("workspace lifecycle"));
        assert!(
            crate::memory::MemoryManager::new(other_workspace.0.clone(), other_workspace.0.clone())
                .dream_queue_snapshot()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn failed_parent_turn_reaps_active_child_and_allows_next_spawn() {
        struct Surface;
        #[async_trait::async_trait]
        impl AgentSurface for Surface {
            fn on_event(&self, _: crate::runner::RunnerEvent<'_>) {}
            async fn review(
                &self,
                _: &async_openai::types::responses::FunctionToolCall,
                _: &str,
                _: (usize, usize),
            ) -> crate::runner::ReviewDecision {
                panic!("step limit must precede tools")
            }
        }
        let workspace = Workspace::new();
        let mut runtime = AcpRuntime::build(
            workspace.0.clone(),
            &arguments(),
            ProgrammerConfig::default(),
        )
        .await
        .unwrap();
        // Accept a child's real model connection but never answer it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut child_runtime = runtime.assembly.tool_state.child_runtime();
        child_runtime.client = async_openai::Client::with_config(
            async_openai::config::OpenAIConfig::new()
                .with_api_base(format!("http://{address}/v1"))
                .with_api_key("test"),
        );
        let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
        let child = runtime
            .assembly
            .agents
            .spawn(
                "wait for response".into(),
                None,
                child_runtime.clone(),
                sender.clone(),
            )
            .unwrap();
        let (_connection, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
        assert!(
            !runtime
                .assembly
                .agents
                .snapshot(child)
                .unwrap()
                .status
                .is_terminal()
        );
        runtime.assembly.runner.max_steps = Some(0);
        let cancellation = CancellationToken::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            runtime.run(&Surface, cancellation.clone()),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(RunnerError::StepLimit { limit: 0 })));
        assert!(!cancellation.is_cancelled());
        assert!(
            runtime
                .assembly
                .agents
                .snapshot(child)
                .unwrap()
                .status
                .is_terminal()
        );
        let next = runtime
            .assembly
            .agents
            .spawn("next turn".into(), None, child_runtime, sender)
            .unwrap();
        assert!(next > child);
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn client_mcp_transport_conversion_is_explicit() {
        use acp::*;
        let server = McpServer::Stdio(
            McpServerStdio::new("stdio", "/usr/bin/example")
                .args(vec!["--flag".into()])
                .env(vec![EnvVariable::new("NAME", "value")]),
        );
        let configuration = client_server_configuration(&server).unwrap();
        assert_eq!(configuration.command, "/usr/bin/example");
        assert_eq!(configuration.args, ["--flag"]);
        assert_eq!(configuration.env["NAME"], "value");
        let server = McpServer::Http(
            McpServerHttp::new("http", "https://example.com/mcp")
                .headers(vec![HttpHeader::new("X-Test", "value")]),
        );
        let configuration = client_server_configuration(&server).unwrap();
        assert_eq!(
            configuration.url.as_deref(),
            Some("https://example.com/mcp")
        );
        assert_eq!(configuration.env["X-Test"], "value");
        assert!(
            client_server_configuration(&McpServer::Sse(McpServerSse::new(
                "sse",
                "https://example.com/sse"
            )))
            .is_err()
        );
    }
}
