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

//! Running a batch of approved tool calls, free of any `App`. Consecutive
//! read-only calls run concurrently; writes and other side-effecting tools run
//! one at a time. Output order always matches call order, so a read never
//! observes a half-applied write. The TUI wraps this in a spawned task that
//! reports the outputs via `ToolCallsCompleted`; the headless runner awaits it
//! inline.

use crate::cancel::{CancellationToken, OperationId};
use crate::tools::ask_user::QuestionHandler;
use crate::tools::provider::{ToolCtx, ToolRegistry};
use async_openai::types::responses::FunctionToolCall;
use futures::StreamExt;
use std::sync::Arc;

/// Execute one tool call through the registry and stamp the approval label
/// (unless the classifier already set one). Takes everything by value so each
/// future is self-contained and can be driven concurrently in a `buffered`
/// stream; the captured handles (`questions`, `registry`) are cheap `Arc`-backed
/// clones.
async fn run_labeled_call(
    call: FunctionToolCall,
    questions: QuestionHandler,
    registry: Arc<ToolRegistry>,
    label: String,
    cancel: CancellationToken,
    operation_id: OperationId,
) -> crate::tools::ToolOutput {
    let ctx = ToolCtx {
        questions: &questions,
        cancel: &cancel,
        operation_id,
    };
    // Commands own process-tree cleanup and partial-output collection. Dropping
    // their future here would bypass both and leave the shell running.
    let result = if cancel.is_cancelled() {
        Err(crate::tool_outcome::interrupted_call(
            &call,
            &crate::tool_outcome::CallInterruption::NotStartedCancelled,
        ))
    } else if call.name == crate::tools::command::NAME {
        registry.call(&call, &ctx).await
    } else {
        match cancel.wait_or(registry.call(&call, &ctx)).await {
            Some(result) => result,
            None => Err(crate::tool_outcome::interrupted_call(
                &call,
                &crate::tool_outcome::CallInterruption::RunningCancelled,
            )),
        }
    };
    let mut out = match registry.security() {
        Some(security) => {
            crate::tools::make_tool_output_for_call_with_security(&call, result, &security)
        }
        None => crate::tools::make_tool_output_for_call(&call, result),
    };
    if out.approval_label.is_none() {
        out.approval_label = Some(label);
    }
    out
}

/// Run `allowed` tool calls, prepending the already-decided `denied` outputs.
///
/// Consecutive read-only calls run concurrently (bounded by
/// [`crate::consts::MAX_CONCURRENT_READ_TOOLS`]); writes and other side-effecting
/// tools run one at a time. Output order always matches call order, and the
/// ordering between a write and the reads around it is preserved, so a read
/// never observes a half-applied write. Stops early if `cancel` fires, returning
/// whatever ran so far (with the denials).
pub(crate) async fn run_tool_batch(
    allowed: Vec<FunctionToolCall>,
    denied: Vec<crate::tools::ToolOutput>,
    cancel: CancellationToken,
    approval_label: String,
    questions: QuestionHandler,
    registry: Arc<ToolRegistry>,
    operation_id: OperationId,
) -> Vec<crate::tools::ToolOutput> {
    let mut outputs = denied;
    let mut i = 0;
    while i < allowed.len() {
        if cancel.is_cancelled() {
            break;
        }
        if registry.is_read_only(&allowed[i].name) {
            // Take the maximal run of consecutive read-only calls and run
            // them concurrently, preserving order.
            let start = i;
            while i < allowed.len() && registry.is_read_only(&allowed[i].name) {
                i += 1;
            }
            let futs: Vec<_> = allowed[start..i]
                .iter()
                .map(|call| {
                    run_labeled_call(
                        call.clone(),
                        questions.clone(),
                        registry.clone(),
                        approval_label.clone(),
                        cancel.clone(),
                        operation_id,
                    )
                })
                .collect();
            let mut batch: Vec<crate::tools::ToolOutput> = futures::stream::iter(futs)
                .buffered(crate::consts::MAX_CONCURRENT_READ_TOOLS)
                .collect()
                .await;
            outputs.append(&mut batch);
        } else {
            let out = run_labeled_call(
                allowed[i].clone(),
                questions.clone(),
                registry.clone(),
                approval_label.clone(),
                cancel.clone(),
                operation_id,
            )
            .await;
            outputs.push(out);
            i += 1;
        }
    }
    outputs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: &str) -> FunctionToolCall {
        FunctionToolCall {
            arguments: args.into(),
            call_id: format!("call_{name}_{args}"),
            namespace: None,
            name: name.into(),
            id: None,
            status: None,
        }
    }

    fn text_of(out: &crate::tools::ToolOutput) -> String {
        match &out.param.output {
            async_openai::types::responses::FunctionCallOutput::Text(t) => t.clone(),
            _ => String::new(),
        }
    }

    /// A registry with just the local built-ins — enough for the batch tests.
    fn local_registry() -> Arc<ToolRegistry> {
        Arc::new(ToolRegistry::new(vec![Arc::new(
            crate::tools::provider::LocalToolProvider::default(),
        )]))
    }

    #[tokio::test]
    async fn denied_come_first_and_output_order_matches_call_order() {
        // A read, a write, a read — mixing the concurrent and serial paths.
        let tmp = std::env::temp_dir().join(format!("engine_batch_{}", std::process::id()));
        // JSON-encode the path so Windows backslashes survive as valid JSON.
        let path = serde_json::to_string(&tmp.to_string_lossy()).unwrap();
        let allowed = vec![
            call("read_file", &format!("{{\"path\":{path}}}")),
            call(
                "write_file",
                &format!("{{\"path\":{path},\"content\":\"hi\"}}"),
            ),
            call("read_file", &format!("{{\"path\":{path}}}")),
        ];
        let denied = vec![crate::runner::classify::classifier_denied_output(
            &call("command", "{}"),
            "blocked for the test",
        )];
        let tx = QuestionHandler::default();
        let outputs = run_tool_batch(
            allowed,
            denied,
            CancellationToken::new(),
            "test-label".to_string(),
            tx,
            local_registry(),
            OperationId::UNTAGGED,
        )
        .await;

        // Denied output leads, then the three calls in call order.
        assert_eq!(outputs.len(), 4);
        assert_eq!(outputs[0].param.call_id, "call_command_{}");
        assert!(outputs[0].failed, "denied output is failed");
        assert!(outputs[1].param.call_id.starts_with("call_read_file"));
        assert!(outputs[2].param.call_id.starts_with("call_write_file"));
        assert!(outputs[3].param.call_id.starts_with("call_read_file"));
        // The trailing read observes the write (order preserved).
        assert!(
            text_of(&outputs[3]).contains("hi"),
            "read after write: {}",
            text_of(&outputs[3])
        );

        let _ = std::fs::remove_file(&tmp);
    }

    #[tokio::test]
    async fn cancelled_batch_stops_early_but_keeps_denials() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let tx = QuestionHandler::default();
        let denied = vec![crate::runner::classify::classifier_denied_output(
            &call("command", "{}"),
            "blocked",
        )];
        let outputs = run_tool_batch(
            vec![call("read_file", "{\"path\":\"/nonexistent\"}")],
            denied,
            cancel,
            "test-label".to_string(),
            tx,
            local_registry(),
            OperationId::UNTAGGED,
        )
        .await;
        // Cancelled before running anything allowed: only the denial remains.
        assert_eq!(outputs.len(), 1);
        assert!(outputs[0].failed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_batch_command_stops_process_tree_and_keeps_output() {
        let manager = crate::tasks::TaskManager::default();
        let registry = Arc::new(ToolRegistry::new(vec![Arc::new(
            crate::tools::provider::LocalToolProvider::default().with_tasks(manager.clone()),
        )]));
        let cancel = CancellationToken::new();
        let command = call(
            "command",
            r#"{"command":"sleep 60 & child=$!; printf 'child=%s\\n' \"$child\"; printf 'partial stderr\\n' >&2; wait","timeout":120}"#,
        );
        let call_id = command.call_id.clone();
        let handle = tokio::spawn(run_tool_batch(
            vec![command],
            vec![],
            cancel.clone(),
            "test-label".into(),
            QuestionHandler::default(),
            registry,
            OperationId(1),
        ));
        let output = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(output) = manager.command_live_output(&call_id)
                    && output.contains("child=")
                    && output.contains("partial stderr")
                {
                    break output;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("command must start before cancellation");
        let child = output
            .lines()
            .find_map(|line| line.strip_prefix("child="))
            .unwrap();
        cancel.cancel();
        let outputs = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
        let alive = std::process::Command::new("kill")
            .args(["-0", child])
            .output()
            .unwrap()
            .status
            .success();
        // Ensure the reproducer itself never leaves its long-lived child behind.
        manager.kill_all();
        assert!(!alive, "cancelled run_tool_batch leaked child {child}");
        assert!(outputs[0].failed);
        let text = text_of(&outputs[0]);
        assert!(text.contains("child="), "lost partial stdout: {text}");
        assert!(
            text.contains("partial stderr"),
            "lost partial stderr: {text}"
        );
    }

    #[tokio::test]
    async fn long_running_tool_is_interrupted_by_cancel() {
        // `command` with a long sleep: cancel fires after a short delay.
        let cancel = CancellationToken::new();
        let tx = QuestionHandler::default();

        // Spawn a batch with one long command and cancel it after 50ms.
        let allowed = vec![call("command", r#"{"command":"sleep 30","timeout":120}"#)];
        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(async move {
            run_tool_batch(
                allowed,
                vec![],
                cancel_clone,
                "test-label".to_string(),
                tx,
                local_registry(),
                OperationId(1),
            )
            .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        cancel.cancel();

        let outputs = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("batch should finish within 5s")
            .expect("batch task should not panic");

        assert!(!outputs.is_empty());
        // The command should be marked failed because it was cancelled.
        assert!(
            outputs[0].failed,
            "cancelled command should be failed: {:?}",
            outputs[0].param.output
        );
    }
}
