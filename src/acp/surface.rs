//! Translate runner progress into ACP without coupling the runner to its transport.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema as acp;
use async_openai::types::responses::{
    FunctionCallOutput, FunctionToolCall, OutputItem, ResponseStreamEvent,
};
use tokio::sync::{mpsc, oneshot};

use crate::cancel::CancellationToken;
use crate::conversation::Conversation;
use crate::response::message_item::MessageItem;
use crate::runner::RunnerEvent;
use crate::runner::surface::{AgentSurface, ReviewDecision, interrupted_review};
use crate::tool_outcome::CallInterruption;

/// Drain alongside the ACP connection. Dropping a permission reply
/// fails closed; the runner never interprets transport failure as consent.
pub(super) enum SurfaceMessage {
    Notification(acp::SessionNotification),
    Permission {
        request: acp::RequestPermissionRequest,
        response: oneshot::Sender<acp::RequestPermissionResponse>,
    },
}

#[derive(Default)]
struct SurfaceState {
    calls: HashSet<String>,
    results: HashSet<String>,
    streamed_text: bool,
}

pub(super) struct AcpSurface {
    session_id: acp::SessionId,
    sender: mpsc::UnboundedSender<SurfaceMessage>,
    cancel: CancellationToken,
    conversation: Arc<Mutex<Conversation>>,
    working_directory: PathBuf,
    state: Mutex<SurfaceState>,
    skill_prompt: Option<String>,
    plan: bool,
}

impl AcpSurface {
    pub(super) fn new(
        session_id: acp::SessionId,
        sender: mpsc::UnboundedSender<SurfaceMessage>,
        cancel: CancellationToken,
        conversation: Arc<Mutex<Conversation>>,
        working_directory: PathBuf,
    ) -> Self {
        // Existing history belongs to earlier prompts and must not be replayed.
        let mut state = SurfaceState::default();
        for item in conversation.lock().unwrap().items() {
            match item {
                MessageItem::Output(OutputItem::FunctionCall(call)) => {
                    state.calls.insert(call.call_id.clone());
                }
                MessageItem::ToolOutput { output, .. } => {
                    state.results.insert(output.call_id.clone());
                }
                _ => {}
            }
        }
        Self {
            session_id,
            sender,
            cancel,
            conversation,
            working_directory,
            state: Mutex::new(state),
            skill_prompt: None,
            plan: false,
        }
    }

    pub(super) fn with_skill_prompt(mut self, skill_prompt: Option<String>) -> Self {
        self.skill_prompt = skill_prompt;
        self
    }

    pub(super) fn with_plan(mut self, plan: bool) -> Self {
        self.plan = plan;
        self
    }

    /// Publish a full-file diff supplied by an authorized tool observer. The
    /// adapter never reads the filesystem to reconstruct private file contents.
    #[allow(dead_code)]
    pub(super) fn publish_diff(
        &self,
        call_id: &str,
        path: PathBuf,
        old_text: Option<String>,
        new_text: String,
    ) {
        let path = if path.is_absolute() {
            path
        } else {
            self.working_directory.join(path)
        };
        let fields = acp::ToolCallUpdateFields::new()
            .locations(vec![acp::ToolCallLocation::new(path.clone())])
            .content(vec![
                acp::Diff::new(path, new_text).old_text(old_text).into(),
            ]);
        self.notify(acp::SessionUpdate::ToolCallUpdate(
            acp::ToolCallUpdate::new(call_id.to_owned(), fields),
        ));
    }

    fn notify(&self, update: acp::SessionUpdate) {
        if self
            .sender
            .send(SurfaceMessage::Notification(acp::SessionNotification::new(
                self.session_id.clone(),
                update,
            )))
            .is_err()
        {
            self.cancel.cancel();
        }
    }

    fn text(&self, text: &str, thought: bool) {
        if text.is_empty() {
            return;
        }
        let chunk = acp::ContentChunk::new(acp::ContentBlock::from(text.to_owned()));
        self.notify(if thought {
            acp::SessionUpdate::AgentThoughtChunk(chunk)
        } else {
            acp::SessionUpdate::AgentMessageChunk(chunk)
        });
    }

    fn tool_call(&self, call: &FunctionToolCall) -> acp::ToolCall {
        let arguments = serde_json::from_str::<serde_json::Value>(&call.arguments).ok();
        let kind = match call.name.as_str() {
            "read_file" | "read_image" => acp::ToolKind::Read,
            "edit_file" | "write_file" => acp::ToolKind::Edit,
            "grep" | "blob" => acp::ToolKind::Search,
            "command" | "task" => acp::ToolKind::Execute,
            "fetch" => acp::ToolKind::Fetch,
            _ => acp::ToolKind::Other,
        };
        let locations = arguments
            .as_ref()
            .and_then(|arguments| arguments.get("path"))
            .and_then(|path| path.as_str())
            .map(|path| {
                let path = PathBuf::from(path);
                let path = if path.is_absolute() {
                    path
                } else {
                    self.working_directory.join(path)
                };
                vec![acp::ToolCallLocation::new(path)]
            })
            .unwrap_or_default();
        // Replacement snippets are not complete file contents. Do not invent an
        // ACP Diff from edit_file arguments or read files outside tool security.
        acp::ToolCall::new(call.call_id.clone(), call.name.clone())
            .kind(kind)
            .status(acp::ToolCallStatus::Pending)
            .raw_input(arguments)
            .locations(locations)
    }

    /// Call after run_turn even on error/cancellation, before replying to prompt.
    /// The runner can append synthetic interrupted outputs without a safe point.
    pub(super) fn flush(&self) {
        let conversation = self.conversation.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        for item in conversation.items() {
            match item {
                MessageItem::Output(OutputItem::FunctionCall(call))
                    if state.calls.insert(call.call_id.clone()) =>
                {
                    self.notify(acp::SessionUpdate::ToolCall(self.tool_call(call)));
                }
                MessageItem::ToolOutput { output, failed, .. }
                    if state.results.insert(output.call_id.clone()) =>
                {
                    let mut fields = acp::ToolCallUpdateFields::new().status(if *failed {
                        acp::ToolCallStatus::Failed
                    } else {
                        acp::ToolCallStatus::Completed
                    });
                    if let FunctionCallOutput::Text(text) = &output.output {
                        fields = fields.content(vec![acp::ToolCallContent::from(
                            acp::ContentBlock::from(text.clone()),
                        )]);
                    }
                    if let Ok(value) = serde_json::to_value(&output.output) {
                        fields = fields.raw_output(value);
                    }
                    self.notify(acp::SessionUpdate::ToolCallUpdate(
                        acp::ToolCallUpdate::new(output.call_id.clone(), fields),
                    ));
                }
                _ => {}
            }
        }
    }
}

#[async_trait::async_trait]
impl AgentSurface for AcpSurface {
    fn plan_prompt(&self) -> Option<&str> {
        self.plan.then_some(crate::prompts::PLAN_PLANNING_PROMPT)
    }

    fn on_event(&self, event: RunnerEvent<'_>) {
        match event {
            RunnerEvent::StreamChunk(event) => match *event {
                ResponseStreamEvent::ResponseCreated(_) => {
                    self.state.lock().unwrap().streamed_text = false
                }
                ResponseStreamEvent::ResponseOutputTextDelta(event) => {
                    self.state.lock().unwrap().streamed_text = true;
                    self.text(&event.delta, false);
                }
                ResponseStreamEvent::ResponseRefusalDelta(event) => {
                    self.state.lock().unwrap().streamed_text = true;
                    self.text(&event.delta, false);
                }
                ResponseStreamEvent::ResponseReasoningSummaryTextDelta(event) => {
                    self.text(&event.delta, true)
                }
                ResponseStreamEvent::ResponseReasoningTextDelta(event) => {
                    self.text(&event.delta, true)
                }
                _ => {}
            },
            RunnerEvent::Assistant(text) => {
                let streamed = self.state.lock().unwrap().streamed_text;
                if !streamed {
                    self.text(text, false);
                }
            }
            RunnerEvent::ResponseCommitted
            | RunnerEvent::ResponseAborted { .. }
            | RunnerEvent::UsageSafePoint { .. } => self.flush(),
            RunnerEvent::Notice(text) => self.text(&format!("\n[Programmer] {text}\n"), false),
            _ => {}
        }
    }

    async fn review(
        &self,
        call: &FunctionToolCall,
        reason: &str,
        _position: (usize, usize),
    ) -> ReviewDecision {
        if self.cancel.is_cancelled() {
            return interrupted_review(call, CallInterruption::NotStartedCancelled);
        }
        let tool = self.tool_call(call);
        if self
            .state
            .lock()
            .unwrap()
            .calls
            .insert(call.call_id.clone())
        {
            self.notify(acp::SessionUpdate::ToolCall(tool.clone()));
        }
        let fields = acp::ToolCallUpdateFields::new()
            .title(format!("{}: {reason}", call.name))
            .kind(tool.kind)
            .status(acp::ToolCallStatus::Pending)
            .locations(tool.locations)
            .raw_input(tool.raw_input);
        let request = acp::RequestPermissionRequest::new(
            self.session_id.clone(),
            acp::ToolCallUpdate::new(call.call_id.clone(), fields),
            vec![
                acp::PermissionOption::new(
                    "allow_once",
                    "Allow once",
                    acp::PermissionOptionKind::AllowOnce,
                ),
                acp::PermissionOption::new(
                    "reject_once",
                    "Reject",
                    acp::PermissionOptionKind::RejectOnce,
                ),
            ],
        );
        let (response, receiver) = oneshot::channel();
        if self
            .sender
            .send(SurfaceMessage::Permission { request, response })
            .is_err()
        {
            self.cancel.cancel();
            return interrupted_review(call, CallInterruption::ApplicationClosed);
        }
        let response = tokio::select! {
            biased;
            _ = self.cancel.wait() => return interrupted_review(call, CallInterruption::NotStartedCancelled),
            response = receiver => response,
        };
        if self.cancel.is_cancelled() {
            return interrupted_review(call, CallInterruption::NotStartedCancelled);
        }
        match response.map(|response| response.outcome) {
            Ok(acp::RequestPermissionOutcome::Selected(selected))
                if selected.option_id.0.as_ref() == "allow_once" =>
            {
                ReviewDecision::Approve
            }
            Ok(acp::RequestPermissionOutcome::Cancelled) => {
                self.cancel.cancel();
                interrupted_review(call, CallInterruption::NotStartedCancelled)
            }
            Err(_) => {
                self.cancel.cancel();
                interrupted_review(call, CallInterruption::ApplicationClosed)
            }
            Ok(outcome) => {
                let message = if matches!(outcome, acp::RequestPermissionOutcome::Selected(ref selected) if selected.option_id.0.as_ref() == "reject_once")
                {
                    "Not run: the user rejected this tool call."
                } else {
                    "Not run: the client returned an unrecognized permission decision."
                };
                ReviewDecision::Deny {
                    output: crate::tools::make_tool_output_for_call(call, Err(message.into())),
                }
            }
        }
    }

    fn skill_prompt(&self) -> Option<String> {
        self.skill_prompt.clone()
    }

    fn approval_label(&self) -> String {
        "auto-approved (ACP)".into()
    }
    fn approval_unavailable_context(&self) -> &'static str {
        "ACP client"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (AcpSurface, mpsc::UnboundedReceiver<SurfaceMessage>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let surface = AcpSurface::new(
            acp::SessionId::new("test"),
            sender,
            CancellationToken::new(),
            Arc::new(Mutex::new(Conversation::new())),
            PathBuf::from("/project"),
        );
        (surface, receiver)
    }

    fn call() -> FunctionToolCall {
        serde_json::from_value(serde_json::json!({
            "type": "function_call", "call_id": "call-1", "name": "edit_file",
            "arguments": "{\"path\":\"file.rs\",\"old_string\":\"a\",\"new_string\":\"b\"}"
        }))
        .unwrap()
    }

    #[test]
    fn tool_locations_are_absolute_and_fragments_are_not_file_diffs() {
        let (surface, _) = setup();
        let tool = surface.tool_call(&call());
        assert_eq!(tool.locations[0].path, PathBuf::from("/project/file.rs"));
        assert_eq!(tool.kind, acp::ToolKind::Edit);
        assert!(tool.content.is_empty());
    }

    #[test]
    fn chunks_distinguish_thought_and_text() {
        let (surface, mut receiver) = setup();
        surface.text("thinking", true);
        surface.text("answer", false);
        let SurfaceMessage::Notification(thought) = receiver.try_recv().unwrap() else {
            panic!()
        };
        let SurfaceMessage::Notification(text) = receiver.try_recv().unwrap() else {
            panic!()
        };
        assert!(matches!(
            thought.update,
            acp::SessionUpdate::AgentThoughtChunk(_)
        ));
        assert!(matches!(
            text.update,
            acp::SessionUpdate::AgentMessageChunk(_)
        ));
    }

    #[tokio::test]
    async fn permission_only_accepts_the_offered_allow_option() {
        for (option, approved) in [
            ("allow_once", true),
            ("reject_once", false),
            ("allow_always", false),
        ] {
            let (surface, mut receiver) = setup();
            let call = call();
            let client = async {
                while let Some(message) = receiver.recv().await {
                    if let SurfaceMessage::Permission { response, .. } = message {
                        response
                            .send(acp::RequestPermissionResponse::new(
                                acp::RequestPermissionOutcome::Selected(
                                    acp::SelectedPermissionOutcome::new(option),
                                ),
                            ))
                            .unwrap();
                        break;
                    }
                }
            };
            let (decision, ()) =
                tokio::join!(surface.review(&call, "needs approval", (1, 1)), client);
            assert_eq!(matches!(decision, ReviewDecision::Approve), approved);
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_pending_permission() {
        let (surface, mut receiver) = setup();
        let call = call();
        let client = async {
            while let Some(message) = receiver.recv().await {
                if let SurfaceMessage::Permission { response, .. } = message {
                    surface.cancel.cancel();
                    // Keep the response alive until cancellation is signalled.
                    drop(response);
                    break;
                }
            }
        };
        let (decision, ()) = tokio::join!(surface.review(&call, "needs approval", (1, 1)), client);
        assert!(matches!(decision, ReviewDecision::Deny { .. }));
    }

    #[test]
    fn flush_emits_each_tool_and_result_once() {
        let (surface, mut receiver) = setup();
        let call = call();
        {
            let mut conversation = surface.conversation.lock().unwrap();
            conversation.add_output(OutputItem::FunctionCall(call.clone()));
            conversation.add_tool_output(crate::tools::make_tool_output_for_call(
                &call,
                Err("failed".into()),
            ));
        }
        surface.flush();
        surface.flush();
        let SurfaceMessage::Notification(start) = receiver.try_recv().unwrap() else {
            panic!()
        };
        let SurfaceMessage::Notification(finish) = receiver.try_recv().unwrap() else {
            panic!()
        };
        assert!(matches!(start.update, acp::SessionUpdate::ToolCall(_)));
        let acp::SessionUpdate::ToolCallUpdate(update) = finish.update else {
            panic!()
        };
        assert_eq!(update.fields.status, Some(acp::ToolCallStatus::Failed));
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn disconnected_client_never_approves() {
        let (surface, receiver) = setup();
        drop(receiver);
        assert!(matches!(
            surface.review(&call(), "needs approval", (1, 1)).await,
            ReviewDecision::Deny { .. }
        ));
    }
}
