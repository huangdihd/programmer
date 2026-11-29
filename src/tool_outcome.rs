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

/// Restored workers are historical records, not live work or pending notifications.
pub(crate) fn restored_workers_note(
    tasks: &[crate::tasks::PersistedTask],
    agents: &[crate::agents::PersistedAgent],
) -> Option<String> {
    let workers = tasks
        .iter()
        .filter(|task| task.status == "running")
        .map(|task| format!("task {} ({:?})", task.id, task.name))
        .chain(
            agents
                .iter()
                .filter(|agent| agent.status == "running")
                .map(|agent| format!("sub-agent {} ({:?})", agent.id, agent.name)),
        )
        .collect::<Vec<_>>();
    if workers.is_empty() {
        return None;
    }
    Some(format!(
        "[Runtime note, not written by the user] Session restored: {} belonged to the previous process and were not resumed. They are recorded as stopped (tasks: killed; sub-agents: cancelled), and no completion notifications will arrive. Partial work may remain; verify files and external effects before retrying.",
        workers.join(", ")
    ))
}

/// A saved call without a result does not establish whether it ran or why it stopped.
/// Persist the uncertainty instead of letting request-time pairing invent a cancellation.
pub(crate) fn restore_unfinished_calls(
    conversation: &mut crate::conversation::Conversation,
) -> bool {
    use crate::response::message_item::MessageItem;
    use async_openai::types::responses::{
        FunctionCallOutput, FunctionCallOutputItemParam, OutputItem,
    };
    let completed: std::collections::HashSet<_> = conversation
        .items()
        .filter_map(|item| match item {
            MessageItem::ToolOutput { output, .. } => Some(output.call_id.clone()),
            _ => None,
        })
        .collect();
    let missing: std::collections::BTreeSet<_> = conversation
        .items()
        .filter_map(|item| match item {
            MessageItem::Output(OutputItem::FunctionCall(call))
                if !completed.contains(&call.call_id) =>
            {
                Some(call.call_id.clone())
            }
            _ => None,
        })
        .collect();
    if missing.is_empty() {
        return false;
    }
    for call_id in missing {
        conversation.items.push(MessageItem::ToolOutput {
            output: FunctionCallOutputItemParam {
                call_id,
                output: FunctionCallOutput::Text("No result was recorded for this call in the restored session. Whether it executed, and why no result was saved, are unknown. Partial effects may remain; verify the current state before retrying.".into()),
                id: None,
                status: None,
            },
            failed: true,
            approval_label: None,
        });
    }
    conversation.add_meta("▸ System", "[Runtime note, not written by the user] Session restored with tool calls that had no recorded results. Their execution status and the cause are unknown; verify files and external effects before retrying.");
    true
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn persisted(
        conversation: &crate::conversation::Conversation,
    ) -> crate::conversation::Conversation {
        let directory = std::env::current_dir()
            .unwrap()
            .join(".programmer")
            .join(format!("runtime-note-test-{}", uuid::Uuid::new_v4()));
        let manager = crate::session::SessionManager::for_test(directory.clone());
        let mut snapshot = manager.create();
        crate::session::SessionManager::set_items(&mut snapshot, conversation.items.clone());
        manager.save(&mut snapshot).unwrap();
        let mut restored = crate::conversation::Conversation::new();
        restored.restore_items(crate::session::SessionManager::into_items(
            manager.load(&snapshot.uuid).unwrap().unwrap(),
        ));
        std::fs::remove_dir_all(directory).unwrap();
        restored
    }

    #[test]
    fn legacy_unfinished_calls_are_paired_persisted_and_do_not_invent_a_cause() {
        use crate::response::message_item::MessageItem;
        use async_openai::types::responses::OutputItem;
        let mut conversation = crate::conversation::Conversation::new();
        conversation
            .items
            .push(MessageItem::Output(OutputItem::FunctionCall(
                FunctionToolCall {
                    name: "command".into(),
                    arguments: "{}".into(),
                    call_id: "legacy-call".into(),
                    namespace: None,
                    id: None,
                    status: None,
                },
            )));
        assert!(restore_unfinished_calls(&mut conversation));
        assert!(!restore_unfinished_calls(&mut conversation));
        let restored = persisted(&conversation);
        assert!(
            matches!(&restored.items[1], MessageItem::ToolOutput { output, failed: true, approval_label: None } if output.call_id == "legacy-call")
        );
        assert!(
            matches!(&restored.items[2], MessageItem::Meta { text, .. } if text.contains("cause are unknown"))
        );
        let request =
            serde_json::to_string(&restored.to_input_param("test/model", None, None, None))
                .unwrap();
        assert!(request.contains("Whether it executed"));
        assert!(!request.contains("cancelled"));
        assert!(!request.contains("Nothing was done"));
    }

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
