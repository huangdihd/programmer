//! Translate runner progress into ACP without coupling the runner to its transport.

use std::collections::{HashMap, HashSet};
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
    Status(super::status::StatusNotification),
    Elicitation {
        request: acp::CreateElicitationRequest,
        response: oneshot::Sender<acp::CreateElicitationResponse>,
    },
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
    diffs: HashMap<String, Vec<acp::ToolCallContent>>,
    last_plan: Option<acp::Plan>,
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
    elicitation: bool,
    compactor: Option<Arc<crate::runner::runtime_assembly::compaction::Compactor>>,
    todos: Option<Arc<Mutex<crate::todos::TodoList>>>,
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
            elicitation: false,
            compactor: None,
            todos: None,
        }
    }

    fn status(&self, source: &str, level: &str, message: &str) {
        let _ = self.sender.send(SurfaceMessage::Status(
            super::status::StatusNotification::new(
                Some(self.session_id.clone()),
                source,
                level,
                message,
            ),
        ));
    }

    fn compaction_status(&self, phase: &str, error: Option<&str>) {
        let detail = error.map(|error| format!(": {error}")).unwrap_or_default();
        let message = format!("Context compaction {phase}{detail}");
        self.status(
            "compaction",
            if error.is_some() { "error" } else { "info" },
            &message,
        );
        self.text(&format!("\n[Programmer] {message}\n"), true);
    }

    pub(super) fn with_skill_prompt(mut self, skill_prompt: Option<String>) -> Self {
        self.skill_prompt = skill_prompt;
        self
    }

    pub(super) fn with_compactor(
        mut self,
        compactor: Arc<crate::runner::runtime_assembly::compaction::Compactor>,
    ) -> Self {
        self.compactor = Some(compactor);
        self
    }

    pub(super) fn with_elicitation(mut self, enabled: bool) -> Self {
        self.elicitation = enabled;
        self
    }

    pub(super) fn with_plan(mut self, plan: bool) -> Self {
        self.plan = plan;
        self
    }

    pub(super) fn with_todos(mut self, todos: Arc<Mutex<crate::todos::TodoList>>) -> Self {
        self.todos = Some(todos);
        self
    }

    pub(super) fn publish_plan(&self) {
        let Some(todos) = &self.todos else { return };
        let entries = todos
            .lock()
            .unwrap()
            .todos
            .iter()
            .filter_map(|todo| {
                let status = match todo.status {
                    crate::todos::TodoStatus::Pending => acp::PlanEntryStatus::Pending,
                    crate::todos::TodoStatus::InProgress => acp::PlanEntryStatus::InProgress,
                    crate::todos::TodoStatus::Completed => acp::PlanEntryStatus::Completed,
                    // ACP has no cancelled status; omit cancelled work rather than claim success.
                    crate::todos::TodoStatus::Cancelled => return None,
                };
                let content = match &todo.description {
                    Some(description) => format!("{}: {description}", todo.title),
                    None => todo.title.clone(),
                };
                Some(acp::PlanEntry::new(
                    content,
                    acp::PlanEntryPriority::Medium,
                    status,
                ))
            })
            .collect();
        let plan = acp::Plan::new(entries);
        let mut state = self.state.lock().unwrap();
        // An empty plan only matters to clear one the client already shows;
        // sending it first renders an empty task list after every tool call.
        let unchanged = match &state.last_plan {
            Some(last) => last == &plan,
            None => plan.entries.is_empty(),
        };
        if unchanged {
            return;
        }
        state.last_plan = Some(plan.clone());
        self.notify(acp::SessionUpdate::Plan(plan));
    }

    /// Replay only user-visible history, in its persisted order.
    pub(super) fn replay_history(&self) {
        let conversation = self.conversation.lock().unwrap();
        for item in conversation.items() {
            match item {
                MessageItem::Input(input) => {
                    let Ok(value) = serde_json::to_value(input) else {
                        continue;
                    };
                    if value.get("role").and_then(|role| role.as_str()) != Some("user") {
                        continue;
                    }
                    if let Some(text) = value.get("content").and_then(|content| content.as_str()) {
                        self.notify(acp::SessionUpdate::UserMessageChunk(
                            acp::ContentChunk::new(text.to_owned().into()),
                        ));
                    } else if let Some(parts) =
                        value.get("content").and_then(|content| content.as_array())
                    {
                        for part in parts {
                            let content = match part.get("type").and_then(|kind| kind.as_str()) {
                                Some("input_text") => part
                                    .get("text")
                                    .and_then(|text| text.as_str())
                                    .map(|text| acp::ContentBlock::from(text.to_owned())),
                                Some("input_image") => part
                                    .get("image_url")
                                    .and_then(|url| url.as_str())
                                    .and_then(|url| {
                                        let (mime_type, data) =
                                            url.strip_prefix("data:")?.split_once(";base64,")?;
                                        Some(acp::ContentBlock::Image(acp::ImageContent::new(
                                            data.to_owned(),
                                            mime_type.to_owned(),
                                        )))
                                    }),
                                _ => None,
                            };
                            if let Some(content) = content {
                                self.notify(acp::SessionUpdate::UserMessageChunk(
                                    acp::ContentChunk::new(content),
                                ));
                            }
                        }
                    }
                }
                MessageItem::Output(OutputItem::Message(message)) => {
                    for content in &message.content {
                        match content {
                            async_openai::types::responses::OutputMessageContent::OutputText(
                                text,
                            ) => self.text(&text.text, false),
                            async_openai::types::responses::OutputMessageContent::Refusal(
                                refusal,
                            ) => self.text(&refusal.refusal, false),
                        }
                    }
                }
                MessageItem::Output(OutputItem::FunctionCall(call)) => {
                    self.notify(acp::SessionUpdate::ToolCall(self.tool_call(call)))
                }
                MessageItem::ToolOutput { output, failed, .. } => {
                    self.publish_result(output, *failed)
                }
                _ => {}
            }
        }
    }

    fn publish_result(
        &self,
        output: &async_openai::types::responses::FunctionCallOutputItemParam,
        failed: bool,
    ) {
        let mut fields = acp::ToolCallUpdateFields::new().status(if failed {
            acp::ToolCallStatus::Failed
        } else {
            acp::ToolCallStatus::Completed
        });
        let mut content = self
            .state
            .lock()
            .unwrap()
            .diffs
            .remove(&output.call_id)
            .unwrap_or_default();
        if let FunctionCallOutput::Text(text) = &output.output {
            content.push(acp::ToolCallContent::from(acp::ContentBlock::from(
                text.clone(),
            )));
        }
        fields = fields.content(content);
        if let Ok(value) = serde_json::to_value(&output.output) {
            fields = fields.raw_output(value);
        }
        self.notify(acp::SessionUpdate::ToolCallUpdate(
            acp::ToolCallUpdate::new(output.call_id.clone(), fields),
        ));
    }

    /// Publish a full-file diff supplied by an authorized tool observer. The
    /// adapter never reads the filesystem to reconstruct private file contents.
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
        let content: acp::ToolCallContent = acp::Diff::new(path.clone(), new_text)
            .old_text(old_text)
            .into();
        self.state
            .lock()
            .unwrap()
            .diffs
            .entry(call_id.to_owned())
            .or_default()
            .push(content.clone());
        let fields = acp::ToolCallUpdateFields::new()
            .locations(vec![acp::ToolCallLocation::new(path)])
            .content(vec![content]);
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
                    // Release the deduplication lock before publishing content.
                    drop(state);
                    self.publish_result(output, *failed);
                    state = self.state.lock().unwrap();
                }
                _ => {}
            }
        }
    }
}

async fn answer_question(
    question: crate::tools::ask_user::QuestionRequest,
    session_id: acp::SessionId,
    sender: mpsc::UnboundedSender<SurfaceMessage>,
    cancel: CancellationToken,
    elicitation: bool,
) {
    use crate::tools::ask_user::{QUESTION_DISMISSED, QUESTION_UNAVAILABLE, QuestionKind};
    if elicitation {
        let description = match &question.question.kind {
            QuestionKind::Choice {
                options,
                other_index,
            } => options
                .iter()
                .enumerate()
                .filter(|(index, _)| index != other_index)
                .map(|(_, option)| option.as_str())
                .collect::<Vec<_>>()
                .join("; "),
            QuestionKind::Text => String::new(),
        };
        let schema = acp::ElicitationSchema::new().property(
            "answer",
            acp::StringPropertySchema::new()
                .description(format!("Answer in your own words or choose: {description}")),
            true,
        );
        let request = acp::CreateElicitationRequest::new(
            acp::ElicitationFormMode::new(acp::ElicitationSessionScope::new(session_id), schema),
            question.question.text,
        );
        let (response, receiver) = oneshot::channel();
        if sender
            .send(SurfaceMessage::Elicitation { request, response })
            .is_err()
        {
            return;
        }
        let Some(Ok(response)) = cancel.wait_or(receiver).await else {
            return;
        };
        let answer = match response.action {
            acp::ElicitationAction::Accept(accepted) => accepted
                .content
                .and_then(|mut content| content.remove("answer"))
                .and_then(|answer| match answer {
                    acp::ElicitationContentValue::String(answer) => Some(answer),
                    _ => None,
                }),
            acp::ElicitationAction::Decline | acp::ElicitationAction::Cancel => {
                Some(QUESTION_DISMISSED.into())
            }
            _ => None,
        };
        if let Some(answer) = answer {
            let _ = question.answer.send(answer);
        }
        return;
    }
    let QuestionKind::Choice {
        options,
        other_index,
    } = question.question.kind
    else {
        let _ = question.answer.send(QUESTION_UNAVAILABLE.into());
        return;
    };
    let choices = options
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != other_index)
        .map(|(index, option)| {
            acp::PermissionOption::new(
                format!("answer_{index}"),
                option.clone(),
                acp::PermissionOptionKind::AllowOnce,
            )
        })
        .collect();
    let request = acp::RequestPermissionRequest::new(
        session_id,
        acp::ToolCallUpdate::new(
            format!("question-{}", uuid::Uuid::new_v4()),
            acp::ToolCallUpdateFields::new().title(question.question.text),
        ),
        choices,
    );
    let (response, receiver) = oneshot::channel();
    if sender
        .send(SurfaceMessage::Permission { request, response })
        .is_err()
    {
        return;
    }
    let Some(Ok(response)) = cancel.wait_or(receiver).await else {
        return;
    };
    let answer = match response.outcome {
        acp::RequestPermissionOutcome::Selected(selected) => selected
            .option_id
            .0
            .strip_prefix("answer_")
            .and_then(|index| index.parse::<usize>().ok())
            .filter(|index| *index != other_index)
            .and_then(|index| options.get(index))
            .cloned(),
        acp::RequestPermissionOutcome::Cancelled => Some(QUESTION_DISMISSED.into()),
        _ => None,
    };
    if let Some(answer) = answer {
        let _ = question.answer.send(answer);
    }
}

#[async_trait::async_trait]
impl AgentSurface for AcpSurface {
    async fn usage_safe_point(&self, input_tokens: u32) -> Result<(), crate::runner::RunnerError> {
        self.flush();
        if let Some(compactor) = &self.compactor {
            compactor
                .run_with_events(
                    input_tokens,
                    &self.conversation,
                    &self.cancel,
                    |phase, error| {
                        self.compaction_status(phase, error);
                    },
                )
                .await?;
        }
        Ok(())
    }

    fn questions(&self) -> Option<crate::tools::ask_user::QuestionHandler> {
        let sender = self.sender.clone();
        let session_id = self.session_id.clone();
        let cancel = self.cancel.clone();
        let elicitation = self.elicitation;
        Some(crate::tools::ask_user::QuestionHandler::new(
            move |question| {
                let sender = sender.clone();
                let session_id = session_id.clone();
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    answer_question(question, session_id, sender, cancel, elicitation).await;
                });
            },
        ))
    }

    fn observes_file_diffs(&self) -> bool {
        true
    }

    fn tool_diff(&self, call: &FunctionToolCall, diff: crate::tools::FileDiff) {
        self.publish_diff(&call.call_id, diff.path, diff.old_text, diff.new_text);
    }

    fn tool_pending(&self, call: &FunctionToolCall) {
        if self
            .state
            .lock()
            .unwrap()
            .calls
            .insert(call.call_id.clone())
        {
            self.notify(acp::SessionUpdate::ToolCall(self.tool_call(call)));
        }
    }

    fn tool_started(&self, call: &FunctionToolCall) {
        self.tool_pending(call);
        self.notify(acp::SessionUpdate::ToolCallUpdate(
            acp::ToolCallUpdate::new(
                call.call_id.clone(),
                acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::InProgress),
            ),
        ));
    }

    fn tool_finished(&self, output: &crate::tools::ToolOutput) {
        if self
            .state
            .lock()
            .unwrap()
            .results
            .insert(output.param.call_id.clone())
        {
            self.publish_result(&output.param, output.failed);
            self.publish_plan();
        }
    }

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
            RunnerEvent::Notice("Waiting for active sub-agents to finish.") => {
                self.status("agent", "info", "Waiting for active sub-agents to finish.");
                self.text(
                    "\n[Programmer] Waiting for active sub-agents to finish.\n",
                    true,
                );
            }
            RunnerEvent::Notice(text) => {
                self.status("runner", "warning", text);
            }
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

    #[test]
    fn operational_notice_is_status_but_waiting_is_thought() {
        let (surface, mut receiver) = setup();
        surface.on_event(RunnerEvent::Notice("MCP startup failed"));
        let SurfaceMessage::Status(status) = receiver.try_recv().unwrap() else {
            panic!("diagnostic must not become assistant text");
        };
        let payload = serde_json::to_value(status).unwrap();
        assert_eq!(payload["sessionId"], "test");
        assert_eq!(payload["message"], "MCP startup failed");
        assert!(receiver.try_recv().is_err());

        surface.on_event(RunnerEvent::Notice(
            "Waiting for active sub-agents to finish.",
        ));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            SurfaceMessage::Status(_)
        ));
        let SurfaceMessage::Notification(notification) = receiver.try_recv().unwrap() else {
            panic!("waiting remains a thought");
        };
        assert!(matches!(
            notification.update,
            acp::SessionUpdate::AgentThoughtChunk(_)
        ));
    }

    #[test]
    fn compaction_status_preserves_thought_for_success_and_failure() {
        for error in [None, Some("provider offline")] {
            let (surface, mut receiver) = setup();
            surface.compaction_status("finished", error);
            let SurfaceMessage::Status(status) = receiver.try_recv().unwrap() else {
                panic!("compaction needs a dedicated status");
            };
            let payload = serde_json::to_value(status).unwrap();
            assert_eq!(payload["source"], "compaction");
            assert_eq!(
                payload["level"],
                if error.is_some() { "error" } else { "info" }
            );
            let SurfaceMessage::Notification(notification) = receiver.try_recv().unwrap() else {
                panic!("compaction remains a thought");
            };
            assert!(matches!(
                notification.update,
                acp::SessionUpdate::AgentThoughtChunk(_)
            ));
            assert!(receiver.try_recv().is_err());
        }
    }

    fn call() -> FunctionToolCall {
        serde_json::from_value(serde_json::json!({
            "type": "function_call", "call_id": "call-1", "name": "edit_file",
            "arguments": "{\"path\":\"file.rs\",\"old_string\":\"a\",\"new_string\":\"b\"}"
        }))
        .unwrap()
    }

    fn next_update(receiver: &mut mpsc::UnboundedReceiver<SurfaceMessage>) -> acp::SessionUpdate {
        let SurfaceMessage::Notification(notification) = receiver.try_recv().unwrap() else {
            panic!("expected notification");
        };
        notification.update
    }

    #[test]
    fn plan_maps_statuses_omits_cancelled_and_deduplicates() {
        use crate::todos::{TodoList, TodoStatus};

        let (surface, mut receiver) = setup();
        let todos = Arc::new(Mutex::new(TodoList::default()));
        let surface = surface.with_todos(todos.clone());
        surface.publish_plan();
        assert!(
            receiver.try_recv().is_err(),
            "an empty plan must not be sent before any plan exists"
        );
        for (title, status) in [
            ("pending", TodoStatus::Pending),
            ("active", TodoStatus::InProgress),
            ("done", TodoStatus::Completed),
            ("cancelled", TodoStatus::Cancelled),
        ] {
            let mut list = todos.lock().unwrap();
            list.add(title.into(), Some("details".into()));
            list.todos.last_mut().unwrap().status = status;
        }
        surface.publish_plan();
        surface.publish_plan();
        let acp::SessionUpdate::Plan(plan) = next_update(&mut receiver) else {
            panic!()
        };
        assert_eq!(plan.entries.len(), 3);
        assert_eq!(plan.entries[0].content, "pending: details");
        assert_eq!(plan.entries[0].status, acp::PlanEntryStatus::Pending);
        assert_eq!(plan.entries[1].status, acp::PlanEntryStatus::InProgress);
        assert_eq!(plan.entries[2].status, acp::PlanEntryStatus::Completed);
        assert!(receiver.try_recv().is_err());

        todos.lock().unwrap().todos.clear();
        surface.publish_plan();
        surface.publish_plan();
        let acp::SessionUpdate::Plan(plan) = next_update(&mut receiver) else {
            panic!()
        };
        assert!(
            plan.entries.is_empty(),
            "clearing todos must clear the client plan"
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn full_file_diff_survives_completion_and_flush_deduplication() {
        let (surface, mut receiver) = setup();
        let call = call();
        let old_text = "unchanged header\na\nunchanged footer\n";
        let new_text = "unchanged header\nb\nunchanged footer\n";
        surface.tool_pending(&call);
        surface.tool_started(&call);
        surface.publish_diff(
            &call.call_id,
            "file.rs".into(),
            Some(old_text.into()),
            new_text.into(),
        );
        let output = crate::tools::make_tool_output_for_call(
            &call,
            Ok(FunctionCallOutput::Text("edited".into())),
        );
        surface.tool_finished(&output);
        {
            let mut conversation = surface.conversation.lock().unwrap();
            conversation.add_output(OutputItem::FunctionCall(call));
            conversation.add_tool_output(output);
        }
        surface.flush();
        assert!(matches!(
            next_update(&mut receiver),
            acp::SessionUpdate::ToolCall(_)
        ));
        let acp::SessionUpdate::ToolCallUpdate(started) = next_update(&mut receiver) else {
            panic!()
        };
        assert_eq!(started.fields.status, Some(acp::ToolCallStatus::InProgress));
        for status in [None, Some(acp::ToolCallStatus::Completed)] {
            let acp::SessionUpdate::ToolCallUpdate(update) = next_update(&mut receiver) else {
                panic!()
            };
            assert_eq!(update.fields.status, status);
            let content = update.fields.content.unwrap();
            let value = serde_json::to_value(&content[0]).unwrap();
            assert_eq!(value["type"], "diff");
            let expected = std::path::Path::new("/project").join("file.rs");
            assert_eq!(value["path"], expected.display().to_string());
            assert_eq!(value["oldText"], old_text);
            assert_eq!(value["newText"], new_text);
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn replay_preserves_visible_history_order_without_replaying_private_context() {
        let (surface, mut receiver) = setup();
        {
            let mut conversation = surface.conversation.lock().unwrap();
            for value in [
                serde_json::json!({"type":"message", "role":"system", "content":[{"type":"input_text", "text":"private instructions"}]}),
                serde_json::json!({"type":"message", "role":"user", "content":[
                    {"type":"input_text", "text":"question"},
                    {"type":"input_image", "image_url":"data:image/png;base64,aGVsbG8=", "detail":"auto"}
                ]}),
            ] {
                conversation.add_input_message(serde_json::from_value(value).unwrap());
            }
            conversation.add_info_string("private runtime notice");
            conversation.add_output(
                serde_json::from_value(serde_json::json!({
                    "type":"message", "id":"message-1", "role":"assistant", "status":"completed",
                    "content":[{"type":"output_text", "text":"answer", "annotations":[]}]
                }))
                .unwrap(),
            );
            conversation.add_output(OutputItem::FunctionCall(call()));
            conversation.add_tool_output(crate::tools::make_tool_output_for_call(
                &call(),
                Err("failure".into()),
            ));
        }
        // Loading constructs a fresh surface whose normal flush suppresses history.
        let surface = AcpSurface::new(
            surface.session_id,
            surface.sender,
            surface.cancel,
            surface.conversation,
            surface.working_directory,
        );
        surface.flush();
        assert!(receiver.try_recv().is_err());
        surface.replay_history();
        let updates: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|message| {
                let SurfaceMessage::Notification(notification) = message else {
                    panic!()
                };
                notification.update
            })
            .collect();
        assert_eq!(updates.len(), 5);
        assert!(matches!(
            &updates[0],
            acp::SessionUpdate::UserMessageChunk(_)
        ));
        let acp::SessionUpdate::UserMessageChunk(image) = &updates[1] else {
            panic!()
        };
        assert!(matches!(&image.content, acp::ContentBlock::Image(_)));
        assert!(matches!(
            &updates[2],
            acp::SessionUpdate::AgentMessageChunk(_)
        ));
        assert!(matches!(&updates[3], acp::SessionUpdate::ToolCall(_)));
        let acp::SessionUpdate::ToolCallUpdate(result) = &updates[4] else {
            panic!()
        };
        assert_eq!(result.fields.status, Some(acp::ToolCallStatus::Failed));
        let serialized = serde_json::to_string(&updates).unwrap();
        assert!(serialized.contains("question"));
        assert!(serialized.contains("answer"));
        assert!(!serialized.contains("private"));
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

    #[tokio::test]
    async fn questions_use_elicitation_for_text_and_permissions_for_choices() {
        use crate::tools::ask_user;
        for elicitation in [false, true] {
            let (surface, mut receiver) = setup();
            let surface = surface.with_elicitation(elicitation);
            let handler = surface.questions().unwrap();
            let run = ask_user::run(
                r#"{"question":"Proceed?","kind":"yes_no"}"#,
                &handler,
                &surface.cancel,
                crate::cancel::OperationId::UNTAGGED,
            );
            let client = async {
                match receiver.recv().await.unwrap() {
                    SurfaceMessage::Elicitation { request, response } => {
                        assert!(elicitation);
                        assert_eq!(request.message, "Proceed?");
                        response
                            .send(acp::CreateElicitationResponse::new(
                                acp::ElicitationAcceptAction::new().content(
                                    std::collections::BTreeMap::from([(
                                        "answer".into(),
                                        acp::ElicitationContentValue::String("Yes".into()),
                                    )]),
                                ),
                            ))
                            .unwrap();
                    }
                    SurfaceMessage::Permission { request, response } => {
                        assert!(!elicitation);
                        assert_eq!(request.options.len(), 2);
                        response
                            .send(acp::RequestPermissionResponse::new(
                                acp::RequestPermissionOutcome::Selected(
                                    acp::SelectedPermissionOutcome::new("answer_0"),
                                ),
                            ))
                            .unwrap();
                    }
                    _ => panic!("expected question"),
                }
            };
            let (answer, ()) = tokio::join!(run, client);
            assert_eq!(answer.unwrap(), "Yes");
        }
    }

    #[tokio::test]
    async fn text_question_without_elicitation_fails_explicitly() {
        let (surface, _receiver) = setup();
        let answer = crate::tools::ask_user::run(
            r#"{"question":"Explain","kind":"text"}"#,
            &surface.questions().unwrap(),
            &surface.cancel,
            crate::cancel::OperationId::UNTAGGED,
        )
        .await;
        assert!(
            answer
                .unwrap_err()
                .contains("does not support form elicitation")
        );
    }

    #[test]
    fn characterization_surface_preserves_workspace_and_default_context() {
        let (surface, _receiver) = setup();
        assert!(surface.observes_file_diffs());
        assert!(!surface.suspend_enabled());
        assert!(surface.skill_prompt().is_none());
        assert!(surface.plan_prompt().is_none());
        let call = FunctionToolCall {
            arguments: r#"{"path":"nested/file.txt"}"#.into(),
            ..call()
        };
        assert_eq!(
            surface.tool_call(&call).locations[0].path,
            surface.working_directory.join("nested/file.txt")
        );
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
