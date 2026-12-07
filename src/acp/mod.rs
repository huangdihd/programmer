// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! ACP owns the wire; the shared runner owns agent execution.
mod input;
mod runtime;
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
}

struct State {
    args: AcpArgs,
    configuration: ProgrammerConfig,
    sessions: Mutex<HashMap<SessionId, Arc<Session>>>,
    workers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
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
    });
    let new_state = state.clone();
    let prompt_state = state.clone();
    let cancel_state = state.clone();
    let result = Agent
        .v1()
        .on_receive_request(
            async |request: InitializeRequest, responder, _connection| {
                responder.respond(
                    InitializeResponse::new(
                        request
                            .protocol_version
                            .min(agent_client_protocol::schema::ProtocolVersion::V1),
                    )
                    .agent_capabilities(
                        AgentCapabilities::new()
                            .load_session(false)
                            .prompt_capabilities(
                                PromptCapabilities::new().image(true).embedded_context(true),
                            ),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, _connection| {
                let state = new_state.clone();
                let worker = tokio::spawn(async move {
                    let result = AcpRuntime::build(
                        request.cwd.clone(),
                        &state.args,
                        state.configuration.clone(),
                    )
                    .await;
                    match result {
                        Ok(runtime) => {
                            let id = SessionId::new(runtime.session_id().to_owned());
                            state.sessions.lock().unwrap().insert(
                                id.clone(),
                                Arc::new(Session {
                                    runtime: tokio::sync::Mutex::new(runtime),
                                    cwd: request.cwd,
                                    active: Mutex::new(None),
                                }),
                            );
                            let _ = responder.respond(NewSessionResponse::new(id));
                        }
                        Err(error) => {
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
                let plan =
                    prompt_state.args.agent.work_mode == Some(crate::classifier::WorkMode::Plan);
                let worker = tokio::spawn(async move {
                    let mut runtime = session.runtime.lock().await;
                    let result = input::append_prompt(
                        &mut runtime.conversation.lock().unwrap(),
                        request.prompt,
                    );
                    if let Err(error) = result {
                        *session.active.lock().unwrap() = None;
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
                    .with_skill_prompt(runtime.skill_prompt.clone())
                    .with_plan(plan);
                    let bridge_cancel = cancel.clone();
                    let bridge = tokio::spawn(async move {
                        while let Some(message) = receiver.recv().await {
                            match message {
                                SurfaceMessage::Notification(notification) => {
                                    if connection.send_notification(notification).is_err() {
                                        bridge_cancel.cancel();
                                    }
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
    for session in state.sessions.lock().unwrap().values() {
        if let Some(cancel) = session.active.lock().unwrap().as_ref() {
            cancel.cancel();
        }
    }
    let workers = std::mem::take(&mut *state.workers.lock().unwrap());
    for worker in workers {
        let _ = worker.await;
    }
    let sessions: Vec<_> = state.sessions.lock().unwrap().values().cloned().collect();
    for session in sessions {
        let mut runtime = session.runtime.lock().await;
        runtime
            .shutdown()
            .await
            .map_err(|error| Error::internal_error().data(error.to_string()))?;
        runtime
            .persist()
            .map_err(|error| Error::internal_error().data(error.to_string()))?;
    }
    result
}

#[cfg(test)]
mod tests;
