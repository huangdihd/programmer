//! Model-visible explanations for calls interrupted by the runtime.
use async_openai::types::responses::FunctionToolCall;

#[derive(Clone, Copy, Debug)]
pub(crate) enum CallInterruption {
    RunningCancelled,
    NotStartedCancelled,
    StreamError,
    StepLimit(usize),
    ApplicationClosed,
}

impl CallInterruption {
    pub(crate) fn approval_label(self) -> String {
        match self {
            Self::RunningCancelled | Self::NotStartedCancelled => "✖ cancelled by user".into(),
            Self::StreamError => "✖ not executed: stream/API error".into(),
            Self::StepLimit(_) => "✖ not executed: step limit".into(),
            Self::ApplicationClosed => "✖ not executed: application closed approval".into(),
        }
    }
}

pub(crate) fn interrupted_call(call: &FunctionToolCall, reason: &CallInterruption) -> String {
    match reason {
        CallInterruption::RunningCancelled => {
            if let Ok(arguments) = serde_json::from_str::<serde_json::Value>(&call.arguments)
                && arguments.get("action").and_then(|value| value.as_str()) == Some("wait")
                && let Some(id) = arguments.get("id").and_then(|value| value.as_u64())
            {
                match call.name.as_str() {
                    "task" => return format!("Wait interrupted: the user cancelled this turn (Esc). Only the wait stopped — task #{id} was NOT stopped, is still running in the background, and you will be notified when it finishes. Check it with action=output id={id}, or stop it with action=kill id={id} if the user wants that. Wait for the user's next message before continuing."),
                    "agent" => return format!("Wait interrupted: the user cancelled this turn (Esc). Only the wait stopped — sub-agent #{id} was NOT stopped, is still running, and you will be notified when it finishes. Use action=result id={id} to check it or action=cancel id={id} to stop it."),
                    _ => {}
                }
            }
            "Interrupted: the user cancelled this turn (Esc) while this call was running. It may have partially executed; verify the current state before retrying, and wait for the user's next message.".into()
        }
        CallInterruption::NotStartedCancelled => "Not executed: the user cancelled this turn (Esc) before this call ran. Nothing was done. Wait for the user's next message before retrying.".into(),
        CallInterruption::StreamError => "Not executed: the response was cut off by a stream/API error before this call ran. Nothing was done; re-issue the call if it is still needed.".into(),
        CallInterruption::StepLimit(limit) => format!("Not executed: the turn reached its step limit ({limit}) before this call ran."),
        CallInterruption::ApplicationClosed => "Not executed: the application closed the approval request before a decision was received (not a user decision). Ask again if still needed.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_and_wait_identifiers_are_explicit() {
        let mut call = FunctionToolCall {
            name: "task".into(),
            arguments: r#"{"action":"wait","id":42}"#.into(),
            call_id: "call".into(),
            namespace: None,
            id: None,
            status: None,
        };
        let task = interrupted_call(&call, &CallInterruption::RunningCancelled);
        assert!(task.contains("task #42 was NOT stopped"));
        assert!(task.contains("action=kill id=42"));
        call.name = "agent".into();
        let agent = interrupted_call(&call, &CallInterruption::RunningCancelled);
        assert!(agent.contains("sub-agent #42 was NOT stopped"));
        assert!(agent.contains("action=cancel id=42"));
        for arguments in [
            "{",
            "{}",
            r#"{"action":"wait","id":"42"}"#,
            r#"{"action":"output","id":42}"#,
        ] {
            call.arguments = arguments.into();
            assert!(
                interrupted_call(&call, &CallInterruption::RunningCancelled)
                    .starts_with("Interrupted:")
            );
        }
        for (reason, expected) in [
            (
                CallInterruption::NotStartedCancelled,
                "before this call ran. Nothing was done.",
            ),
            (CallInterruption::StreamError, "stream/API error"),
            (CallInterruption::StepLimit(9), "step limit (9)"),
            (CallInterruption::ApplicationClosed, "not a user decision"),
        ] {
            assert!(interrupted_call(&call, &reason).contains(expected));
        }
        call.arguments = r#"{"action":"wait","id":42}"#.into();
        assert!(
            !interrupted_call(&call, &CallInterruption::NotStartedCancelled)
                .contains("still running")
        );
    }
}
