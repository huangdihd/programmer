// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-session assembly for ACP. No process-wide cwd or security installation.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, atomic::AtomicBool};

use color_eyre::eyre::{Result, eyre};

use crate::cancel::CancellationToken;
use crate::classifier::WorkMode;
use crate::config::programmer_config::ProgrammerConfig;
use crate::conversation::Conversation;
use crate::headless_session::HeadlessSession;
use crate::runner::assembly::{AgentSpec, PolicySpec};
use crate::runner::{AgentSurface, RunnerError, TurnResult, TurnRunner};
use crate::tools::provider::LocalToolProvider;

pub(crate) struct AcpRuntime {
    pub(crate) conversation: Arc<Mutex<Conversation>>,
    pub(crate) skill_prompt: Option<String>,
    runner: TurnRunner,
    session: HeadlessSession,
    todos: Arc<Mutex<crate::todos::TodoList>>,
    tasks: crate::tasks::TaskManager,
    security: Arc<crate::security::SecurityHandle>,
    activated_skills: Vec<String>,
    mode: WorkMode,
}

impl AcpRuntime {
    pub(crate) async fn build(
        cwd: PathBuf,
        args: &crate::cli::AcpArgs,
        mut config: ProgrammerConfig,
    ) -> Result<Self> {
        if !cwd.is_absolute() {
            return Err(eyre!("ACP session cwd must be absolute"));
        }
        let cwd = cwd.canonicalize()?;
        if !cwd.is_dir() {
            return Err(eyre!("ACP session cwd must be a directory"));
        }
        let args = &args.agent;
        if args.compact_tokens.is_some() || args.mandatory_compact_tokens.is_some() {
            return Err(eyre!(
                "ACP does not yet support context compaction overrides"
            ));
        }
        if config.memory.enabled && !args.no_memory {
            eprintln!(
                "warning: ACP persistent memory is disabled until its backend supports per-session workspaces"
            );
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
        let security = Arc::new(crate::security::SecurityHandle::new(Arc::new(security)));
        let providers = crate::providers::ProviderManager::from_config(&config);
        let model = args
            .model
            .clone()
            .unwrap_or_else(|| providers.default_model());
        let (client, model_name) = providers
            .resolve(&model)
            .map(|(client, name)| (client.clone(), name))
            .ok_or_else(|| eyre!("unknown provider/model: {model}"))?;
        let mode = args.work_mode.unwrap_or(WorkMode::Auto);
        let classifier_model = args
            .classifier_model
            .as_deref()
            .or(config.classifier_model.as_deref())
            .unwrap_or(&model);
        let policy = PolicySpec::resolve(
            mode,
            &providers,
            classifier_model,
            config.classifier_top_logprobs,
            Arc::new(Mutex::new(HashSet::new())),
        )
        .ok_or_else(|| eyre!("unknown classifier provider/model: {classifier_model}"))?;
        #[cfg(test)]
        let manager = Some(crate::session::SessionManager::for_test(
            cwd.join("sessions"),
        ));
        #[cfg(not(test))]
        let manager = crate::session::SessionManager::new();
        let manager = manager.ok_or_else(|| eyre!("session persistence unavailable"))?;
        let session = HeadlessSession::create_in_workspace(manager, &cwd)?;
        let skills = crate::skills::SkillRegistry::load_for_workspace(&cwd);
        let skill_prompt = skills.catalog_prompt();
        let activated_skills = skills.activated_names().to_vec();
        let conversation = Arc::new(Mutex::new(Conversation::new()));
        let todos = Arc::new(Mutex::new(crate::todos::TodoList::default()));
        let tasks = crate::tasks::TaskManager::default();
        let diagnostics_state = Arc::new(Mutex::new(crate::runner::DiagnosticsState::default()));
        // The memory backend still resolves its project from process cwd. Do not
        // expose it until it accepts the session workspace explicitly.
        let local = LocalToolProvider::new(todos.clone(), security.clone())
            .with_tasks(tasks.clone())
            .with_diagnostics_state(diagnostics_state.clone())
            .with_memory_enabled(false);
        let mcp = if config.mcp_servers.is_empty() {
            None
        } else {
            let manager = crate::mcp::McpManager::from_config_with_updates(
                &config.mcp_servers,
                &cwd.to_string_lossy(),
                |_, _| {},
            )
            .await;
            for error in &manager.startup_errors {
                eprintln!("warning: {error}");
            }
            Some(Arc::new(manager))
        };
        let hooks = if args.no_diagnostics {
            Vec::new()
        } else {
            crate::runner::hooks::standard_hooks_with_security(diagnostics_state, security.clone())
        };
        let mut runner = AgentSpec {
            client,
            model_name,
            model_str: model,
            local,
            skills,
            mcp,
            extra_providers: Vec::new(),
            policy,
            soul: config.soul,
            coauthor: config.git_coauthor,
            vision_enabled: config.vision_enabled,
            thinking_level: args.thinking.unwrap_or_default(),
            memory_model: None,
            hooks,
            stream_retrying: Arc::new(AtomicBool::new(false)),
            max_steps: args.max_steps,
        }
        .build();
        for pattern in runner.set_tool_filter(crate::runner::ToolFilter {
            allowed: args.allowed_tools.clone(),
            disallowed: args.disallowed_tools.clone(),
        }) {
            eprintln!("warning: tool pattern '{pattern}' matches no available tools");
        }
        let mut runtime = Self {
            conversation,
            skill_prompt,
            runner,
            session,
            todos,
            tasks,
            security,
            activated_skills,
            mode,
        };
        runtime.persist()?;
        Ok(runtime)
    }

    pub(crate) async fn shutdown(&self) -> Result<()> {
        self.tasks
            .shutdown(std::time::Duration::from_secs(10))
            .await
            .map_err(|error| eyre!(error))
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.session.snapshot.uuid
    }

    pub(crate) async fn run(
        &self,
        surface: &dyn AgentSurface,
        cancel: CancellationToken,
    ) -> Result<TurnResult, RunnerError> {
        self.runner
            .run_turn(&self.conversation, &cancel, surface)
            .await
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
        snapshot.current_model = Some(self.runner.model_str.clone());
        snapshot.work_mode = Some(self.mode);
        snapshot.thinking_level = self.runner.thinking_level;
        snapshot.vision_enabled = self.runner.vision_enabled;
        snapshot.todos = self.todos.lock().unwrap().todos.clone();
        snapshot.tasks = self.tasks.persist_all();
        snapshot.activated_skills = self.activated_skills.clone();
        snapshot.skill_selection_saved = true;
        snapshot.file_snapshots = self.security.snapshot().persisted_snapshots();
        self.session.save()
    }
}
