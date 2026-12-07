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

use async_openai::types::responses::Tool;
use serde::Deserialize;
use serde_json::json;

use super::function_tool;
use crate::cancel::{CancellationToken, OperationId};
use std::sync::Arc;
use tokio::sync::oneshot;

pub const NAME: &str = "ask_user";

/// Sent only when the user dismisses a question, not when its owner stops.
pub(crate) const QUESTION_DISMISSED: &str = "(question dismissed by user; no answer provided)";
/// Internal frontend response when the client cannot collect the requested input.
pub(crate) const QUESTION_UNAVAILABLE: &str = "(question input unavailable in this client)";

pub(crate) enum QuestionOutcome {
    Answer(String),
    Dismissed,
    Cancelled,
    ApplicationClosed,
    Unavailable,
}

impl QuestionOutcome {
    pub(crate) fn into_result(self) -> Result<String, String> {
        match self {
            Self::Answer(answer) => Ok(answer),
            Self::Dismissed => Ok("The user dismissed the question without answering. Do not assume an answer; continue without it, or ask again differently only if it is essential.".to_string()),
            Self::Cancelled => Err(cancelled_question_output()),
            Self::Unavailable => Err("User input is unavailable: this ACP client does not support form elicitation for free-text answers. Do not assume an answer.".to_string()),
            Self::ApplicationClosed => Err(
                "The question was closed by the application before the user answered (not a user decision). Ask again if still needed."
                    .to_string(),
            ),
        }
    }
}

pub(crate) fn cancelled_question_output() -> String {
    crate::tool_outcome::interrupted_call(
        &async_openai::types::responses::FunctionToolCall {
            arguments: "{}".into(),
            call_id: String::new(),
            namespace: None,
            name: NAME.into(),
            id: None,
            status: None,
        },
        &crate::tool_outcome::CallInterruption::RunningCancelled,
    )
}

/// A question to present to the user.
#[derive(Debug, Clone)]
pub struct Question {
    pub text: String,
    pub kind: QuestionKind,
}

#[derive(Debug, Clone)]
pub enum QuestionKind {
    /// A list of choices with an "Other…" option at `other_index` that
    /// switches to free-form text input.
    Choice {
        options: Vec<String>,
        other_index: usize,
    },
    /// Free-form text input.
    Text,
}

/// A tool question, independent of any front-end event protocol.
pub struct QuestionRequest {
    pub question: Question,
    pub answer: oneshot::Sender<String>,
    pub operation_id: OperationId,
}

/// Synchronously hands a question to the front-end; waiting and cancellation
/// remain owned by the tool. No forwarding task or second queue is needed.
#[derive(Clone)]
pub struct QuestionHandler(Arc<dyn Fn(QuestionRequest) + Send + Sync>);

impl QuestionHandler {
    pub fn new(handler: impl Fn(QuestionRequest) + Send + Sync + 'static) -> Self {
        Self(Arc::new(handler))
    }

    fn request(&self, request: QuestionRequest) {
        (self.0)(request);
    }
}

impl Default for QuestionHandler {
    fn default() -> Self {
        Self::new(drop)
    }
}

#[cfg(test)]
pub(crate) fn question_channel() -> (
    QuestionHandler,
    tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    (
        QuestionHandler::new(move |request| {
            let _ = sender.send(request);
        }),
        receiver,
    )
}

pub fn tool() -> Tool {
    function_tool(
        NAME,
        "Ask the user a question and wait for their response. Use this when you \
         need clarification before proceeding, or when the user should make a \
         decision. Supports yes/no questions, multiple choice, and free-text input. \
         Every choice list includes an 'Other…' option for free-form answers.",
        json!({
            "question": {
                "type": "string",
                "description": "The question to present to the user."
            },
            "kind": {
                "type": "string",
                "enum": ["yes_no", "multiple_choice", "text"],
                "description": "The type of question: 'yes_no' for a binary choice, 'multiple_choice' for selecting from a list of options, 'text' for free-form text input."
            },
            "options": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Required for 'multiple_choice': the list of options to present."
            }
        }),
        &["question", "kind"],
    )
}

#[derive(Deserialize)]
struct Args {
    question: String,
    kind: String,
    #[serde(default)]
    options: Vec<String>,
}

pub async fn run(
    arguments: &str,
    questions: &QuestionHandler,
    cancel: &CancellationToken,
    operation_id: OperationId,
) -> Result<String, String> {
    let args: Args = match serde_json::from_str(arguments) {
        Ok(a) => a,
        Err(e) => return Err(format!("error: invalid arguments: {e}")),
    };

    let question = match args.kind.as_str() {
        "yes_no" => Question {
            text: args.question,
            kind: QuestionKind::Choice {
                options: vec![
                    "Yes".to_string(),
                    "No".to_string(),
                    "Other\u{2026}".to_string(),
                ],
                other_index: 2,
            },
        },
        "multiple_choice" => {
            let mut options = args.options;
            if options.is_empty() {
                return Err(
                    "error: 'options' must be a non-empty array for kind='multiple_choice'"
                        .to_string(),
                );
            }
            let other_index = options.len();
            options.push("Other\u{2026}".to_string());
            Question {
                text: args.question,
                kind: QuestionKind::Choice {
                    options,
                    other_index,
                },
            }
        }
        "text" => Question {
            text: args.question,
            kind: QuestionKind::Text,
        },
        other => {
            return Err(format!(
                "error: unknown kind '{other}'; valid kinds: yes_no, multiple_choice, text"
            ));
        }
    };

    prompt(question, questions, cancel, operation_id)
        .await
        .into_result()
}

pub(crate) async fn prompt(
    question: Question,
    questions: &QuestionHandler,
    cancel: &CancellationToken,
    operation_id: OperationId,
) -> QuestionOutcome {
    let (answer_tx, answer_rx) = tokio::sync::oneshot::channel();
    questions.request(QuestionRequest {
        question,
        answer: answer_tx,
        operation_id,
    });
    // Operation cancellation wins over queued answers; late replies are ignored.
    match cancel.wait_or(answer_rx).await {
        Some(Ok(answer)) if answer == QUESTION_DISMISSED => QuestionOutcome::Dismissed,
        Some(Ok(answer)) if answer == QUESTION_UNAVAILABLE => QuestionOutcome::Unavailable,
        Some(Ok(answer)) => QuestionOutcome::Answer(answer),
        Some(Err(_)) => QuestionOutcome::ApplicationClosed,
        None => QuestionOutcome::Cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn closed_question_endpoint_reports_application_closed_without_hanging() {
        let (questions, receiver) = question_channel();
        drop(receiver);
        let result = tokio::time::timeout(
            Duration::from_millis(200),
            run(
                r#"{"question":"test?","kind":"text"}"#,
                &questions,
                &CancellationToken::new(),
                OperationId(9),
            ),
        )
        .await
        .expect("closed front-end must not hang");
        assert_eq!(
            result.unwrap_err(),
            "The question was closed by the application before the user answered (not a user decision). Ask again if still needed."
        );
    }

    #[tokio::test]
    async fn ask_user_returns_cancelled_when_token_fires() {
        let (tx, mut rx) = question_channel();
        let cancel = CancellationToken::new();
        let cancel_for_task = cancel.clone();

        // Spawn ask_user; it will block waiting for an answer.
        let handle = tokio::spawn({
            let args = r#"{"question":"test?","kind":"text"}"#.to_string();
            let sender = tx.clone();
            async move { run(&args, &sender, &cancel_for_task, OperationId(1)).await }
        });

        // Wait for the QuestionPrompt to appear.
        let ev = tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .expect("question prompt should be sent")
            .expect("channel open");
        assert_eq!(ev.operation_id, OperationId(1));

        // Cancellation is not a user answer or a dismissed question.
        cancel.cancel();

        let result = tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("ask_user should complete")
            .expect("task should not panic");

        assert!(result.unwrap_err().contains("cancelled this turn (Esc)"));
        assert!(ev.answer.send("late answer".to_string()).is_err());
    }

    #[tokio::test]
    async fn ask_user_returns_answer_when_not_cancelled() {
        let (tx, mut rx) = question_channel();
        let cancel = CancellationToken::new();

        let handle = tokio::spawn({
            let args = r#"{"question":"test?","kind":"text"}"#.to_string();
            let sender = tx.clone();
            let cancel_clone = cancel.clone();
            async move { run(&args, &sender, &cancel_clone, OperationId(1)).await }
        });

        // Pull the QuestionPrompt and send an answer.
        let ev = tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .expect("question prompt should be sent")
            .expect("channel open");
        ev.answer.send("hello".to_string()).unwrap();

        let result = tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("ask_user should complete")
            .expect("task should not panic");

        assert_eq!(result, Ok("hello".to_string()));
    }
    #[tokio::test]
    async fn dismissed_question_is_not_turn_cancellation() {
        let questions = QuestionHandler::new(|request| {
            request.answer.send(QUESTION_DISMISSED.to_string()).unwrap();
        });
        let result = run(
            r#"{"question":"test?","kind":"text"}"#,
            &questions,
            &CancellationToken::new(),
            OperationId(2),
        )
        .await;
        assert_eq!(result, Ok("The user dismissed the question without answering. Do not assume an answer; continue without it, or ask again differently only if it is essential.".to_string()));
    }

    #[tokio::test]
    async fn other_answer_is_preserved_verbatim() {
        let questions = QuestionHandler::new(|request| {
            request
                .answer
                .send("Neither; explain first".to_string())
                .unwrap();
        });
        let result = run(
            r#"{"question":"test?","kind":"yes_no"}"#,
            &questions,
            &CancellationToken::new(),
            OperationId(2),
        )
        .await;
        assert_eq!(result, Ok("Neither; explain first".to_string()));
    }
}
