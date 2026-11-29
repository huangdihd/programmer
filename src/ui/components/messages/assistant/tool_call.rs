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

use async_openai::types::responses::{FunctionCallOutputItemParam, FunctionToolCall};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use unicode_width::UnicodeWidthStr;

use crate::ui::components::messages::assistant::detail_style;
use crate::ui::markdown_theme::palette;

/// Renders a tool call the model made, together with its result once it has
/// one. Collapsed it is the tool name plus a one-line summary, with the first
/// line of the result below; expanded it shows each argument and the
/// full result. Pending calls render in yellow, successful calls in green, and
/// failed calls in red.
pub struct ToolCallMessage<'a> {
    call: &'a FunctionToolCall,
    width: u16,
    output: Option<&'a FunctionCallOutputItemParam>,
    failed: bool,
    expanded: bool,
    /// Human-readable label explaining why this tool call was approved or
    /// denied (e.g. "approved by Auto mode", "denied in Manual mode by user").
    approval_label: Option<&'a str>,
    /// Live output streamed by a still-running command (cleaned of terminal
    /// control sequences). Rendered in place of the "waiting" spinner until the
    /// call's committed `output` arrives.
    live_output: Option<&'a str>,
    title_modifier: Option<Modifier>,
    image_previews: Option<&'a crate::ui::image_preview::ImagePreviewStore>,
}

impl<'a> ToolCallMessage<'a> {
    pub fn new(call: &'a FunctionToolCall, width: u16) -> Self {
        Self {
            call,
            width,
            output: None,
            failed: false,
            expanded: false,
            approval_label: None,
            live_output: None,
            title_modifier: None,
            image_previews: None,
        }
    }

    pub fn output(mut self, output: Option<&'a FunctionCallOutputItemParam>) -> Self {
        self.output = output;
        self
    }

    pub fn live_output(mut self, live_output: Option<&'a str>) -> Self {
        self.live_output = live_output;
        self
    }

    pub fn failed(mut self, failed: bool) -> Self {
        self.failed = failed;
        self
    }

    pub(crate) fn title_modifier(mut self, modifier: Modifier) -> Self {
        self.title_modifier = Some(modifier);
        self
    }

    pub fn expanded(mut self, expanded: bool) -> Self {
        self.expanded = expanded;
        self
    }

    pub fn approval_label(mut self, label: Option<&'a str>) -> Self {
        // Sessions saved before v0.2.30 prefix the label with a mode emoji.
        self.approval_label = label.map(|label| {
            label
                .trim_start_matches(|c: char| !c.is_ascii())
                .trim_start()
        });
        self
    }

    pub(crate) fn with_optional_image_previews(
        mut self,
        image_previews: Option<&'a crate::ui::image_preview::ImagePreviewStore>,
    ) -> Self {
        self.image_previews = image_previews;
        self
    }

    pub fn into_text(self) -> Text<'static> {
        let output = self.output;
        let result_text =
            output.map(|output| crate::ui::image_preview::output_text(&output.output));
        let failed = self.failed;

        let status_color = match (failed, output.is_some()) {
            (true, _) => palette::RED,
            (false, true) => crate::ui::theme::role::TOOL_SUCCESS,
            (false, false) => crate::ui::theme::role::TOOL_PENDING,
        };
        let status_char = if failed { "\u{2717}" } else { "\u{2713}" };
        let accent = Style::new().fg(status_color).add_modifier(Modifier::BOLD);
        let muted = Style::new().fg(palette::MUTED);
        let title_modifier = if !failed && output.is_none() {
            self.title_modifier.unwrap_or_else(|| {
                crate::ui::components::status_bar::status_bar::tool_title_modifier()
            })
        } else {
            Modifier::empty()
        };
        let title_accent = accent.add_modifier(title_modifier);
        let title_muted = muted.add_modifier(title_modifier);
        let value = serde_json::from_str::<serde_json::Value>(&self.call.arguments).ok();

        if !self.expanded {
            let glyph = match (failed, output.is_some()) {
                (true, _) => "\u{2717} ",
                (false, true) => "\u{2713} ",
                (false, false) => "\u{25d0} ",
            };
            let (summary, multiline) = one_line_summary(value.as_ref(), &self.call.arguments);
            let summary = if summary.is_empty() {
                String::new()
            } else {
                format!("  {summary}{}", if multiline { "..." } else { "" })
            };
            let label_style = Style::new().fg(palette::FAINT);
            let head = 2 + glyph.width() + self.call.name.width();
            let width = usize::from(self.width);
            // The approval label sits at the right end of the header row when
            // the summary can still keep a useful width; otherwise it falls
            // back to its own row so it is never cut off.
            let inline_label = self
                .approval_label
                .filter(|label| head + label.width() + 2 + 12 <= width);
            let summary_room = width
                .saturating_sub(head)
                .saturating_sub(inline_label.map_or(0, |label| label.width() + 2));
            let summary = truncate_to_width(&summary, summary_room);
            let mut spans = vec![
                Span::styled("\u{25B8} ", title_muted),
                Span::styled(glyph, title_accent),
                Span::styled(self.call.name.clone(), title_accent),
                Span::styled(summary.clone(), title_muted),
            ];
            if let Some(label) = inline_label {
                let used = head + summary.width();
                let gap = width.saturating_sub(used + label.width()).max(2);
                spans.push(Span::raw(" ".repeat(gap)));
                spans.push(Span::styled(label.to_string(), label_style));
            }
            let mut lines = vec![Line::from(spans)];
            if let Some(label) = self.approval_label.filter(|_| inline_label.is_none()) {
                lines.push(Line::from(Span::styled(format!("  {label}"), label_style)));
            }
            if let Some(text) = &result_text {
                let dim = if failed {
                    Style::new().fg(palette::RED_MUTED)
                } else {
                    Style::new().fg(palette::MUTED).add_modifier(Modifier::DIM)
                };
                let mut result_lines = text.lines();
                let first = result_lines.next().unwrap_or("[no output]");
                let suffix = if result_lines.next().is_some() {
                    "..."
                } else {
                    ""
                };
                lines.push(Line::from(Span::styled(
                    format!("  \u{23BF} {first}{suffix}"),
                    dim,
                )));
            } else if let Some(live) = self.live_output {
                push_live_output(&mut lines, live, muted, Some(LIVE_TAIL_LINES));
            } else if !failed {
                lines.push(Line::from(Span::styled("  \u{23BF} \u{2026}", muted)));
            }
            if result_text.is_none() && !failed && self.call.name == crate::tools::command::NAME {
                lines.push(background_hint());
            }
            return Text::from(lines);
        }

        let mut lines = vec![Line::from(vec![
            Span::styled("\u{25BE} ", title_muted),
            Span::styled(self.call.name.clone(), title_accent),
        ])];

        match &value {
            // `edit_file` renders its old_string → new_string change as a
            // colored unified diff instead of two opaque text fields.
            Some(serde_json::Value::Object(map))
                if self.call.name == "edit_file"
                    && map.get("old_string").and_then(|v| v.as_str()).is_some()
                    && map.get("new_string").and_then(|v| v.as_str()).is_some() =>
            {
                if let Some(path) = map.get("path").and_then(|v| v.as_str()) {
                    push_field(&mut lines, "path", path, detail_style());
                }
                let old = map.get("old_string").and_then(|v| v.as_str()).unwrap_or("");
                let new = map.get("new_string").and_then(|v| v.as_str()).unwrap_or("");
                // `offset` (1-based) hints where the search began; use it as the
                // base line number when present, otherwise number from 1.
                let base = map
                    .get("offset")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.max(1) as usize)
                    .unwrap_or(1);
                for line in diff_lines(old, new, base) {
                    lines.push(line);
                }
            }
            Some(serde_json::Value::Object(map))
                if self.call.name == "edit_file"
                    && map.get("edits").and_then(|v| v.as_array()).is_some() =>
            {
                if let Some(path) = map.get("path").and_then(|v| v.as_str()) {
                    push_field(&mut lines, "path", path, detail_style());
                }
                if let Some(edits) = map.get("edits").and_then(|v| v.as_array()) {
                    for (index, edit) in edits.iter().enumerate() {
                        let label = format!(
                            "edit {}/{}{}",
                            index + 1,
                            edits.len(),
                            if edit.get("replace_all").and_then(|v| v.as_bool()) == Some(true) {
                                " · replace all"
                            } else {
                                ""
                            }
                        );
                        lines.push(Line::from(Span::styled(label, detail_style())));
                        if let (Some(old), Some(new)) = (
                            edit.get("old_string").and_then(|v| v.as_str()),
                            edit.get("new_string").and_then(|v| v.as_str()),
                        ) {
                            let base = edit
                                .get("offset")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(1)
                                .max(1) as usize;
                            lines.extend(diff_lines(old, new, base));
                        } else {
                            push_field(&mut lines, "edit", &value_text(edit), detail_style());
                        }
                    }
                }
            }
            Some(serde_json::Value::Object(map)) => {
                for (key, val) in map {
                    push_field(&mut lines, key, &value_text(val), detail_style());
                }
            }
            _ => {
                for line in self.call.arguments.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("  {line}"),
                        detail_style(),
                    )));
                }
            }
        }

        // Approval label (expanded): subtle line below the arguments.
        if let Some(label) = self.approval_label {
            let label_style = Style::new().fg(palette::MUTED).add_modifier(Modifier::DIM);
            lines.push(Line::from(Span::styled(format!("  {label}"), label_style)));
        }

        if let Some(text) = &result_text {
            let result_style = if failed {
                Style::new().fg(palette::RED_MUTED)
            } else {
                detail_style()
            };
            let mut first = true;
            for line in text.lines() {
                let prefix = if first {
                    format!("  \u{23BF} {status_char} ")
                } else {
                    "      ".to_string()
                };
                lines.push(Line::from(Span::styled(
                    format!("{prefix}{line}"),
                    result_style,
                )));
                first = false;
            }
            if first {
                lines.push(Line::from(Span::styled(
                    "  \u{23BF} [no output]",
                    detail_style(),
                )));
            }
            if let (Some(output), Some(image_previews)) = (output, self.image_previews) {
                lines.extend(image_previews.preview_lines(&output.output, self.width));
            }
        } else if let Some(live) = self.live_output {
            push_live_output(&mut lines, live, muted, None);
        }
        if result_text.is_none() && !failed && self.call.name == crate::tools::command::NAME {
            lines.push(background_hint());
        }

        Text::from(lines)
    }
}

fn background_hint() -> Line<'static> {
    Line::from(Span::styled(
        "  Ctrl+Z move to background",
        Style::new().fg(palette::MUTED).add_modifier(Modifier::DIM),
    ))
}

/// Lines of live command output shown while a running call is collapsed.
const LIVE_TAIL_LINES: usize = 8;

/// Append a running command's output to `lines`, marked with the result gutter.
/// Collapsed calls pass a line limit and render a dim tail (with a leading `⋯`
/// when earlier rows are hidden); expanded calls pass `None` and use the normal
/// detail style so the full output remains readable.
fn push_live_output(
    lines: &mut Vec<Line<'static>>,
    live: &str,
    muted: Style,
    tail_lines: Option<usize>,
) {
    let output_style = if tail_lines.is_some() {
        muted.add_modifier(Modifier::DIM)
    } else {
        detail_style()
    };
    let all: Vec<&str> = live.lines().collect();
    // A trailing newline yields no final empty entry from `.lines()`, so this is
    // simply every non-terminated line the command has produced so far.
    if all.is_empty() {
        lines.push(Line::from(Span::styled("  \u{23BF} \u{2026}", muted)));
        return;
    }
    let start = tail_lines
        .map(|limit| all.len().saturating_sub(limit))
        .unwrap_or(0);
    if start > 0 {
        lines.push(Line::from(Span::styled(
            "  \u{23BF} \u{22EF}",
            output_style,
        )));
    }
    for line in &all[start..] {
        lines.push(Line::from(Span::styled(
            format!("  \u{23BF} {line}"),
            output_style,
        )));
    }
}

fn one_line_summary(value: Option<&serde_json::Value>, raw: &str) -> (String, bool) {
    let truncated = |s: &str| {
        let mut lines = s.lines();
        let first = lines.next().unwrap_or("").to_string();
        let has_more = lines.next().is_some();
        (first, has_more)
    };
    if let Some(serde_json::Value::Object(map)) = value {
        for key in ["command", "path"] {
            if let Some(text) = map.get(key).and_then(|v| v.as_str()) {
                return truncated(text);
            }
        }
        if let Some(text) = map.values().find_map(|v| v.as_str()) {
            return truncated(text);
        }
    }
    truncated(raw)
}

/// One row of a line diff.
enum DiffOp {
    /// Unchanged line, referenced by its old-side index.
    Equal(usize),
    /// Line removed from the old side (old index).
    Delete(usize),
    /// Line added on the new side (new index).
    Insert(usize),
}

/// Number of unchanged context lines kept on each side of a change; longer
/// unchanged runs are collapsed into a single `⋯` separator.
const DIFF_CONTEXT: usize = 3;

/// Compute a line-level diff via longest-common-subsequence backtracking.
/// Equal lines are matched so an unchanged line inside the replaced region is
/// not reported as a delete+insert pair.
fn diff_ops(old: &[&str], new: &[&str]) -> Vec<DiffOp> {
    let (n, m) = (old.len(), new.len());
    // dp[i][j] = LCS length of old[i..] and new[j..].
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            ops.push(DiffOp::Equal(i));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(DiffOp::Delete(i));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(j));
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp::Delete(i));
        i += 1;
    }
    while j < m {
        ops.push(DiffOp::Insert(j));
        j += 1;
    }
    ops
}

/// Render a line-based unified diff between `old` and `new`, starting line
/// numbering at `base`. Each row carries a two-column gutter (old line / new
/// line). Unchanged lines near a change are dimmed context (far ones are
/// collapsed to `⋯`); removed lines are red on a dark-red block and added
/// lines are green on a dark-green block.
fn diff_lines(old: &str, new: &str, base: usize) -> Vec<Line<'static>> {
    let old_lines: Vec<&str> = old.split('\n').collect();
    let new_lines: Vec<&str> = new.split('\n').collect();
    let ops = diff_ops(&old_lines, &new_lines);

    // Keep an Equal op only when it sits within DIFF_CONTEXT ops of a change;
    // stretches of unchanged lines further away are collapsed.
    let is_change = |op: &DiffOp| !matches!(op, DiffOp::Equal(..));
    let keep: Vec<bool> = ops
        .iter()
        .enumerate()
        .map(|(idx, op)| {
            if is_change(op) {
                return true;
            }
            let lo = idx.saturating_sub(DIFF_CONTEXT);
            ops[lo..=(idx + DIFF_CONTEXT).min(ops.len() - 1)]
                .iter()
                .any(is_change)
        })
        .collect();

    let context = Style::new().fg(palette::MUTED).add_modifier(Modifier::DIM);
    let removed = Style::new().fg(palette::RED).bg(palette::DIFF_REMOVED_BG);
    let added = Style::new().fg(palette::GREEN).bg(palette::DIFF_ADDED_BG);

    // Width of the line-number column, sized to the largest number shown.
    let max_no = base + old_lines.len().max(new_lines.len());
    let num_w = max_no.to_string().len();

    // Each row is `<sign> <line-no>  <text>`: the -/+/space sign sits directly
    // in front of the line number so the two read as one unit. Pad every row to
    // a common width so the colored backgrounds form even blocks.
    let text_w = ops
        .iter()
        .zip(&keep)
        .filter(|&(_, &k)| k)
        .map(|(op, _)| {
            let text = match *op {
                DiffOp::Equal(i) | DiffOp::Delete(i) => old_lines[i],
                DiffOp::Insert(j) => new_lines[j],
            };
            UnicodeWidthStr::width(text)
        })
        .max()
        .unwrap_or(0);
    let row_w = 2 + num_w + 2 + text_w; // "<sign> " + number + "  " + text
    let row = |sign: char, n: usize, text: &str| {
        let s = format!("{sign} {n:>num_w$}  {text}");
        let extra = row_w.saturating_sub(UnicodeWidthStr::width(s.as_str()));
        format!("{s}{}", " ".repeat(extra))
    };

    let mut lines = Vec::new();
    let mut pending_gap = false; // a collapsed run precedes the next kept row
    for (idx, op) in ops.iter().enumerate() {
        if !keep[idx] {
            pending_gap = true;
            continue;
        }
        // Emit a single separator for any run of collapsed lines, but not
        // before the very first rendered row.
        if pending_gap && !lines.is_empty() {
            let blank = " ".repeat(num_w);
            lines.push(Line::from(Span::styled(
                format!("    {blank}\u{22EF}"),
                context,
            )));
        }
        pending_gap = false;
        let line = match *op {
            DiffOp::Equal(i) => Span::styled(row(' ', base + i, old_lines[i]), context),
            DiffOp::Delete(i) => Span::styled(row('-', base + i, old_lines[i]), removed),
            DiffOp::Insert(j) => Span::styled(row('+', base + j, new_lines[j]), added),
        };
        lines.push(Line::from(line));
    }
    lines
}

fn push_field(lines: &mut Vec<Line<'static>>, key: &str, value: &str, style: Style) {
    let value_lines: Vec<&str> = value.lines().collect();
    if value_lines.len() <= 1 {
        lines.push(Line::from(Span::styled(format!("  {key}: {value}"), style)));
    } else {
        lines.push(Line::from(Span::styled(format!("  {key}:"), style)));
        for line in value_lines {
            lines.push(Line::from(Span::styled(format!("    {line}"), style)));
        }
    }
}

fn value_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Cut `text` to at most `width` display columns, ending in `…` when cut.
fn truncate_to_width(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    if width > 0 {
        out.push('\u{2026}');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::responses::{
        FunctionCallOutput, ImageDetail, InputContent, InputImageContent, InputTextContent,
    };
    use base64::Engine;
    use image::{ImageBuffer, ImageFormat, Rgb};
    use std::io::Cursor;

    #[test]
    fn diff_ops_keeps_unchanged_middle_line() {
        // Only the first and last lines change; the middle line is identical
        // and must be reported as Equal, not Delete+Insert.
        let old = ["a", "keep", "b"];
        let new = ["A", "keep", "B"];
        let ops = diff_ops(&old, &new);
        let equals = ops
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal(..)))
            .count();
        assert_eq!(equals, 1, "the shared middle line should match");
    }

    #[test]
    fn command_background_hint_shows_the_shortcut() {
        let hint = plain(&[background_hint()]);
        assert_eq!(hint, ["  Ctrl+Z move to background"]);
    }

    #[test]
    fn expanded_live_command_output_uses_readable_detail_style() {
        let mut lines = Vec::new();
        push_live_output(
            &mut lines,
            "visible output",
            Style::new().fg(palette::MUTED),
            None,
        );

        let style = lines[0].spans[0].style;
        assert_eq!(style.fg, detail_style().fg);
        assert!(!style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn pending_tool_call_animation_applies_to_the_complete_title_only() {
        let call = FunctionToolCall {
            arguments: r#"{"path":"src/main.rs"}"#.to_string(),
            call_id: "call".to_string(),
            namespace: None,
            name: "read_file".to_string(),
            id: None,
            status: None,
        };

        let rendered = ToolCallMessage::new(&call, 80)
            .title_modifier(Modifier::DIM)
            .into_text();

        assert!(
            rendered.lines[0]
                .spans
                .iter()
                .all(|span| span.style.add_modifier.contains(Modifier::DIM))
        );
        assert!(
            rendered.lines[1]
                .spans
                .iter()
                .all(|span| !span.style.add_modifier.contains(Modifier::DIM))
        );
    }

    #[test]
    fn tool_call_color_tracks_pending_success_and_failure() {
        let call = FunctionToolCall {
            arguments: "{}".to_string(),
            call_id: "call".to_string(),
            namespace: None,
            name: "test_tool".to_string(),
            id: None,
            status: None,
        };
        let output = FunctionCallOutputItemParam {
            call_id: "call".to_string(),
            output: FunctionCallOutput::Text("ok".to_string()),
            id: None,
            status: None,
        };
        let color = |text: Text<'static>| text.lines[0].spans[1].style.fg;

        assert_eq!(
            color(ToolCallMessage::new(&call, 80).into_text()),
            Some(crate::ui::theme::role::TOOL_PENDING)
        );
        assert_eq!(
            color(
                ToolCallMessage::new(&call, 80)
                    .output(Some(&output))
                    .into_text()
            ),
            Some(crate::ui::theme::role::TOOL_SUCCESS)
        );
        assert_eq!(
            color(ToolCallMessage::new(&call, 80).failed(true).into_text()),
            Some(palette::RED)
        );
    }

    #[test]
    fn approval_label_sits_at_the_end_of_the_header_row_and_never_gets_cut() {
        let call = FunctionToolCall {
            arguments: r#"{"command":"cargo test --workspace --all-features -- --nocapture"}"#
                .to_string(),
            call_id: "call".to_string(),
            namespace: None,
            name: "command".to_string(),
            id: None,
            status: None,
        };
        let output = FunctionCallOutputItemParam {
            call_id: "call".to_string(),
            output: FunctionCallOutput::Text("ok".to_string()),
            id: None,
            status: None,
        };
        let row = |text: &Text<'static>, index: usize| {
            text.lines[index]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        };

        let wide = ToolCallMessage::new(&call, 60)
            .output(Some(&output))
            .approval_label(Some("approved by Auto mode"))
            .into_text();
        let header = row(&wide, 0);
        assert!(header.starts_with("▸ ✓ command  cargo test"), "{header}");
        assert!(header.ends_with("approved by Auto mode"), "{header}");
        assert_eq!(header.width(), 60, "{header}");
        assert!(header.contains('…'), "long summary is shortened: {header}");
        assert!(row(&wide, 1).contains("⎿ ok"));

        // Too narrow to share the row: the label keeps its own line intact.
        let narrow = ToolCallMessage::new(&call, 30)
            .output(Some(&output))
            .approval_label(Some("approved by Auto mode"))
            .into_text();
        assert!(!row(&narrow, 0).contains("approved"));
        assert_eq!(row(&narrow, 1), "  approved by Auto mode");
    }

    #[test]
    fn legacy_emoji_approval_labels_render_without_the_emoji() {
        let call = FunctionToolCall {
            arguments: "{}".to_string(),
            call_id: "call".to_string(),
            namespace: None,
            name: "test_tool".to_string(),
            id: None,
            status: None,
        };
        let text = ToolCallMessage::new(&call, 80)
            .approval_label(Some("\u{1f916} approved by Auto mode"))
            .into_text();
        let header: String = text.lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(header.ends_with("approved by Auto mode"), "{header}");
        assert!(!header.contains('\u{1f916}'), "{header}");
    }

    #[test]
    fn batch_edits_render_separate_multiline_diffs() {
        let call = FunctionToolCall {
            arguments: serde_json::json!({"path":"file.rs", "edits":[
                {"old_string":"old first\nkeep", "new_string":"new first\nkeep"},
                {"old_string":"old second", "new_string":"new second", "replace_all":true}
            ]})
            .to_string(),
            call_id: "batch".into(),
            namespace: None,
            name: "edit_file".into(),
            id: None,
            status: None,
        };
        let rendered = ToolCallMessage::new(&call, 80).expanded(true).into_text();
        let text = plain(&rendered.lines).join("\n");
        assert!(text.contains("edit 1/2"), "{text}");
        assert!(text.contains("edit 2/2 · replace all"), "{text}");
        assert!(
            text.contains("old first") && text.contains("new second"),
            "{text}"
        );
        assert!(
            !text.contains("old_string") && !text.contains("\\n"),
            "{text}"
        );
    }

    #[test]
    fn expanded_tool_output_marks_status_only_once() {
        let call = FunctionToolCall {
            arguments: "{}".to_string(),
            call_id: "call".to_string(),
            namespace: None,
            name: "test_tool".to_string(),
            id: None,
            status: None,
        };
        let output = FunctionCallOutputItemParam {
            call_id: "call".to_string(),
            output: FunctionCallOutput::Text("first\nsecond\nthird".to_string()),
            id: None,
            status: None,
        };

        let rendered = ToolCallMessage::new(&call, 80)
            .output(Some(&output))
            .expanded(true)
            .into_text();
        let lines = plain(&rendered.lines);

        assert_eq!(lines.iter().filter(|line| line.contains('✓')).count(), 1);
        assert_eq!(lines[1], "  ⎿ ✓ first");
        assert_eq!(lines[2], "      second");
        assert_eq!(lines[3], "      third");
    }

    #[test]
    fn collapsed_live_output_keeps_only_the_tail() {
        let live = (1..=12)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut lines = Vec::new();

        push_live_output(&mut lines, &live, Style::default(), Some(LIVE_TAIL_LINES));

        let rendered = plain(&lines);
        assert_eq!(rendered.len(), LIVE_TAIL_LINES + 1);
        assert_eq!(rendered.first().unwrap(), "  ⎿ ⋯");
        assert_eq!(rendered[1], "  ⎿ line 5");
        assert_eq!(rendered.last().unwrap(), "  ⎿ line 12");
    }

    #[test]
    fn expanded_live_output_keeps_every_line() {
        let live = (1..=12)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut lines = Vec::new();

        push_live_output(&mut lines, &live, Style::default(), None);

        let rendered = plain(&lines);
        assert_eq!(rendered.len(), 12);
        assert_eq!(rendered.first().unwrap(), "  ⎿ line 1");
        assert_eq!(rendered.last().unwrap(), "  ⎿ line 12");
        assert!(!rendered.iter().any(|line| line.contains('⋯')));
    }

    #[test]
    fn image_tool_output_preview_appears_only_when_expanded() {
        let image = ImageBuffer::from_pixel(2, 2, Rgb([0u8, 255, 0]));
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, ImageFormat::Png).unwrap();
        let output = FunctionCallOutputItemParam {
            call_id: "image-call".to_string(),
            output: FunctionCallOutput::Content(vec![
                InputContent::InputText(InputTextContent {
                    text: "Read image test.png (2x2).".to_string(),
                }),
                InputContent::InputImage(InputImageContent {
                    detail: ImageDetail::Auto,
                    file_id: None,
                    image_url: Some(format!(
                        "data:image/png;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())
                    )),
                }),
            ]),
            id: None,
            status: None,
        };
        let call = FunctionToolCall {
            arguments: r#"{"path":"test.png"}"#.to_string(),
            call_id: "image-call".to_string(),
            namespace: None,
            name: crate::tools::read_image::NAME.to_string(),
            id: None,
            status: None,
        };

        let image_previews = crate::ui::image_preview::ImagePreviewStore::default();
        let collapsed = ToolCallMessage::new(&call, 80)
            .output(Some(&output))
            .with_optional_image_previews(Some(&image_previews))
            .into_text();
        assert!(
            !plain(&collapsed.lines)
                .iter()
                .any(|line| line.chars().any(is_image_marker))
        );

        let expanded = ToolCallMessage::new(&call, 80)
            .output(Some(&output))
            .with_optional_image_previews(Some(&image_previews))
            .expanded(true)
            .into_text();
        assert!(
            plain(&expanded.lines)
                .iter()
                .any(|line| line.chars().any(is_image_marker))
        );
    }

    fn is_image_marker(c: char) -> bool {
        ('\u{e000}'..='\u{f8ff}').contains(&c)
    }

    fn plain(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn diff_lines_keeps_context_between_separate_hunks() {
        // Two changes far apart: the big unchanged middle collapses to a single
        // `⋯`, but a few unchanged lines survive on each side of each change.
        let old: Vec<String> = (0..30).map(|i| format!("line{i}")).collect();
        let mut new_v = old.clone();
        new_v[2] = "CHANGED_A".into();
        new_v[27] = "CHANGED_B".into();
        let rendered = plain(&diff_lines(&old.join("\n"), &new_v.join("\n"), 1));
        let sep = rendered.iter().filter(|l| l.contains('\u{22EF}')).count();
        assert_eq!(sep, 1, "exactly one collapse separator");
        assert!(rendered.iter().any(|l| l.contains("CHANGED_A")));
        assert!(rendered.iter().any(|l| l.contains("CHANGED_B")));
        // Context preserved on the inner side of each hunk...
        assert!(
            rendered.iter().any(|l| l.contains("line5")),
            "context after hunk A"
        );
        assert!(
            rendered.iter().any(|l| l.contains("line24")),
            "context before hunk B"
        );
        // ...while the distant middle is hidden.
        assert!(
            !rendered.iter().any(|l| l.contains("line15")),
            "middle hidden"
        );
    }

    #[test]
    fn diff_lines_collapses_distant_context() {
        // A long unchanged head with a single trailing change should collapse
        // the far context into one separator row.
        let old = (0..20)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let mut new_v: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        *new_v.last_mut().unwrap() = "changed".into();
        let new = new_v.join("\n");
        let rendered = diff_lines(&old, &new, 1);
        // Far fewer than 20 rows survive once distant context is collapsed.
        assert!(
            rendered.len() < 12,
            "distant context should collapse, got {}",
            rendered.len()
        );
    }
}
