// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-session assembly for ACP. No process-wide cwd or security installation.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, atomic::AtomicBool};

use agent_client_protocol::v1::schema as acp;
use color_eyre::eyre::{Result, eyre};

use crate::cancel::CancellationToken;
use crate::classifier::WorkMode;
use crate::config::programmer_config::ProgrammerConfig;
use crate::conversation::Conversation;
use crate::runner::assembly::{AgentSpec, PolicySpec};
use crate::runner::{AgentSurface, RunnerError, TurnResult, TurnRunner};
use crate::session::{SessionLock, SessionManager, SessionSnapshot};
use crate::tools::provider::LocalToolProvider;

pub(crate) struct AcpRuntime {
    pub(crate) conversation: Arc<Mutex<Conversation>>,
    pub(crate) skill_prompt: Option<String>,
    runner: TurnRunner,
    session: SavedSession,
    pub(crate) todos: Arc<Mutex<crate::todos::TodoList>>,
    tasks: crate::tasks::TaskManager,
    security: Arc<crate::security::SecurityHandle>,
    activated_skills: Vec<String>,
    mode: WorkMode,
    providers: crate::providers::ProviderManager,
    classifier_model: Option<String>,
    classifier_top_logprobs: u8,
    allow_yolo: bool,
    skills: crate::skills::SkillRegistry,
}

impl AcpRuntime {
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
        if id.is_some() {
            security.restore_snapshots(&session.snapshot.file_snapshots);
        }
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
        if mode == WorkMode::Yolo && !allow_yolo {
            return Err(eyre!("saved YOLO mode requires explicit authorization"));
        }
        let classifier_override = args
            .classifier_model
            .clone()
            .or(config.classifier_model.clone());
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
        let mut skills = crate::skills::SkillRegistry::load_for_workspace(&cwd);
        if id.is_some()
            && (session.snapshot.skill_selection_saved
                || !session.snapshot.activated_skills.is_empty())
        {
            skills.set_activated(&session.snapshot.activated_skills);
        }
        let skill_prompt = skills.catalog_prompt();
        let activated_skills = skills.activated_names().to_vec();
        let mut conversation = Conversation::new();
        conversation.initialize_workspace(cwd.clone());
        let conversation = Arc::new(Mutex::new(conversation));
        if id.is_some() {
            let mut conversation = conversation.lock().unwrap();
            conversation.restore_items(SessionManager::into_items(session.snapshot.clone()));
            conversation.last_request_input_tokens = session.snapshot.last_request_input_tokens;
            crate::tool_outcome::restore_unfinished_calls(&mut conversation);
            if let Some(note) = crate::tool_outcome::restored_workers_note(
                &session.snapshot.tasks,
                &session.snapshot.agents,
            ) {
                conversation.add_meta("▸ System", note);
            }
        }
        let todos = Arc::new(Mutex::new(crate::todos::TodoList {
            todos: session.snapshot.todos.clone(),
        }));
        let tasks = crate::tasks::TaskManager::default();
        tasks.restore(&session.snapshot.tasks);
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
            let manager = crate::mcp::McpManager::from_config_with_security(
                &config.mcp_servers,
                &cwd.to_string_lossy(),
                &security.snapshot(),
            )
            .await;
            if !servers.is_empty() && !manager.startup_errors.is_empty() {
                return Err(eyre!(
                    "MCP startup failed: {}",
                    manager.startup_errors.join("; ")
                ));
            }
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
            skills: skills.clone(),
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
            providers,
            classifier_model: classifier_override,
            classifier_top_logprobs: config.classifier_top_logprobs,
            allow_yolo,
            skills,
        };
        runtime.persist()?;
        Ok(runtime)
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
        let previous_policy = std::mem::replace(&mut self.runner.policy, policy.build());
        self.mode = mode;
        if let Err(error) = self.persist() {
            self.mode = previous_mode;
            self.runner.policy = previous_policy;
            return Err(error);
        }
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
        &self.runner.model_str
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
            self.runner.client.clone(),
            self.runner.model_name.clone(),
            self.runner.model_str.clone(),
        );
        let previous_policy = std::mem::replace(&mut self.runner.policy, policy.build());
        self.runner.client = client;
        self.runner.model_name = name;
        self.runner.model_str = model.to_owned();
        if let Err(error) = self.persist() {
            (
                self.runner.client,
                self.runner.model_name,
                self.runner.model_str,
            ) = previous;
            self.runner.policy = previous_policy;
            return Err(error);
        }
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
        assert!(serialized.contains(&format!("- Working directory: {}", workspace.0.display())));
        runtime.set_mode(WorkMode::Plan).unwrap();
        assert!(matches!(
            runtime.runner.policy,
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
