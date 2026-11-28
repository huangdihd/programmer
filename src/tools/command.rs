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

use std::time::Duration;

use super::{function_tool_schema, parameters_schema};
use async_openai::types::responses::Tool;
use schemars::JsonSchema;
use serde::Deserialize;

pub const NAME: &str = "command";
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const STOP_GRACE: Duration = Duration::from_secs(1);

/// Snapshot the live (still-running) output for a command tool call, cleaned of
/// terminal control sequences, or `None` if that call isn't currently running.
/// Read by the conversation panel to render command output as it streams in.
pub fn live_output(manager: &crate::tasks::TaskManager, call_id: &str) -> Option<String> {
    let raw = manager.command_live_output(call_id)?;
    Some(clean_terminal_output(&raw))
}

pub fn tool() -> Tool {
    function_tool_schema(
        NAME,
        "Execute a shell command in the user's project directory and return its \
         combined stdout/stderr and exit code. The command runs through the host \
         platform's shell (see the environment info in the system prompt). If a \
         security policy blocks required work, use request_permission to ask for \
         operation-scoped filesystem access or the least-permissive sandbox mode, then retry \
         after approval. Sandboxed child-process writes outside existing policy require \
         overlapping recursive read and write grants.",
        parameters_schema::<Args>(),
    )
}

#[derive(Deserialize, JsonSchema)]
struct Args {
    command: String,
    /// Maximum runtime in seconds. Defaults to 120 (two minutes).
    #[serde(default)]
    timeout: Option<u64>,
    /// On timeout: "kill" (default) stops the process tree and returns an error
    /// with partial output; "background" keeps it running and returns a task ID.
    #[serde(default)]
    timeout_action: TimeoutAction,
    #[serde(default)]
    dir: Option<String>,
}

#[derive(Clone, Copy, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum TimeoutAction {
    #[default]
    Kill,
    Background,
}

pub async fn run(manager: &crate::tasks::TaskManager, arguments: &str) -> Result<String, String> {
    run_inner(
        manager,
        arguments,
        None,
        &crate::cancel::CancellationToken::new(),
        None,
    )
    .await
}

/// Like [`run`], but streams the command's output to the live registry under
/// `call_id` while it runs, so the TUI can render it in real time. Used by the
/// agent's tool path (which has a call id); the plain [`run`] is used by the
/// MCP server and headless callers that have nowhere to show live output.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn run_with_live(
    manager: &crate::tasks::TaskManager,
    arguments: &str,
    call_id: &str,
    cancel: &crate::cancel::CancellationToken,
) -> Result<String, String> {
    run_inner(manager, arguments, Some(call_id), cancel, None).await
}

pub(crate) async fn run_with_live_secure(
    manager: &crate::tasks::TaskManager,
    arguments: &str,
    call_id: &str,
    cancel: &crate::cancel::CancellationToken,
    security: &crate::security::SecurityManager,
) -> Result<String, String> {
    run_inner(manager, arguments, Some(call_id), cancel, Some(security)).await
}

async fn run_inner(
    manager: &crate::tasks::TaskManager,
    arguments: &str,
    live_id: Option<&str>,
    cancel: &crate::cancel::CancellationToken,
    security: Option<&crate::security::SecurityManager>,
) -> Result<String, String> {
    let args: Args = match serde_json::from_str(arguments) {
        Ok(args) => args,
        Err(error) => return Err(format!("error: invalid arguments: {error}")),
    };

    let id = match security {
        Some(security) => {
            manager.spawn_command_secure(&args.command, args.dir.as_deref(), live_id, security)
        }
        None => manager.spawn_command(&args.command, args.dir.as_deref(), live_id),
    }
    .map_err(|error| command_spawn_error(&error))?;
    let timeout_secs = args.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS);
    let wait = wait_for_finish_or_promotion(manager, id);
    let wait_or_cancel = async {
        tokio::select! {
            biased;
            result = wait => Some(result),
            _ = cancel.wait() => None,
        }
    };
    let outcome = tokio::time::timeout(Duration::from_secs(timeout_secs), wait_or_cancel).await;

    match outcome {
        Ok(Some(Ok(CommandOutcome::Finished(snapshot)))) => completed_result(manager, id, snapshot),
        Ok(Some(Ok(CommandOutcome::Promoted))) => {
            Ok(background_result(manager, id, "the user pressed Ctrl+Z"))
        }
        Ok(Some(Err(error))) => {
            manager.forget_command(id);
            Err(error)
        }
        Ok(None) => interrupted_result(manager, id, "command cancelled by the user").await,
        Err(_) if args.timeout_action == TimeoutAction::Background => {
            use crate::tasks::ForegroundCommandResolution;
            match manager.promote_command_at_deadline(id) {
                Ok(ForegroundCommandResolution::Background) => Ok(background_result(
                    manager,
                    id,
                    &format!("command timed out after {timeout_secs}s; timeout_action=background"),
                )),
                Ok(ForegroundCommandResolution::Finished(snapshot)) => {
                    completed_result(manager, id, snapshot)
                }
                Ok(ForegroundCommandResolution::StopRequested) => {
                    stopped_result(
                        manager,
                        id,
                        &format!("command timed out after {timeout_secs}s"),
                    )
                    .await
                }
                Err(error) => Err(error),
            }
        }
        Err(_) => {
            interrupted_result(
                manager,
                id,
                &format!("command timed out after {timeout_secs}s"),
            )
            .await
        }
    }
}

enum CommandOutcome {
    Finished(crate::tasks::TaskSnapshot),
    Promoted,
}

async fn wait_for_finish_or_promotion(
    manager: &crate::tasks::TaskManager,
    id: u64,
) -> Result<CommandOutcome, String> {
    tokio::select! {
        biased;
        result = manager.wait_until_finished(id) => {
            result.map(CommandOutcome::Finished)
        }
        result = manager.wait_until_promoted(id) => {
            match result? {
                true => Ok(CommandOutcome::Promoted),
                false => manager.wait_until_finished(id)
                    .await
                    .map(CommandOutcome::Finished),
            }
        }
    }
}

fn completed_result(
    manager: &crate::tasks::TaskManager,
    id: u64,
    snapshot: crate::tasks::TaskSnapshot,
) -> Result<String, String> {
    // The exit code is the authoritative success signal — a non-zero status
    // means the command failed, regardless of what it printed.
    let output = format_output(snapshot.exit_code, &snapshot.output, &snapshot.stderr);
    manager.forget_command(id);
    if snapshot.exit_code.unwrap_or(-1) == 0 {
        Ok(output)
    } else {
        Err(output)
    }
}

fn background_result(manager: &crate::tasks::TaskManager, id: u64, reason: &str) -> String {
    let partial = manager
        .snapshot(id)
        .map(|snapshot| combined_output(&snapshot.output, &snapshot.stderr))
        .unwrap_or_default();
    let tail: String = partial
        .chars()
        .rev()
        .take(4000)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!(
        "Command is still running as background task {id}. Reason: {reason}. You will be notified when it finishes. Its stdin is closed. Use task action=output id={id}, task action=wait id={id}, or task action=kill id={id}. Output captured so far (tail):\n{tail}"
    )
}

fn command_spawn_error(error: &str) -> String {
    let detail = error
        .strip_prefix("error: failed to spawn task: ")
        .unwrap_or(error);
    format!("error: failed to run command: {detail}")
}

async fn interrupted_result(
    manager: &crate::tasks::TaskManager,
    id: u64,
    reason: &str,
) -> Result<String, String> {
    use crate::tasks::ForegroundCommandResolution;
    match manager.stop_foreground_command(id) {
        Ok(ForegroundCommandResolution::Background) => Ok(background_result(
            manager,
            id,
            "the user pressed Ctrl+Z before cancellation or timeout",
        )),
        Ok(ForegroundCommandResolution::Finished(snapshot)) => {
            completed_result(manager, id, snapshot)
        }
        Ok(ForegroundCommandResolution::StopRequested) => stopped_result(manager, id, reason).await,
        Err(error) => Err(error),
    }
}

async fn stopped_result(
    manager: &crate::tasks::TaskManager,
    id: u64,
    reason: &str,
) -> Result<String, String> {
    let finished = tokio::time::timeout(STOP_GRACE, manager.wait_until_finished(id)).await;
    let (snapshot, cleanup) = match finished {
        Ok(Ok(snapshot)) => (Some(snapshot), "process tree stopped".to_string()),
        Ok(Err(error)) => (
            manager.snapshot(id),
            format!("process cleanup failed: {error}"),
        ),
        Err(_) => (
            manager.snapshot(id),
            "process cleanup did not finish within 1s; termination is not confirmed".to_string(),
        ),
    };
    let partial = snapshot
        .map(|snapshot| combined_output(&snapshot.output, &snapshot.stderr))
        .unwrap_or_default();
    let output = if cleanup == "process tree stopped" {
        if let Some(seconds) = reason
            .strip_prefix("command timed out after ")
            .and_then(|value| value.strip_suffix('s'))
        {
            format!(
                "error: command killed after exceeding its {seconds}s timeout (the process tree was terminated). Output captured before the kill:\n{partial}\nRe-run with a larger timeout, or timeout_action=\"background\" to keep it running."
            )
        } else {
            format!(
                "Interrupted: the user cancelled this turn (Esc); the command's process tree was terminated. Output captured before the interrupt:\n{partial}"
            )
        }
    } else {
        format!(
            "Interrupted: {reason}; {cleanup}. Output captured before the interrupt:\n{partial}"
        )
    };
    manager.forget_command(id);
    Err(output)
}

fn format_output(code: Option<i32>, stdout: &str, stderr: &str) -> String {
    let failed = code != Some(0);
    let mut body = combined_output(stdout, stderr);
    if failed {
        push_line_break(&mut body);
        match code {
            Some(code) => body.push_str(&format!("[exit code: {code}]")),
            None => body.push_str("[terminated by signal; no exit code]"),
        }
    }
    let mut result = String::new();
    if failed {
        result.push_str("error: ");
    }
    result.push_str(&body);
    if result.is_empty() {
        result.push_str("[no output]");
    }
    result
}

fn combined_output(stdout: &str, stderr: &str) -> String {
    // CLIs often force colour and draw progress bars even when their output is
    // a pipe; clean the terminal control noise so the conversation and the
    // tokens sent to the model stay readable.
    let stdout = clean_terminal_output(stdout);
    let stderr = clean_terminal_output(stderr);
    let mut body = String::new();
    if !stdout.is_empty() {
        body.push_str(&stdout);
    }
    if !stderr.is_empty() {
        push_line_break(&mut body);
        body.push_str(&stderr);
    }
    body
}

fn push_line_break(text: &mut String) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
}

/// Strip ANSI escape sequences (CSI, OSC, ESC) and apply carriage-return
/// overwrite semantics so progress bars collapse to their final frame. The
/// model sees clean text and we don't burn tokens on terminal control noise.
fn clean_terminal_output(input: &str) -> String {
    // Fast path: most output has no escapes or carriage returns.
    if !input.contains('\u{1b}') && !input.contains('\r') {
        return input.to_string();
    }

    // Process the input in terminal order: ANSI escape sequences (especially
    // CSI erase-in-line) and carriage returns are applied line by line against
    // a virtual buffer, so the final result matches what a real terminal would
    // display.
    let mut lines: Vec<String> = Vec::new();
    let mut buf: Vec<char> = Vec::new();
    let mut pos = 0usize;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                lines.push(buf.iter().collect());
                buf.clear();
                pos = 0;
            }
            '\r' => {
                pos = 0;
            }
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next(); // consume '['
                    // Collect CSI parameter bytes (digits, semicolons, '?', etc.)
                    let mut params = String::new();
                    let final_byte = loop {
                        match chars.next() {
                            Some(b) if ('\u{40}'..='\u{7e}').contains(&b) => break b,
                            Some(b) => {
                                params.push(b);
                            }
                            None => {
                                // Truncated escape at end of input.
                                lines.push(buf.iter().collect());
                                return lines.join("\n");
                            }
                        }
                    };
                    match final_byte {
                        'K' => {
                            // Erase-in-line.
                            match params.as_str() {
                                "0" | "" => {
                                    // Clear from cursor to end.
                                    buf.truncate(pos);
                                }
                                "1" => {
                                    // Clear from beginning to cursor.
                                    let keep = buf.len().saturating_sub(pos);
                                    buf.drain(..pos);
                                    pos = 0;
                                    let _ = keep;
                                }
                                "2" => {
                                    // Clear entire line.
                                    buf.clear();
                                    pos = 0;
                                }
                                _ => {} // unknown, ignore
                            }
                        }
                        'J' => {
                            // Erase-in-display — ignore for line-based cleanup.
                        }
                        _ => {
                            // Other CSI (colours, cursor movement, etc.) — ignore.
                        }
                    }
                }
                Some(']') => {
                    chars.next(); // consume ']'
                    // OSC: consume until BEL or ST (ESC \).
                    loop {
                        match chars.next() {
                            Some('\u{07}') => break,
                            Some('\u{1b}') => {
                                if chars.peek() == Some(&'\\') {
                                    chars.next();
                                }
                                break;
                            }
                            None => break,
                            _ => {}
                        }
                    }
                }
                Some(_) => {
                    // Lone ESC + single byte (charset selection, etc.) — drop both.
                    chars.next();
                }
                None => {}
            },
            _ => {
                // Normal character: write at current position.
                if pos < buf.len() {
                    buf[pos] = c;
                } else {
                    buf.push(c);
                }
                pos += 1;
            }
        }
    }
    // Flush the last line.
    lines.push(buf.iter().collect());

    lines.join("\n")
}

#[cfg(test)]
mod clean_tests {
    use super::*;

    #[test]
    fn strips_sgr_colour_codes() {
        let input = "\u{1b}[38;2;206;146;23m\u{1b}[1mhi\u{1b}[0m there";
        assert_eq!(clean_terminal_output(input), "hi there");
    }

    #[test]
    fn strips_erase_line_and_keeps_text() {
        let input = "start\u{1b}[Kend";
        assert_eq!(clean_terminal_output(input), "startend");
    }

    #[test]
    fn carriage_return_collapses_overwrites() {
        let input = "downloading\u{1b}[K\r\u{1b}[2Kdone";
        assert_eq!(clean_terminal_output(input), "done");
    }

    #[test]
    fn osc_hyperlink_is_removed() {
        let input = "\u{1b}]8;;https://eg.com\u{1b}\\link\u{1b}]8;;\u{1b}\\";
        assert_eq!(clean_terminal_output(input), "link");
    }

    #[test]
    fn alternat_screen_buffer_clear_survive() {
        let input = "before\u{1b}[?1049h\u{1b}[2J\u{1b}[?1049lafter";
        assert_eq!(clean_terminal_output(input), "beforeafter");
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use serde_json::json;

    fn long_command() -> &'static str {
        if cfg!(windows) {
            "ping -n 30 127.0.0.1 > NUL"
        } else {
            "sleep 30"
        }
    }

    #[tokio::test]
    async fn live_output_streams_while_running_then_clears() {
        let manager = crate::tasks::TaskManager::default();
        // A command that prints a marker immediately, then stays alive briefly,
        // so the live buffer can be observed before the command finishes.
        let call_id = "live-output-test";
        let args = if cfg!(windows) {
            r#"{"command":"echo streaming-marker && ping -n 3 127.0.0.1 > NUL"}"#
        } else {
            r#"{"command":"echo streaming-marker && sleep 1"}"#
        };

        let cancel = crate::cancel::CancellationToken::new();
        let worker_manager = manager.clone();
        let handle =
            tokio::spawn(
                async move { run_with_live(&worker_manager, args, call_id, &cancel).await },
            );

        // Poll for the marker to appear in the live buffer while running.
        let mut seen = false;
        for _ in 0..60 {
            if let Some(out) = live_output(&manager, call_id)
                && out.contains("streaming-marker")
            {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            seen,
            "live output should show the marker while the command runs"
        );

        let result = handle.await.unwrap();
        assert!(result.unwrap().contains("streaming-marker"));
        // Once finished, the live buffer is removed so the committed result
        // renders instead.
        assert!(
            live_output(&manager, call_id).is_none(),
            "live buffer should be cleared after the command finishes"
        );
    }

    #[tokio::test]
    async fn timeout_kills_the_command_tree_promptly() {
        let manager = crate::tasks::TaskManager::default();
        let command = if cfg!(windows) {
            "start /B ping -n 6 127.0.0.1 > NUL & ping -n 6 127.0.0.1 > NUL"
        } else {
            "sleep 5 & wait"
        };
        let args = format!(r#"{{"command":{},"timeout":1}}"#, json!(command));
        let error = tokio::time::timeout(Duration::from_secs(3), run(&manager, &args))
            .await
            .expect("timeout cleanup must not hang")
            .expect_err("command should time out");
        assert!(
            error.contains("command killed after exceeding its 1s timeout"),
            "unexpected error: {error}"
        );
        assert!(
            manager.snapshot(1).is_none(),
            "timed-out foreground command must leave the registry after its process tree stops"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_preserves_partial_output_and_reports_reason() {
        let manager = crate::tasks::TaskManager::default();
        let error = run(&manager, r#"{"command":"printf 'stdout-marker\\n'; printf 'stderr-marker\\n' >&2; sleep 30","timeout":1}"#)
            .await.expect_err("command must time out");
        assert!(
            error.contains("command killed after exceeding its 1s timeout"),
            "{error}"
        );
        assert!(error.contains("process tree was terminated"), "{error}");
        assert!(error.contains("stdout-marker"), "{error}");
        assert!(error.contains("stderr-marker"), "{error}");
        assert!(!error.contains("exit code: -1"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn signal_exit_does_not_invent_an_exit_code() {
        let manager = crate::tasks::TaskManager::default();
        let error = run(&manager, r#"{"command":"kill -TERM $$"}"#)
            .await
            .expect_err("signal termination is failure");
        assert!(error.contains("no exit code"), "{error}");
        assert!(error.contains("signal"), "{error}");
        assert!(!error.contains("exit code: -1"), "{error}");
    }

    #[test]
    fn timeout_action_schema_explains_both_choices() {
        let schema = serde_json::to_string(&parameters_schema::<Args>()).unwrap();
        assert!(schema.contains("process tree"), "{schema}");
        assert!(schema.contains("partial output"), "{schema}");
        assert!(schema.contains("task ID"), "{schema}");
    }

    #[tokio::test]
    async fn cancellation_kills_the_command_task() {
        let manager = crate::tasks::TaskManager::default();
        let args = format!(r#"{{"command":{}}}"#, json!(long_command()));
        let cancel = crate::cancel::CancellationToken::new();
        let child = cancel.child();
        let worker_manager = manager.clone();
        let handle = tokio::spawn(async move {
            run_with_live(&worker_manager, &args, "cancel-command-test", &child).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();

        let error = handle
            .await
            .expect("join")
            .expect_err("command should be cancelled");
        assert!(error.contains("cancelled"), "unexpected error: {error}");
        assert!(live_output(&manager, "cancel-command-test").is_none());
    }

    #[tokio::test]
    async fn timeout_can_promote_instead_of_kill() {
        let manager = crate::tasks::TaskManager::default();
        let args = format!(
            r#"{{"command":{},"timeout":0,"timeout_action":"background"}}"#,
            json!(long_command())
        );
        let result = run(&manager, &args)
            .await
            .expect("command should move to background");
        let id = background_task_id(&result);
        assert!(result.contains("timed out after 0s"), "{result}");
        assert!(result.contains("timeout_action=background"), "{result}");
        let snapshot = manager
            .snapshot_all()
            .into_iter()
            .find(|task| task.id == id)
            .expect("promoted task should be listed");
        assert_eq!(snapshot.status, crate::tasks::TaskStatus::Running);

        manager.kill(id).expect("kill promoted task");
        let _ = manager.wait_until_finished(id).await.expect("task stops");
    }

    #[tokio::test]
    async fn manual_promotion_completes_the_tool_call_without_killing() {
        let manager = crate::tasks::TaskManager::default();
        let call_id = "manual-promote-command";
        let command = if cfg!(windows) {
            "echo manual-ready && ping -n 30 127.0.0.1 > NUL"
        } else {
            "echo manual-ready && sleep 30"
        };
        let args = format!(r#"{{"command":{}}}"#, json!(command));
        let cancel = crate::cancel::CancellationToken::new();
        let child = cancel.child();
        let worker_manager = manager.clone();
        let handle =
            tokio::spawn(
                async move { run_with_live(&worker_manager, &args, call_id, &child).await },
            );

        let mut ready = false;
        for _ in 0..60 {
            if live_output(&manager, call_id).is_some_and(|output| output.contains("manual-ready"))
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ready, "command should be running before manual promotion");
        let id = manager
            .promote_command_for_call(call_id)
            .expect("manual promotion");
        // Once ownership changes, cancelling the foreground turn must not
        // reclaim and kill the promoted process.
        cancel.cancel();
        let result = handle
            .await
            .expect("join")
            .expect("promotion is a successful tool result");
        assert_eq!(background_task_id(&result), id);
        assert!(result.contains("the user pressed Ctrl+Z"), "{result}");
        assert_eq!(
            manager.snapshot(id).expect("same task").status,
            crate::tasks::TaskStatus::Running
        );

        manager.kill(id).expect("kill promoted task");
        let _ = manager.wait_until_finished(id).await.expect("task stops");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires the host OS sandbox and a built programmer binary"]
    async fn sandboxed_command_enforces_filesystem_and_environment() {
        let manager = crate::tasks::TaskManager::default();
        let root = std::env::temp_dir().join(format!(
            "programmer-command-sandbox-{}",
            uuid::Uuid::new_v4()
        ));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let mut config = crate::security::SecurityConfig::default();
        config.sandbox.enabled = true;
        config.protect_file_changes = false;
        let security =
            crate::security::SecurityManager::new(config, root.clone()).expect("security manager");
        let inside = root.join("inside.txt");
        let inside_args = serde_json::json!({
            "command": format!("printf ok > {}", inside.display())
        })
        .to_string();

        run_with_live_secure(
            &manager,
            &inside_args,
            "sandbox-inside",
            &crate::cancel::CancellationToken::new(),
            &security,
        )
        .await
        .expect("workspace write should succeed");
        assert_eq!(tokio::fs::read_to_string(&inside).await.unwrap(), "ok");

        let outside = std::path::PathBuf::from(format!(
            "/private/tmp/programmer-command-sandbox-{}",
            uuid::Uuid::new_v4()
        ));
        let outside_args = serde_json::json!({
            "command": format!("printf escape > {}", outside.display())
        })
        .to_string();
        let error = run_with_live_secure(
            &manager,
            &outside_args,
            "sandbox-outside",
            &crate::cancel::CancellationToken::new(),
            &security,
        )
        .await
        .expect_err("outside write should be denied");
        assert!(
            error.contains("Operation not permitted") || error.contains("Permission denied"),
            "unexpected sandbox error: {error}"
        );
        assert!(!outside.exists());

        let environment_args = serde_json::json!({"command": "env"}).to_string();
        let environment = run_with_live_secure(
            &manager,
            &environment_args,
            "sandbox-environment",
            &crate::cancel::CancellationToken::new(),
            &security,
        )
        .await
        .expect("sandbox environment should be readable");
        assert!(!environment.contains("PROGRAMMER_SANDBOX_POLICY="));
        if let Some(path) = std::env::var_os("PATH") {
            assert!(environment.contains(&format!("PATH={}", path.to_string_lossy())));
        }

        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    fn background_task_id(result: &str) -> u64 {
        result
            .strip_prefix("Command is still running as background task ")
            .and_then(|rest| rest.split('.').next())
            .and_then(|id| id.parse().ok())
            .unwrap_or_else(|| panic!("missing background task id in: {result}"))
    }
}
