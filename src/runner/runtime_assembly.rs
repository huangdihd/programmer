// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared parent-agent assembly. Frontends own output, interaction and lifecycle.
use crate::classifier::WorkMode;
use crate::cli::AgentArgs;
use crate::conversation::Conversation;
use crate::runner::assembly::{AgentSpec, PolicySpec, resolve_memory_model};
use crate::runner::{DiagnosticsState, TurnRunner};
use crate::tools::provider::{AgentToolProvider, LocalToolProvider, ToolProvider};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, atomic::AtomicBool};

#[path = "../headless_compaction.rs"]
pub(crate) mod compaction;
#[path = "../headless_peers.rs"]
pub(crate) mod peers;

#[derive(Clone, Copy)]
pub(crate) enum RuntimeStartup {
    DiscoverAndConnect,
    ConfiguredOnly,
}

pub(crate) struct RuntimeAssembly {
    pub peers: Option<peers::PeerRuntime>,
    pub compactor: Arc<compaction::Compactor>,
    pub runner: TurnRunner,
    pub conversation: Arc<Mutex<Conversation>>,
    pub diagnostics_state: Arc<Mutex<DiagnosticsState>>,
    pub model: String,
    pub skill_prompt: Option<String>,
    pub initialization_prompt: String,
    pub agents: crate::agents::AgentManager,
    pub memory_enabled: bool,
    pub todos: Arc<Mutex<crate::todos::TodoList>>,
    pub tasks: crate::tasks::TaskManager,
    pub activated_skills: Vec<String>,
    pub provider_manager: crate::providers::ProviderManager,
    pub startup_warnings: Vec<String>,
    pub(crate) tool_state: RuntimeTools,
}

pub(crate) struct RuntimeTools {
    tool_providers: Vec<Arc<dyn ToolProvider>>,
    child_runtime: crate::agents::AgentRuntime,
    agents: crate::agents::AgentManager,
    agent_provider_index: usize,
    mcp_provider_index: Option<usize>,
}

impl RuntimeAssembly {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn build(
        args: &AgentArgs,
        config: crate::config::programmer_config::ProgrammerConfig,
        security: Arc<crate::security::SecurityHandle>,
        saved: Option<crate::session::SessionSnapshot>,
        session_id: Option<String>,
        startup: RuntimeStartup,
        on_model: impl FnOnce(&str),
    ) -> color_eyre::Result<Self> {
        let workspace = security.snapshot().workspace_path().to_path_buf();
        if let Some(saved) = &saved {
            security.snapshot().restore_snapshots(&saved.file_snapshots);
        }
        let provider_manager = match startup {
            RuntimeStartup::DiscoverAndConnect => {
                crate::providers::ProviderManager::new(&config).await
            }
            RuntimeStartup::ConfiguredOnly => {
                crate::providers::ProviderManager::from_config(&config)
            }
        };
        let model = args
            .model
            .clone()
            .unwrap_or_else(|| provider_manager.default_model());
        on_model(&model);
        let (client, model_name) = provider_manager
            .resolve(&model)
            .map(|(client, name)| (client.clone(), name))
            .ok_or_else(|| color_eyre::eyre::eyre!("unknown provider/model: {model}"))?;

        let todo_store = Arc::new(Mutex::new(crate::todos::TodoList {
            todos: saved.as_ref().map(|s| s.todos.clone()).unwrap_or_default(),
        }));
        let mut skill_registry = crate::skills::SkillRegistry::load_for_workspace(&workspace);
        if let Some(saved) = &saved
            && (saved.skill_selection_saved || !saved.activated_skills.is_empty())
        {
            skill_registry.set_activated(&saved.activated_skills);
        }
        let activated_skills = skill_registry.activated_names().to_vec();
        let skill_prompt = skill_registry.catalog_prompt();
        let initialization_prompt = skill_registry
            .prompt(crate::skills::INITIALIZE_PROJECT_SKILL)
            .ok_or_else(|| {
                color_eyre::eyre::eyre!("built-in initialize-project skill is unavailable")
            })?;
        let memory_model = resolve_memory_model(
            &provider_manager,
            config.memory.enabled,
            config.memory_model.as_deref(),
            &model,
        );
        let conversation = Arc::new(Mutex::new(Conversation::new_in(workspace.clone())));
        if let Some(saved) = &saved {
            let mut conv = conversation.lock().unwrap();
            conv.restore_items(crate::session::SessionManager::into_items(saved.clone()));
            conv.last_request_input_tokens = saved.last_request_input_tokens;
            // A suspended approval still owns its unresolved call and will resume it.
            if saved.headless_pending.is_none() {
                crate::tool_outcome::restore_unfinished_calls(&mut conv);
            }
            if let Some(note) =
                crate::tool_outcome::restored_workers_note(&saved.tasks, &saved.agents)
            {
                conv.add_meta("▸ System", note);
            }
        }
        let diagnostics_state = Arc::new(Mutex::new(DiagnosticsState::default()));
        let tasks = crate::tasks::TaskManager::default();
        if let Some(saved) = &saved {
            tasks.restore(&saved.tasks);
        }
        let local = LocalToolProvider::new(todo_store.clone(), security.clone())
            .with_diagnostics_state(diagnostics_state.clone())
            .with_tasks(tasks.clone())
            .with_memory_enabled(config.memory.enabled)
            .with_memory_context(Some(conversation.clone()));
        let classifier_model = args
            .classifier_model
            .as_deref()
            .or(config.classifier_model.as_deref())
            .unwrap_or(&model);
        let policy = PolicySpec::resolve(
            args.work_mode.unwrap_or(WorkMode::Auto),
            &provider_manager,
            classifier_model,
            config.classifier_top_logprobs,
            Arc::new(Mutex::new(HashSet::new())),
        )
        .ok_or_else(|| {
            color_eyre::eyre::eyre!("unknown classifier provider/model: {classifier_model}")
        })?;
        // Connect only after the mode and classifier are validated, so a
        // rejected run never spawns MCP server processes.
        let mcp_manager = match startup {
            RuntimeStartup::DiscoverAndConnect => {
                connect_mcp(&config.mcp_servers, &workspace).await
            }
            RuntimeStartup::ConfiguredOnly => None,
        };
        let mut base_providers: Vec<Arc<dyn ToolProvider>> = Vec::new();
        if let Some(session_id) = &session_id {
            base_providers.push(Arc::new(crate::peers::PeerSessionProvider::new(
                session_id.clone(),
                provider_manager.clone(),
            )));
        }
        let peers = session_id
            .as_ref()
            .map(|session_id| {
                peers::PeerRuntime::start(
                    session_id.clone(),
                    conversation.clone(),
                    client.clone(),
                    model_name.clone(),
                )
                .map_err(|error| color_eyre::eyre::eyre!(error))
            })
            .transpose()?;

        let tool_filter = crate::runner::ToolFilter {
            allowed: args.allowed_tools.clone(),
            disallowed: args.disallowed_tools.clone(),
        };
        let agents = crate::agents::AgentManager::default();
        if let Some(saved) = &saved {
            agents.restore(&saved.agents);
        }
        let child_runtime = crate::agents::AgentRuntime {
            tasks: tasks.clone(),
            events: tokio::sync::mpsc::unbounded_channel().0,
            provider_manager: Arc::new(provider_manager.clone()),
            client: client.clone(),
            model_name: model_name.clone(),
            model_str: model.clone(),
            todos: todo_store.clone(),
            security: security.clone(),
            mcp_manager: mcp_manager.clone(),
            policy: policy.clone(),
            soul: config.soul.clone(),
            coauthor: config.git_coauthor.clone(),
            vision_enabled: config.vision_enabled,
            thinking_level: args.thinking.unwrap_or_default(),
            memory_config: config.memory.clone(),
            memory_model: config.memory_model.clone(),
            skill_registry: skill_registry.clone(),
            skill_prompt: skill_prompt.clone(),
            approval_label: format!(
                "approved by {} mode (headless sub-agent)",
                args.work_mode.unwrap_or(WorkMode::Auto).label()
            ),
            checkpoint: None,
            conversation_history: None,
            tool_filter: tool_filter.clone(),
        };
        base_providers.push(Arc::new(AgentToolProvider::new(
            agents.clone(),
            child_runtime.clone(),
        )));

        let hooks: Vec<Arc<dyn crate::runner::hooks::TurnHook>> = if args.no_diagnostics {
            Vec::new()
        } else {
            crate::runner::hooks::standard_hooks(diagnostics_state.clone())
        };

        let compactor = Arc::new(compaction::Compactor::new(
            &config,
            &model,
            &provider_manager,
            args.thinking.unwrap_or_default(),
        ));
        let mcp_provider_index = mcp_manager.as_ref().map(|_| 2);
        let (mut runner, tool_providers) = AgentSpec {
            client,
            model_name,
            model_str: model.clone(),
            local,
            skills: skill_registry,
            mcp: mcp_manager,
            extra_providers: base_providers,
            policy,
            soul: config.soul,
            coauthor: config.git_coauthor,
            vision_enabled: config.vision_enabled,
            thinking_level: args.thinking.unwrap_or_default(),
            memory_model,
            hooks,
            stream_retrying: Arc::new(AtomicBool::new(false)),
            max_steps: args.max_steps,
        }
        .build_with_providers();
        let agent_provider_index = tool_providers.len() - 1;
        runner.team_inbox = Some((agents.clone(), None));
        let startup_warnings: Vec<_> = runner
            .set_tool_filter(tool_filter)
            .into_iter()
            .map(|pattern| format!("tool pattern '{pattern}' matches no available tools"))
            .collect();
        if matches!(startup, RuntimeStartup::DiscoverAndConnect) {
            for warning in &startup_warnings {
                eprintln!("warning: {warning}");
            }
        }

        Ok(Self {
            peers,
            compactor,
            runner,
            conversation,
            diagnostics_state,
            model,
            skill_prompt,
            initialization_prompt,
            agents: agents.clone(),
            memory_enabled: config.memory.enabled,
            todos: todo_store,
            tasks,
            activated_skills,
            provider_manager,
            startup_warnings,
            tool_state: RuntimeTools {
                tool_providers,
                child_runtime,
                agents: agents.clone(),
                agent_provider_index,
                mcp_provider_index,
            },
        })
    }

    pub(crate) fn install_mcp(&mut self, manager: Arc<crate::mcp::McpManager>) {
        self.runner.tools = self.tool_state.install_mcp(manager);
    }

    pub(crate) fn configure_children(
        &mut self,
        configure: impl FnOnce(&mut crate::agents::AgentRuntime),
    ) {
        self.runner.tools = self.tool_state.configure_children(configure);
    }
}

impl RuntimeTools {
    #[cfg(test)]
    pub(crate) fn child_runtime(&self) -> crate::agents::AgentRuntime {
        self.child_runtime.clone()
    }

    /// Attach a completed background connection at a model request boundary. Both
    /// the parent registry and subsequently spawned children see the same MCP.
    pub(crate) fn install_mcp(
        &mut self,
        manager: Arc<crate::mcp::McpManager>,
    ) -> Arc<crate::tools::provider::ToolRegistry> {
        self.child_runtime.mcp_manager = Some(manager.clone());
        let provider = Arc::new(crate::tools::provider::McpToolProvider::new(manager));
        if let Some(index) = self.mcp_provider_index {
            self.tool_providers[index] = provider;
        } else {
            self.mcp_provider_index = Some(self.tool_providers.len());
            self.tool_providers.push(provider);
        }
        self.configure_children(|_| {})
    }

    /// Keep future child agents synchronized with frontend model/policy changes.
    pub(crate) fn configure_children(
        &mut self,
        configure: impl FnOnce(&mut crate::agents::AgentRuntime),
    ) -> Arc<crate::tools::provider::ToolRegistry> {
        configure(&mut self.child_runtime);
        self.tool_providers[self.agent_provider_index] = Arc::new(AgentToolProvider::new(
            self.agents.clone(),
            self.child_runtime.clone(),
        ));
        Arc::new(crate::tools::provider::ToolRegistry::new(
            self.tool_providers.clone(),
        ))
    }
}

/// Startup errors never contaminate a frontend's structured stdout stream.
pub(crate) async fn connect_mcp(
    configs: &[crate::mcp::types::McpServerConfig],
    workspace: &Path,
) -> Option<Arc<crate::mcp::McpManager>> {
    if configs.is_empty() {
        return None;
    }
    let manager = crate::mcp::McpManager::from_config_with_updates(
        configs,
        &workspace.to_string_lossy(),
        |_, _| {},
    )
    .await;
    for error in &manager.startup_errors {
        eprintln!("warning: {error}");
    }
    Some(Arc::new(manager))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[tokio::test]
    async fn configured_startup_defers_mcp_and_attachment_updates_children() {
        let mut configuration = crate::config::programmer_config::ProgrammerConfig::default();
        configuration.providers.clear();
        configuration.providers.insert(
            "test".into(),
            crate::config::programmer_config::ProviderConfig {
                base_url: "http://127.0.0.1:1".into(),
                api_key: "unused".into(),
                models: Some(vec!["main".into()]),
                default_model: Some("main".into()),
            },
        );
        configuration.default_provider = "test".into();
        let (url, server) = crate::mcp::tests::spawn_mock_http_server().await;
        configuration.mcp_servers = vec![crate::mcp::types::McpServerConfig {
            name: "mock".into(),
            command: String::new(),
            args: Vec::new(),
            env: Default::default(),
            url: Some(url),
        }];
        let parsed =
            crate::cli::Args::try_parse_from(["programmer", "init", "--model", "test/main"])
                .unwrap();
        let Some(crate::cli::Command::Init(arguments)) = parsed.command else {
            panic!("expected init arguments");
        };
        let security = Arc::new(crate::security::SecurityHandle::new(Arc::new(
            crate::security::SecurityManager::standalone().unwrap(),
        )));
        let workspace = security.snapshot().workspace_path().to_path_buf();
        let mut runtime = RuntimeAssembly::build(
            &arguments.agent,
            configuration.clone(),
            security,
            None,
            None,
            RuntimeStartup::ConfiguredOnly,
            |_| {},
        )
        .await
        .unwrap();
        assert!(runtime.tool_state.child_runtime.mcp_manager.is_none());
        assert!(runtime.tool_state.mcp_provider_index.is_none());
        assert_eq!(runtime.conversation.lock().unwrap().workspace(), workspace);
        let manager = connect_mcp(&configuration.mcp_servers, &workspace)
            .await
            .unwrap();
        runtime.install_mcp(manager.clone());
        let provider_count = runtime.tool_state.tool_providers.len();
        runtime.install_mcp(manager.clone());
        assert_eq!(runtime.tool_state.tool_providers.len(), provider_count);
        assert!(Arc::ptr_eq(
            runtime
                .tool_state
                .child_runtime
                .mcp_manager
                .as_ref()
                .unwrap(),
            &manager
        ));
        assert!(
            runtime
                .runner
                .tools
                .tools()
                .into_iter()
                .any(|tool| matches!(
                    tool, async_openai::types::responses::Tool::Function(function)
                        if function.name == "mcp__mock__echo"
                ))
        );
        runtime.agents.shutdown().await.unwrap();
        server.abort();
    }
}
