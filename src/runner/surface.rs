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

//! The runner's counterpart: whatever drives a turn reports progress to, and
//! asks approval of, an [`AgentSurface`]. This is the seam that lets the same
//! [`TurnRunner`](super::TurnRunner) serve a headless `-p` run, the interactive TUI, and
//! (later) an in-process sub-agent that bubbles its approval requests up to the
//! main UI — each is just a different `AgentSurface` implementation.
//!
//! Two distinct interactions live here on purpose:
//!
//!  * [`AgentSurface::on_event`] is fire-and-forget — a notification the surface
//!    renders (or ignores). It never blocks the runner.
//!  * [`AgentSurface::review`] is request/response — a classifier `Ask` verdict
//!    bubbles up and the runner waits for a decision. This is what a sub-agent
//!    forwards to its parent, and ultimately to the human at the TUI.

use super::{RunnerError, RunnerEvent};
use crate::cancel::OperationId;
use crate::tools::ask_user::QuestionHandler;
use async_openai::types::responses::FunctionToolCall;

/// The outcome of asking a surface to review a tool call whose classifier
/// verdict was `Ask`.
pub enum ReviewDecision {
    /// Run the call.
    Approve,
    /// Block the call, preserving whether the user declined, approval was
    /// unavailable, or the approval wait was interrupted.
    Deny { output: crate::tools::ToolOutput },
}

/// Closing an approval channel is not a user denial or a policy decision.
pub(crate) fn interrupted_review(
    call: &FunctionToolCall,
    reason: crate::tool_outcome::CallInterruption,
) -> ReviewDecision {
    let mut output = crate::tools::make_tool_output_for_call(
        call,
        Err(crate::tool_outcome::interrupted_call(call, &reason)),
    );
    output.approval_label = Some(reason.approval_label());
    ReviewDecision::Deny { output }
}

/// What the runner reports to and asks of. Implemented once per front-end:
/// [`HeadlessSurface`] for non-interactive runs, a TUI surface that routes
/// `review` to the approval console, and a sub-agent surface that forwards up.
#[async_trait::async_trait]
pub(crate) trait AgentSurface: Send + Sync {
    /// A progress notification for this turn. Must not block — the runner calls
    /// it inline between iterations.
    fn on_event(&self, event: RunnerEvent<'_>);

    /// Detailed lifecycle observations. Defaults keep existing front-ends unchanged.
    fn tool_pending(&self, _call: &FunctionToolCall) {}
    fn tool_started(&self, _call: &FunctionToolCall) {}
    fn tool_finished(&self, _output: &crate::tools::ToolOutput) {}
    fn observes_file_diffs(&self) -> bool {
        false
    }
    fn tool_diff(&self, _call: &FunctionToolCall, _diff: crate::tools::FileDiff) {}

    /// Reach a response boundary where the front-end may need to compact
    /// before the runner sends another request. Non-interactive surfaces keep
    /// the historical non-blocking behaviour. An error stops the turn, including
    /// at the final response boundary.
    async fn usage_safe_point(&self, input_tokens: u32) -> Result<(), RunnerError> {
        self.on_event(RunnerEvent::UsageSafePoint { input_tokens });
        Ok(())
    }

    /// A classifier `Ask` verdict needs a decision. `reason` is the classifier's
    /// explanation for why the call was flagged; `position` is this call's
    /// 1-based index and the batch total, so an interactive surface can show
    /// "2 of 5" progress. The surface returns whether the call may run; a
    /// `Deny` carries the full denial output to record.
    async fn review(
        &self,
        call: &FunctionToolCall,
        reason: &str,
        position: (usize, usize),
    ) -> ReviewDecision;

    // --- Front-end context (defaulted; the headless surface takes the None /
    // headless answer). ---

    /// Opt into serial execution and resumable input-required checkpoints.
    /// The default preserves legacy review and question handling.
    fn suspend_enabled(&self) -> bool {
        false
    }

    /// Identifies why no interactive user is available for this surface.
    fn approval_unavailable_context(&self) -> &'static str {
        "non-interactive"
    }

    /// The front-end's question endpoint. Without it, interactive tools are
    /// pre-denied unless resumable suspension is enabled.
    fn questions(&self) -> Option<QuestionHandler> {
        None
    }

    /// The combined skill system-prompt to fold into every request this turn, if
    /// any. The runner has no skill registry of its own; the front-end supplies
    /// the resolved text.
    fn skill_prompt(&self) -> Option<String> {
        None
    }

    /// The plan-mode system-prompt snippet for this turn, if any.
    fn plan_prompt(&self) -> Option<&str> {
        None
    }

    /// The approval label recorded on auto-approved tool outputs (shown in the
    /// UI). Defaults to the headless wording.
    fn approval_label(&self) -> String {
        "auto-approved (headless)".to_string()
    }

    /// The operation id of this turn, for tagging progress events so a
    /// front-end can drop events from stale turns. Defaults to 0 for headless
    /// (where no event channel exists to receive them).
    fn operation_id(&self) -> OperationId {
        OperationId::UNTAGGED
    }
}

/// The basic surface for non-interactive tests: progress events
/// are dropped, and any `Ask` is denied because there is no one to ask. This
/// reports approval unavailability rather than inventing a classifier denial.
#[allow(dead_code)]
pub(crate) struct HeadlessSurface;

#[async_trait::async_trait]
impl AgentSurface for HeadlessSurface {
    fn on_event(&self, _event: RunnerEvent<'_>) {}

    async fn review(
        &self,
        call: &FunctionToolCall,
        _reason: &str,
        _position: (usize, usize),
    ) -> ReviewDecision {
        ReviewDecision::Deny {
            output: super::classify::approval_unavailable_output(call, "headless"),
        }
    }
}
