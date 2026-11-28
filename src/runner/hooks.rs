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

//! Pluggable turn hooks: concepts the runner runs *around* a tool batch.
//!
//! Post-edit diagnostics used to be hard-wired into the turn loop. It is now one
//! of an open-ended list of [`TurnHook`]s the runner drives — diagnostics, the
//! PROGRAMMER.md reminder, and any future lint / test / custom check are each an
//! independent hook the front-end attaches. A hook fires both *before* and
//! *after* a tool batch (each phase defaults to a no-op, so an implementation
//! overrides only what it needs) and self-gates on the [`BatchSummary`] rather
//! than the runner deciding for it.
//!
//! A hook communicates back in two ways, weakest first:
//!  * Return `Some(text)` and the runner injects that feedback into the
//!    conversation (folded into the batch's edit output, as before).
//!  * For richer changes, mutate `ctx.conversation` directly and return `None`.

use super::{AgentSurface, DiagnosticsState, RunnerEvent, RunnerPhase};
use crate::conversation::Conversation;
use std::sync::{Arc, Mutex};

/// Hooks shared by the TUI and headless agent surfaces.
pub(crate) fn standard_hooks(state: Arc<Mutex<DiagnosticsState>>) -> Vec<Arc<dyn TurnHook>> {
    vec![Arc::new(DiagnosticsHook {
        state,
        security: None,
    })]
}

pub(crate) fn standard_hooks_with_security(
    state: Arc<Mutex<DiagnosticsState>>,
    security: Arc<crate::security::SecurityHandle>,
) -> Vec<Arc<dyn TurnHook>> {
    vec![Arc::new(DiagnosticsHook {
        state,
        security: Some(security),
    })]
}

/// A summary of the tool batch a hook is reacting to.
pub(crate) struct BatchSummary {
    /// The tool names in this batch, in call order.
    #[allow(dead_code)]
    pub tool_names: Vec<String>,
    /// True when a file-editing tool (`write_file`/`edit_file`) ran successfully
    /// in this batch. Always false for the before-batch phase, where the tools
    /// have not run yet.
    pub edited: bool,
}

/// Which side of the tool batch a hook is being invoked on.
#[derive(Clone, Copy)]
pub(crate) enum HookPhase {
    /// After classification, before the approved calls execute.
    Before,
    /// After the calls executed and their outputs were committed.
    After,
}

/// Everything a hook is handed for one invocation: the shared conversation (read
/// history, or mutate it directly for advanced use), the surface (to emit phase
/// events), the batch summary it self-gates on, and the turn's cancellation
/// token so hooks can stop early when the user presses Esc.
pub(crate) struct HookContext<'a> {
    /// The shared conversation. The built-in hooks report back via the returned
    /// feedback string, but this handle lets an advanced hook read history or
    /// mutate the conversation directly (the "can modify" affordance).
    #[allow(dead_code)]
    pub conversation: &'a Mutex<Conversation>,
    pub surface: &'a dyn AgentSurface,
    pub batch: &'a BatchSummary,
    /// The turn's root cancellation token. Hooks should check this between
    /// expensive operations (diagnostics runs, network calls) so Esc promptly
    /// interrupts post-edit checks.
    pub cancel: &'a crate::cancel::CancellationToken,
}

/// A pluggable concept the runner runs around a tool batch. Attach any number to
/// a [`TurnRunner`](super::TurnRunner); each fires on the phase(s) it overrides
/// and self-gates on `ctx.batch`.
#[async_trait::async_trait]
pub(crate) trait TurnHook: Send + Sync {
    /// A short identifier, for debugging and status display.
    #[allow(dead_code)]
    fn name(&self) -> &str;

    /// Runs after classification but before the approved calls execute. Return
    /// feedback to inject beforehand, or `None`.
    async fn before_tool_batch(&self, _ctx: &HookContext<'_>) -> Option<String> {
        None
    }

    /// Runs after the calls executed and their outputs were committed. Return
    /// feedback to inject, or `None`.
    async fn after_tool_batch(&self, _ctx: &HookContext<'_>) -> Option<String> {
        None
    }
}

/// Post-edit diagnostics. After an editing batch, run the configured checkers,
/// diff against the running baseline, and report the delta so the model reacts
/// to problems it just introduced. The baseline lives behind an
/// `Arc<Mutex<DiagnosticsState>>` shared with the front-end (the UI renders it,
/// and it survives across the per-turn runners).
pub(crate) struct DiagnosticsHook {
    pub state: Arc<Mutex<DiagnosticsState>>,
    pub security: Option<Arc<crate::security::SecurityHandle>>,
}

#[async_trait::async_trait]
impl TurnHook for DiagnosticsHook {
    fn name(&self) -> &str {
        "diagnostics"
    }

    async fn after_tool_batch(&self, ctx: &HookContext<'_>) -> Option<String> {
        if !ctx.batch.edited {
            return None;
        }
        let security = self.security.as_ref().map(|security| security.snapshot());
        let cwd = match &security {
            Some(security) => security.workspace_path().to_path_buf(),
            None => match std::env::current_dir() {
                Ok(cwd) => cwd,
                Err(error) => return Some(format!("Diagnostics not run: {error}")),
            },
        };
        ctx.surface
            .on_event(RunnerEvent::Phase(RunnerPhase::Checking));
        // No state lock held across this await — see the run_turn comment.
        let generation = self.state.lock().unwrap().begin_update();
        let snapshot = ctx
            .cancel
            .wait_or(async {
                match security.as_deref() {
                    Some(security) => {
                        crate::diagnostics::collect_with_security(&cwd, ctx.cancel, security).await
                    }
                    None => crate::diagnostics::collect(&cwd, ctx.cancel).await,
                }
            })
            .await
            .flatten();
        Some(finish_diagnostics(
            &mut self.state.lock().unwrap(),
            generation,
            snapshot.as_ref(),
            ctx.cancel.is_cancelled(),
        ))
    }
}

fn finish_diagnostics(
    state: &mut DiagnosticsState,
    generation: u64,
    snapshot: Option<&crate::diagnostics::Snapshot>,
    cancelled: bool,
) -> String {
    if cancelled {
        state.publish(generation, None);
        return "Diagnostics cancelled: checks did not complete; the file write remains applied. Build/test success has not been verified.".into();
    }
    if !state.is_current(generation) {
        return "Diagnostics result superseded by a newer update; this run was not published. The file write remains applied; this is not build/test verification.".into();
    }
    let Some(snapshot) = snapshot else {
        state.publish(generation, None);
        return "Diagnostics not run: the diagnostics profile became unavailable. The file write remains applied; build/test success has not been verified.".into();
    };
    let feedback = snapshot_feedback(state.baseline.as_deref(), snapshot);
    state.publish(generation, Some(snapshot));
    feedback
}

fn snapshot_feedback(
    baseline: Option<&[crate::diagnostics::Diagnostic]>,
    snapshot: &crate::diagnostics::Snapshot,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    match baseline {
        Some(old) if snapshot.errors.is_empty() => {
            if let Some(summary) = crate::diagnostics::diff(old, &snapshot.diagnostics).summary() {
                parts.push(summary);
            }
        }
        _ => {
            if snapshot.errors.is_empty() && !snapshot.diagnostics.is_empty() {
                parts.push(format!(
                    "Diagnostics baseline established: {} problem(s) currently \
                         in the project. Future edits will report changes relative \
                         to this.",
                    snapshot.diagnostics.len()
                ));
            }
        }
    }
    for e in &snapshot.errors {
        parts.push(format!("Diagnostics checker error: {e}"));
    }
    if !snapshot.errors.is_empty() {
        parts.push("Diagnostics incomplete: checker failure prevents verification; the previous baseline was preserved.".into());
    } else if parts.is_empty() {
        parts.push(if snapshot.diagnostics.is_empty() {
            "Diagnostics completed: no findings from the configured checkers.".into()
        } else {
            format!(
                "Diagnostics completed: no changes; {} existing finding(s) remain.",
                snapshot.diagnostics.len()
            )
        });
    }
    parts.push("The file write remains applied. Diagnostics cover only the configured checkers; they do not independently confirm build or test success.".into());
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{Diagnostic, Severity, Snapshot};

    fn finding() -> Diagnostic {
        Diagnostic {
            file: "file.rs".into(),
            line: 1,
            col: None,
            severity: Severity::Error,
            code: None,
            message: "broken".into(),
        }
    }

    #[test]
    fn diagnostics_explain_clean_unchanged_baseline_delta_and_failure() {
        let clean = Snapshot::default();
        for baseline in [None, Some([].as_slice())] {
            let text = snapshot_feedback(baseline, &clean);
            assert!(text.contains("no findings"));
            assert!(text.contains("do not independently confirm build or test success"));
        }
        let snapshot = Snapshot {
            diagnostics: vec![finding()],
            errors: vec![],
        };
        assert!(snapshot_feedback(None, &snapshot).contains("baseline established: 1"));
        assert!(
            snapshot_feedback(Some(&snapshot.diagnostics), &snapshot)
                .contains("no changes; 1 existing")
        );
        assert!(snapshot_feedback(Some(&[]), &snapshot).contains("+1 new, -0 resolved"));
        assert!(
            snapshot_feedback(Some(&snapshot.diagnostics), &clean).contains("+0 new, -1 resolved")
        );
        let failed = Snapshot {
            errors: vec!["checker unavailable".into()],
            ..snapshot
        };
        let text = snapshot_feedback(Some(&[]), &failed);
        assert!(text.contains("checker unavailable"));
        assert!(text.contains("Diagnostics incomplete"));
        assert!(!text.contains("resolved"));
        assert!(!text.contains("no findings"));
    }

    #[test]
    fn incomplete_and_superseded_diagnostics_preserve_baseline() {
        let mut state = DiagnosticsState::default();
        state.baseline = Some(vec![finding()]);
        for (snapshot, cancelled, expected) in [
            (None, false, "profile became unavailable"),
            (Some(Snapshot::default()), true, "cancelled"),
            (
                Some(Snapshot {
                    errors: vec!["failed".into()],
                    ..Default::default()
                }),
                false,
                "incomplete",
            ),
        ] {
            let generation = state.begin_update();
            let text = finish_diagnostics(&mut state, generation, snapshot.as_ref(), cancelled);
            assert!(text.contains(expected), "{text}");
            assert!(text.contains("file write remains applied"));
            assert_eq!(state.baseline, Some(vec![finding()]));
        }
        let stale = state.begin_update();
        let latest = state.begin_update();
        assert!(
            finish_diagnostics(&mut state, stale, Some(&Snapshot::default()), false)
                .contains("superseded")
        );
        assert_eq!(state.baseline, Some(vec![finding()]));
        finish_diagnostics(&mut state, latest, Some(&Snapshot::default()), false);
        assert_eq!(state.baseline, Some(vec![]));
    }
}
