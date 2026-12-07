// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! ACP owns the wire; the shared runner owns agent execution.
mod input;
mod runtime;
mod status;
mod surface;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::cancel::CancellationToken;
use crate::cli::AcpArgs;
use crate::config::programmer_config::ProgrammerConfig;
use agent_client_protocol::v1::schema::*;
use agent_client_protocol::{Agent, ConnectTo, Error};
use runtime::AcpRuntime;
use surface::{AcpSurface, SurfaceMessage};

struct Session {
    runtime: tokio::sync::Mutex<AcpRuntime>,
    cwd: PathBuf,
    active: Mutex<Option<CancellationToken>>,
    idle: tokio::sync::Notify,
    status_cancel: CancellationToken,
}

struct State {
    args: AcpArgs,
    configuration: ProgrammerConfig,
    sessions: Mutex<HashMap<SessionId, Arc<Session>>>,
    workers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    elicitation: std::sync::atomic::AtomicBool,
    shutdown: CancellationToken,
}

impl State {
    fn session(&self, id: &SessionId) -> Result<Arc<Session>, Error> {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| Error::invalid_params().data("unknown session"))
    }
}

impl Drop for State {
    fn drop(&mut self) {
        for session in self.sessions.lock().unwrap().values() {
            session.status_cancel.cancel();
            if let Some(cancel) = session.active.lock().unwrap().as_ref() {
                cancel.cancel();
            }
        }
    }
}

pub(crate) async fn run(args: AcpArgs) -> color_eyre::Result<()> {
    let (configuration, _) = crate::load_config_from(args.agent.config.as_deref())?;
    serve(args, configuration, agent_client_protocol::Stdio::new()).await?;
    Ok(())
}

async fn serve(
    args: AcpArgs,
    configuration: ProgrammerConfig,
    transport: impl ConnectTo<Agent>,
) -> Result<(), Error> {
    let state = Arc::new(State {
        args,
        configuration,
        sessions: Mutex::new(HashMap::new()),
        workers: Mutex::new(Vec::new()),
        elicitation: std::sync::atomic::AtomicBool::new(false),
        shutdown: CancellationToken::new(),
    });
    let initialize_state = state.clone();
    let new_state = state.clone();
    let load_state = state.clone();
    let mode_state = state.clone();
    let model_state = state.clone();
    let prompt_state = state.clone();
    let cancel_state = state.clone();
    let close_state = state.clone();
    let result = Agent
        .v1()
        .on_receive_request(
            async move |request: InitializeRequest, responder, connection| {
                initialize_state.elicitation.store(
                    request
                        .client_capabilities
                        .elicitation
                        .as_ref()
                        .is_some_and(|capabilities| capabilities.form.is_some()),
                    std::sync::atomic::Ordering::Relaxed,
                );
                responder.respond(
                    InitializeResponse::new(
                        request
                            .protocol_version
                            .min(agent_client_protocol::schema::ProtocolVersion::V1),
                    )
                    .meta(status::advertisement())
                    .agent_capabilities(
                        AgentCapabilities::new()
                            .load_session(true)
                            .session_capabilities(
                                SessionCapabilities::new().close(SessionCloseCapabilities::new()),
                            )
                            .mcp_capabilities(McpCapabilities::new().http(true).sse(false))
                            .prompt_capabilities(
                                PromptCapabilities::new().image(true).embedded_context(true),
                            ),
                    ),
                )?;
                status::StatusNotification::new(None, "acp", "info", "ACP connection initialized.")
                    .send(&connection)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, connection| {
                let state = new_state.clone();
                let worker = tokio::spawn(async move {
                    let result = AcpRuntime::build_with_servers(
                        request.cwd.clone(),
                        &state.args,
                        state.configuration.clone(),
                        &request.mcp_servers,
                    )
                    .await;
                    match result {
                        Ok(runtime) => {
                            let id = SessionId::new(runtime.session_id().to_owned());
                            let response = NewSessionResponse::new(id.clone())
                                .modes(runtime.modes())
                                .config_options(runtime.config_options());
                            let notification = SessionNotification::new(
                                id.clone(),
                                SessionUpdate::AvailableCommandsUpdate(
                                    AvailableCommandsUpdate::new(runtime.commands()),
                                ),
                            );
                            if connection.send_notification(notification).is_err() {
                                let _ = runtime.shutdown().await;
                                return;
                            }
                            let status_cancel = spawn_background_status(
                                &state,
                                &runtime,
                                id.clone(),
                                connection.clone(),
                            );
                            let configuration = runtime.discovery_configuration();
                            let session = Arc::new(Session {
                                runtime: tokio::sync::Mutex::new(runtime),
                                cwd: request.cwd,
                                active: Mutex::new(None),
                                idle: tokio::sync::Notify::new(),
                                status_cancel,
                            });
                            state
                                .sessions
                                .lock()
                                .unwrap()
                                .insert(id.clone(), session.clone());
                            let _ = responder.respond(response);
                            let discovery = tokio::spawn(async move {
                                let providers =
                                    crate::providers::ProviderManager::new(&configuration).await;
                                for error in &providers.startup_errors {
                                    let _ = status::StatusNotification::new(
                                        Some(id.clone()),
                                        "models",
                                        "warning",
                                        error,
                                    )
                                    .send(&connection);
                                }
                                let mut runtime = session.runtime.lock().await;
                                runtime.apply_discovery(providers);
                                let _ = connection.send_notification(SessionNotification::new(
                                    id,
                                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
                                        runtime.config_options(),
                                    )),
                                ));
                            });
                            state.workers.lock().unwrap().push(discovery);
                        }
                        Err(error) => {
                            let _ = status::StatusNotification::new(
                                None,
                                "session",
                                "error",
                                error.to_string(),
                            )
                            .send(&connection);
                            let _ = responder.respond_with_error(
                                Error::internal_error().data(error.to_string()),
                            );
                        }
                    }
                });
                new_state.workers.lock().unwrap().push(worker);
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: LoadSessionRequest, responder, connection| {
                let state = load_state.clone();
                let worker = tokio::spawn(async move {
                    if state
                        .sessions
                        .lock()
                        .unwrap()
                        .contains_key(&request.session_id)
                    {
                        let _ = responder.respond_with_error(
                            Error::invalid_request().data("session is already loaded"),
                        );
                        return;
                    }
                    let result = AcpRuntime::load(
                        request.cwd.clone(),
                        &state.args,
                        state.configuration.clone(),
                        request.session_id.0.as_ref(),
                        &request.mcp_servers,
                    )
                    .await;
                    let runtime = match result {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            let _ = status::StatusNotification::new(
                                Some(request.session_id.clone()),
                                "session",
                                "error",
                                error.to_string(),
                            )
                            .send(&connection);
                            let _ = responder.respond_with_error(
                                Error::invalid_params().data(error.to_string()),
                            );
                            return;
                        }
                    };
                    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                    let surface = AcpSurface::new(
                        request.session_id.clone(),
                        sender,
                        CancellationToken::new(),
                        runtime.conversation.clone(),
                        request.cwd.clone(),
                    )
                    .with_todos(runtime.todos.clone());
                    surface.replay_history();
                    surface.publish_plan();
                    drop(surface);
                    while let Some(SurfaceMessage::Notification(notification)) =
                        receiver.recv().await
                    {
                        if connection.send_notification(notification).is_err() {
                            let _ = runtime.shutdown().await;
                            return;
                        }
                    }
                    let notification = SessionNotification::new(
                        request.session_id.clone(),
                        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
                            runtime.commands(),
                        )),
                    );
                    if connection.send_notification(notification).is_err() {
                        let _ = runtime.shutdown().await;
                        return;
                    }
                    let response = LoadSessionResponse::new()
                        .modes(runtime.modes())
                        .config_options(runtime.config_options());
                    let status_cancel = spawn_background_status(
                        &state,
                        &runtime,
                        request.session_id.clone(),
                        connection.clone(),
                    );
                    let configuration = runtime.discovery_configuration();
                    let session = Arc::new(Session {
                        runtime: tokio::sync::Mutex::new(runtime),
                        cwd: request.cwd,
                        active: Mutex::new(None),
                        idle: tokio::sync::Notify::new(),
                        status_cancel,
                    });
                    state
                        .sessions
                        .lock()
                        .unwrap()
                        .insert(request.session_id.clone(), session.clone());
                    let _ = responder.respond(response);
                    let discovery = tokio::spawn(async move {
                        let providers =
                            crate::providers::ProviderManager::new(&configuration).await;
                        for error in &providers.startup_errors {
                            let _ = status::StatusNotification::new(
                                Some(request.session_id.clone()),
                                "models",
                                "warning",
                                error,
                            )
                            .send(&connection);
                        }
                        let mut runtime = session.runtime.lock().await;
                        runtime.apply_discovery(providers);
                        let _ = connection.send_notification(SessionNotification::new(
                            request.session_id,
                            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
                                runtime.config_options(),
                            )),
                        ));
                    });
                    state.workers.lock().unwrap().push(discovery);
                });
                load_state.workers.lock().unwrap().push(worker);
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionModeRequest, responder, connection| {
                let session = match mode_state.session(&request.session_id) {
                    Ok(session) => session,
                    Err(error) => return responder.respond_with_error(error),
                };
                let Ok(mut runtime) = session.runtime.try_lock() else {
                    return responder
                        .respond_with_error(Error::invalid_request().data("session is busy"));
                };
                if session.active.lock().unwrap().is_some() {
                    return responder
                        .respond_with_error(Error::invalid_request().data("session is busy"));
                }
                let mode = match request.mode_id.0.as_ref() {
                    "manual" => crate::classifier::WorkMode::Manual,
                    "auto" => crate::classifier::WorkMode::Auto,
                    "plan" => crate::classifier::WorkMode::Plan,
                    "yolo" => crate::classifier::WorkMode::Yolo,
                    _ => {
                        return responder
                            .respond_with_error(Error::invalid_params().data("unknown mode"));
                    }
                };
                if let Err(error) = runtime.set_mode(mode) {
                    return responder
                        .respond_with_error(Error::invalid_params().data(error.to_string()));
                }
                connection.send_notification(SessionNotification::new(
                    request.session_id,
                    SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(request.mode_id)),
                ))?;
                responder.respond(SetSessionModeResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, connection| {
                let session = match model_state.session(&request.session_id) {
                    Ok(session) => session,
                    Err(error) => return responder.respond_with_error(error),
                };
                let Ok(mut runtime) = session.runtime.try_lock() else {
                    return responder
                        .respond_with_error(Error::invalid_request().data("session is busy"));
                };
                if session.active.lock().unwrap().is_some() {
                    return responder
                        .respond_with_error(Error::invalid_request().data("session is busy"));
                }
                let SessionConfigOptionValue::ValueId { value } = request.value else {
                    return responder.respond_with_error(
                        Error::invalid_params().data("model must be a select value"),
                    );
                };
                if request.config_id.0.as_ref() != "model" {
                    return responder.respond_with_error(
                        Error::invalid_params().data("unknown configuration option"),
                    );
                }
                if let Err(error) = runtime.set_model(value.0.as_ref()) {
                    return responder
                        .respond_with_error(Error::invalid_params().data(error.to_string()));
                }
                let options = runtime.config_options();
                connection.send_notification(SessionNotification::new(
                    request.session_id,
                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(options.clone())),
                ))?;
                responder.respond(SetSessionConfigOptionResponse::new(options))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, connection| {
                let session = match prompt_state.session(&request.session_id) {
                    Ok(session) => session,
                    Err(error) => return responder.respond_with_error(error),
                };
                let cancel = CancellationToken::new();
                {
                    let mut active = session.active.lock().unwrap();
                    if active.is_some() {
                        return responder.respond_with_error(
                            Error::invalid_request().data("session already has an active prompt"),
                        );
                    }
                    *active = Some(cancel.clone());
                }
                let timeout = prompt_state.args.agent.timeout;
                let elicitation = prompt_state
                    .elicitation
                    .load(std::sync::atomic::Ordering::Relaxed);
                let worker = tokio::spawn(async move {
                    let mut runtime = session.runtime.lock().await;
                    let result = expand_prompt(&runtime, request.prompt).and_then(|prompt| {
                        input::append_prompt(&mut runtime.conversation.lock().unwrap(), prompt)
                    });
                    if let Err(error) = result {
                        *session.active.lock().unwrap() = None;
                        session.idle.notify_one();
                        let _ = responder
                            .respond_with_error(Error::invalid_params().data(error.to_string()));
                        return;
                    }
                    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                    let surface = AcpSurface::new(
                        request.session_id,
                        sender,
                        cancel.clone(),
                        runtime.conversation.clone(),
                        session.cwd.clone(),
                    )
                    .with_compactor(runtime.compactor.clone())
                    .with_elicitation(elicitation)
                    .with_skill_prompt(runtime.skill_prompt.clone())
                    .with_plan(runtime.mode() == crate::classifier::WorkMode::Plan)
                    .with_todos(runtime.todos.clone());
                    let bridge_cancel = cancel.clone();
                    let bridge = tokio::spawn(async move {
                        while let Some(message) = receiver.recv().await {
                            match message {
                                SurfaceMessage::Notification(notification) => {
                                    if connection.send_notification(notification).is_err() {
                                        bridge_cancel.cancel();
                                    }
                                }
                                SurfaceMessage::Status(status) => {
                                    if status.send(&connection).is_err() {
                                        bridge_cancel.cancel();
                                    }
                                }
                                SurfaceMessage::Elicitation { request, response } => {
                                    let connection = connection.clone();
                                    let cancel = bridge_cancel.clone();
                                    tokio::spawn(async move {
                                        if let Some(Ok(answer)) = cancel
                                            .wait_or(connection.send_request(request).block_task())
                                            .await
                                        {
                                            let _ = response.send(answer);
                                        }
                                    });
                                }
                                SurfaceMessage::Permission { request, response } => {
                                    let connection = connection.clone();
                                    let cancel = bridge_cancel.clone();
                                    tokio::spawn(async move {
                                        if let Some(Ok(answer)) = cancel
                                            .wait_or(connection.send_request(request).block_task())
                                            .await
                                        {
                                            let _ = response.send(answer);
                                        }
                                    });
                                }
                            }
                        }
                    });
                    let timer = timeout.map(|seconds| {
                        let cancel = cancel.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
                            cancel.cancel();
                        })
                    });
                    let outcome = runtime.run(&surface, cancel.clone()).await;
                    if let Some(timer) = timer {
                        timer.abort();
                    }
                    surface.flush();
                    drop(surface);
                    let _ = bridge.await;
                    let saved = runtime.persist();
                    *session.active.lock().unwrap() = None;
                    session.idle.notify_one();
                    let response = match outcome {
                        _ if cancel.is_cancelled() => Ok(StopReason::Cancelled),
                        Ok(_) => Ok(StopReason::EndTurn),
                        Err(crate::runner::RunnerError::Cancelled) => Ok(StopReason::Cancelled),
                        Err(crate::runner::RunnerError::StepLimit { .. }) => {
                            Ok(StopReason::MaxTurnRequests)
                        }
                        Err(error) => Err(Error::internal_error().data(error.to_string())),
                    };
                    let response = saved
                        .map_err(|error| Error::internal_error().data(error.to_string()))
                        .and(response);
                    match response {
                        Ok(reason) => {
                            let _ = responder.respond(PromptResponse::new(reason));
                        }
                        Err(error) => {
                            let _ = responder.respond_with_error(error);
                        }
                    }
                });
                prompt_state.workers.lock().unwrap().push(worker);
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: CloseSessionRequest, responder, connection| {
                let session = close_state
                    .sessions
                    .lock()
                    .unwrap()
                    .remove(&request.session_id);
                let Some(session) = session else {
                    return responder
                        .respond_with_error(Error::invalid_params().data("unknown session"));
                };
                if let Some(cancel) = session.active.lock().unwrap().as_ref() {
                    cancel.cancel();
                }
                session.status_cancel.cancel();
                let worker = tokio::spawn(async move {
                    // A prompt reserves `active` before its worker acquires the runtime.
                    // Wait for that reservation too, not just the runtime mutex.
                    loop {
                        let idle = session.idle.notified();
                        if session.active.lock().unwrap().is_none() {
                            break;
                        }
                        idle.await;
                    }
                    let result = {
                        let mut runtime = session.runtime.lock().await;
                        let shutdown = runtime.shutdown().await;
                        for notice in runtime.background_status().drain_statuses() {
                            let _ = status::StatusNotification::new(
                                Some(request.session_id.clone()),
                                notice.source,
                                notice.level,
                                notice.message,
                            )
                            .send(&connection);
                        }
                        let saved = runtime.persist();
                        shutdown.and(saved)
                    };
                    drop(session);
                    match result {
                        Ok(()) => {
                            let _ = responder.respond(CloseSessionResponse::new());
                        }
                        Err(error) => {
                            let _ = responder.respond_with_error(
                                Error::internal_error().data(error.to_string()),
                            );
                        }
                    }
                });
                close_state.workers.lock().unwrap().push(worker);
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |request: CancelNotification, _connection| {
                if let Ok(session) = cancel_state.session(&request.session_id)
                    && let Some(cancel) = session.active.lock().unwrap().as_ref()
                {
                    cancel.cancel();
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(transport)
        .await;
    state.shutdown.cancel();
    for session in state.sessions.lock().unwrap().values() {
        session.status_cancel.cancel();
        if let Some(cancel) = session.active.lock().unwrap().as_ref() {
            cancel.cancel();
        }
    }
    // Session creation can register discovery work while shutdown joins it.
    loop {
        let workers = std::mem::take(&mut *state.workers.lock().unwrap());
        if workers.is_empty() {
            break;
        }
        for worker in workers {
            let _ = worker.await;
        }
    }
    let sessions: Vec<_> = state.sessions.lock().unwrap().values().cloned().collect();
    let mut cleanup_error = None;
    for session in sessions {
        let mut runtime = session.runtime.lock().await;
        if let Err(error) = runtime.shutdown().await {
            cleanup_error.get_or_insert_with(|| Error::internal_error().data(error.to_string()));
        }
        if let Err(error) = runtime.persist() {
            cleanup_error.get_or_insert_with(|| Error::internal_error().data(error.to_string()));
        }
        for notice in runtime.background_status().drain_statuses() {
            status::StatusNotification::new(
                Some(SessionId::new(runtime.session_id().to_owned())),
                notice.source,
                notice.level,
                notice.message,
            )
            .log();
        }
    }
    result.and(cleanup_error.map_or(Ok(()), Err))
}

fn spawn_background_status(
    state: &State,
    runtime: &AcpRuntime,
    session_id: SessionId,
    connection: agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
) -> CancellationToken {
    let background = runtime.background_status();
    let shutdown = state.shutdown.clone();
    let cancel = CancellationToken::new();
    let worker_cancel = cancel.clone();
    let worker = tokio::spawn(async move {
        loop {
            if worker_cancel.is_cancelled() || shutdown.is_cancelled() {
                break;
            }
            let mut disconnected = false;
            for notice in background.drain_statuses() {
                let status = status::StatusNotification::new(
                    Some(session_id.clone()),
                    notice.source,
                    notice.level,
                    notice.message,
                );
                if disconnected {
                    status.log();
                } else {
                    disconnected = status.send(&connection).is_err();
                }
            }
            if disconnected {
                return;
            }
            if worker_cancel
                .wait_or(tokio::time::sleep(std::time::Duration::from_millis(50)))
                .await
                .is_none()
            {
                break;
            }
        }
    });
    state.workers.lock().unwrap().push(worker);
    cancel
}

fn expand_prompt(
    runtime: &AcpRuntime,
    mut prompt: Vec<ContentBlock>,
) -> Result<Vec<ContentBlock>, String> {
    if let Some(ContentBlock::Text(text)) = prompt.first_mut()
        && let Some(expanded) = runtime
            .expand_command(&text.text)
            .map_err(|error| error.to_string())?
    {
        text.text = expanded;
    }
    Ok(prompt)
}

#[cfg(test)]
mod tests;
