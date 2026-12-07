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

use super::{ClickTarget, Sidebar, SidebarPage, SidebarSection};
use crate::agents::{AgentSnapshot, AgentStatus};
use crate::diagnostics::{Diagnostic, Severity};
use crate::mcp::{McpConnectionState, McpServerStatus};
use crate::providers::{ProviderModelState, ProviderModelStatus};
use crate::tasks::{SidebarTaskSnapshot, TaskStatus};
use crate::todos::{TodoList, TodoStatus};
use crate::ui::markdown_theme::palette;
use crate::ui::text::{format_duration_secs, truncate_to_width, wrap_to_width};
use crate::ui::theme::role;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Widget};

/// Continuation-line indent in spaces.
const CONT_INDENT: &str = "    ";

#[derive(Clone, Copy)]
struct SidebarData<'a> {
    diagnostics: &'a [Diagnostic],
    lsp_configured: bool,
    mcp_servers: &'a [McpServerStatus],
    provider_models: &'a [ProviderModelStatus],
    todo_list: &'a TodoList,
    tasks: &'a [SidebarTaskSnapshot],
    agents: &'a [AgentSnapshot],
    /// Background Dream (memory consolidation) is running. Non-blocking, so
    /// it lives with background tasks rather than in the footer status.
    dream: bool,
}

impl Sidebar {
    /// Render the sidebar into `area`. Populates `self.click_map` so the
    /// caller can resolve mouse clicks back to section titles or items.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        diagnostics: &[Diagnostic],
        lsp_configured: bool,
        mcp_servers: &[McpServerStatus],
        provider_models: &[ProviderModelStatus],
        _active_provider: &str,
        active_skills: &[String],
        todo_list: &TodoList,
        tasks: &[SidebarTaskSnapshot],
        agents: &[AgentSnapshot],
        dream: bool,
    ) {
        self.hide();
        // No fill: the sidebar is secondary and shares the transcript's
        // background; the left rule alone separates it.
        let block = Block::default()
            .borders(Borders::LEFT)
            .border_style(Style::default().fg(role::DIVIDER));
        let inner = block.inner(area);
        block.render(area, buf);

        if inner.width == 0 || inner.height == 0 {
            self.click_map.clear();
            return;
        }
        self.area = Some(area);

        // Build all lines + click targets before scrolling.
        let data = SidebarData {
            diagnostics,
            lsp_configured,
            mcp_servers,
            provider_models,
            todo_list,
            tasks,
            agents,
            dream,
        };
        // One column of left margin keeps text off the border.
        let (all_lines, click_targets) = self.build_lines(inner.width.saturating_sub(1), data);

        // Fixed rows: the page tabs and the management links, plus the
        // counts row on Now or the turn switcher on Turns. Content scrolls
        // between them, starting `top` rows down.
        let navigation_height = 3;
        let top: u16 = if self.page == SidebarPage::Turns {
            2
        } else {
            1
        };
        let visible_height = inner.height.saturating_sub(navigation_height) as usize;
        let total_lines = all_lines.len();
        let max_scroll = total_lines
            .saturating_sub(visible_height)
            .min(usize::from(u16::MAX)) as u16;
        self.clamp_scroll(total_lines, visible_height);
        let offset = self.scroll_offset;

        // Build the click map for visible lines (skipping scroll offset).
        self.click_map.clear();
        self.click_map.push(ClickTarget::Tabs);
        if top == 2 {
            self.click_map.push(if self.turns.is_empty() {
                ClickTarget::None
            } else {
                ClickTarget::TurnNav
            });
        }
        for target in click_targets
            .iter()
            .skip(offset as usize)
            .take(visible_height)
        {
            self.click_map.push(target.clone());
        }

        // A wrapped entry spans several rows with the same target; hover and
        // press paint all of them, not only the row under the pointer.
        let item_rows = |row: Option<u16>| {
            let row = usize::from(row?);
            let target = self.click_map.get(row)?;
            if matches!(target, ClickTarget::None) {
                return None;
            }
            let mut first = row;
            while first > usize::from(top) && self.click_map.get(first - 1) == Some(target) {
                first -= 1;
            }
            let mut last = row;
            while self.click_map.get(last + 1) == Some(target) {
                last += 1;
            }
            Some(first as u16..=last as u16)
        };
        let hovered_item = item_rows(self.pointer_hover_row);
        let pressed_item = item_rows(self.pointer_pressed_row);

        // Render visible slice.
        for (i, line) in all_lines
            .iter()
            .skip(offset as usize)
            .take(visible_height)
            .enumerate()
        {
            let y = inner.y + top + i as u16;
            if y < inner.y + inner.height {
                let row_area = Rect {
                    x: inner.x,
                    y,
                    width: inner.width,
                    height: 1,
                };
                Paragraph::new(line.clone()).render(
                    Rect {
                        x: inner.x.saturating_add(1),
                        width: inner.width.saturating_sub(1),
                        ..row_area
                    },
                    buf,
                );
                let row = i as u16 + top;
                let interactive = self
                    .click_map
                    .get(usize::from(row))
                    .is_some_and(|target| !matches!(target, ClickTarget::None));
                if interactive
                    && hovered_item
                        .as_ref()
                        .is_some_and(|rows| rows.contains(&row))
                {
                    let pressed = pressed_item
                        .as_ref()
                        .is_some_and(|rows| rows.contains(&row));
                    let style = if pressed {
                        Style::default()
                            .fg(role::SELECTION_TEXT)
                            .bg(role::INTERACTION_PRESSED_BG)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().bg(self.pointer_hover_background)
                    };
                    for x in row_area.x..row_area.right() {
                        if let Some(cell) = buf.cell_mut((x, y)) {
                            cell.set_style(style);
                        }
                    }
                }
            }
        }

        // Scroll indicator at bottom-right if content overflows. The row is
        // intentionally inert because the indicator visually covers its item.
        if total_lines > visible_height && visible_height > 0 {
            if let Some(target) = self.click_map.last_mut() {
                *target = ClickTarget::None;
            }
            let pct = offset as f64 / max_scroll.max(1) as f64 * 100.0;
            let indicator = format!("{}/{total_lines} ({pct:.0}%)", offset + 1);
            let indicator_len = indicator.len() as u16;
            let x = inner
                .x
                .saturating_add(inner.width.saturating_sub(indicator_len));
            let indicator_line =
                Line::from(Span::styled(indicator, Style::default().fg(palette::MUTED)));
            Paragraph::new(indicator_line).render(
                Rect {
                    x,
                    y: inner.y + top - 1 + visible_height as u16,
                    width: indicator_len,
                    height: 1,
                },
                buf,
            );
        }
        self.render_navigation_row(inner, buf, 0, true);
        if top == 2 && inner.height > 1 {
            self.render_turn_row(inner, buf, 1);
        }
        if inner.height > 1 {
            self.click_map
                .resize(inner.height as usize, ClickTarget::None);
            self.click_map[inner.height as usize - 1] = ClickTarget::ManagementLinks;
            self.render_navigation_row(inner, buf, inner.height - 1, false);
            if self.page == SidebarPage::Now && inner.height > 2 {
                let counts = format!(
                    "Providers {} · Skills {} · MCP {}",
                    provider_models.len(),
                    active_skills.len(),
                    mcp_servers.len()
                );
                Paragraph::new(counts)
                    .style(Style::default().fg(palette::FAINT))
                    .centered()
                    .render(Rect::new(inner.x, inner.bottom() - 2, inner.width, 1), buf);
            }
        }
    }

    fn render_navigation_row(&self, inner: Rect, buffer: &mut Buffer, row: u16, tabs: bool) {
        // Labels sit centered in equal segments; `Sidebar::target_at` maps
        // clicks with the same segment boundaries.
        let labels: &[&str] = if tabs {
            &["Now", "Turns"]
        } else {
            &["providers", "skills", "MCP"]
        };
        for (index, label) in labels.iter().enumerate() {
            let start = inner.width as usize * index / labels.len();
            let end = inner.width as usize * (index + 1) / labels.len();
            let selected = tabs
                && matches!(
                    (self.page, index),
                    (SidebarPage::Now, 0) | (SidebarPage::Turns, 1)
                );
            let mut style = Style::default().fg(if selected {
                palette::TEXT
            } else if tabs {
                palette::FAINT
            } else {
                palette::MUTED
            });
            if selected {
                style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
            }
            // Each label is its own button: hover paints only its segment.
            let hovered = self.pointer_hover_row == Some(row)
                && usize::from(self.pointer_hover_segment) == index;
            let pressed = self.pointer_pressed_row == Some(row)
                && usize::from(self.pointer_pressed_segment) == index;
            let row_style = if hovered {
                Style::default().bg(if pressed {
                    role::INTERACTION_PRESSED_BG
                } else {
                    self.pointer_hover_background
                })
            } else {
                Style::default()
            };
            Paragraph::new(Span::styled(*label, style))
                .style(row_style)
                .centered()
                .render(
                    Rect::new(
                        inner.x + start as u16,
                        inner.y + row,
                        (end - start) as u16,
                        1,
                    ),
                    buffer,
                );
        }
    }

    /// The Turns page's fixed `‹  Turn n / m  ›` row. The arrows are
    /// buttons; the label returns to the latest turn when one is pinned.
    fn render_turn_row(&self, inner: Rect, buffer: &mut Buffer, row: u16) {
        let Some(shown) = self.shown_turn() else {
            return;
        };
        let total = self.turns.len();
        let shown = shown.min(total.saturating_sub(1));
        let arrow = u16::try_from(super::TURN_ARROW_WIDTH).unwrap_or(4);
        let can_go_back = shown > 0;
        let can_go_forward = self.selected_turn.is_some();
        let pinned = self.selected_turn.is_some();
        let label = if pinned {
            format!("Turn {} / {total}", shown + 1)
        } else {
            format!("Turn {} / {total} \u{b7} latest", shown + 1)
        };
        let segments = [
            (
                Rect::new(inner.x, inner.y + row, arrow.min(inner.width), 1),
                "\u{2039}".to_owned(),
                can_go_back,
            ),
            (
                Rect::new(
                    inner.x + arrow.min(inner.width),
                    inner.y + row,
                    inner.width.saturating_sub(arrow * 2),
                    1,
                ),
                label,
                pinned,
            ),
            (
                Rect::new(
                    inner.right().saturating_sub(arrow),
                    inner.y + row,
                    arrow.min(inner.width),
                    1,
                ),
                "\u{203a}".to_owned(),
                can_go_forward,
            ),
        ];
        for (index, (area, text, enabled)) in segments.into_iter().enumerate() {
            let color = match (index, enabled) {
                (1, _) => palette::TEXT,
                (_, true) => palette::MUTED,
                (_, false) => palette::FAINT,
            };
            let mut style = Style::default().fg(color);
            if index == 1 {
                style = style.add_modifier(Modifier::BOLD);
            }
            let hovered = enabled
                && self.pointer_hover_row == Some(row)
                && usize::from(self.pointer_hover_segment) == index;
            let pressed = hovered && self.pointer_pressed_row == Some(row);
            let row_style = if hovered {
                Style::default().bg(if pressed {
                    role::INTERACTION_PRESSED_BG
                } else {
                    self.pointer_hover_background
                })
            } else {
                Style::default()
            };
            Paragraph::new(Span::styled(text, style))
                .style(row_style)
                .centered()
                .render(area, buffer);
        }
    }

    /// Build a flat list of all renderable lines + click targets.
    fn build_lines(
        &self,
        width: u16,
        data: SidebarData<'_>,
    ) -> (Vec<Line<'static>>, Vec<ClickTarget>) {
        if self.page == SidebarPage::Turns {
            return self.build_details_lines(width);
        }
        let mut lines: Vec<Line> = Vec::new();
        let mut targets: Vec<ClickTarget> = Vec::new();

        lines.push(heading("Session", None));
        targets.push(ClickTarget::None);
        let title = if self.session_title.is_empty() {
            "New session"
        } else {
            &self.session_title
        };
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                truncate_to_width(title, usize::from(width.saturating_sub(2))),
                Style::default()
                    .fg(palette::TEXT)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        targets.push(ClickTarget::None);
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                truncate_to_width(&self.model, usize::from(width.saturating_sub(2))),
                Style::default().fg(palette::MUTED),
            ),
        ]));
        targets.push(ClickTarget::Model);
        for section in self.sections.iter() {
            // Empty operational sections stay out of the way.
            if !self.section_has_content(section.key, data) {
                continue;
            }

            // A blank row separates sections; no rules, no colors.
            lines.push(Line::default());
            targets.push(ClickTarget::None);

            // Title line.
            let title = self.section_title(section, data);
            let title_line = self.make_title_line(&title, section.key, section.collapsed);
            lines.push(title_line);
            targets.push(ClickTarget::Section(section.key));

            if !section.collapsed {
                match section.key {
                    SidebarSection::Diagnostics => {
                        self.render_diagnostics(
                            &mut lines,
                            &mut targets,
                            width,
                            data.diagnostics,
                            data.lsp_configured,
                        );
                    }
                    SidebarSection::Todos => {
                        self.render_todos(&mut lines, &mut targets, width, data.todo_list);
                    }
                    SidebarSection::Tasks => {
                        if data.dream {
                            lines.push(Line::from(vec![
                                Span::styled("  \u{25e6} ", Style::default().fg(palette::BLUE)),
                                Span::styled("Dream", Style::default().fg(palette::TEXT)),
                                Span::styled(" running", Style::default().fg(palette::MUTED)),
                            ]));
                            targets.push(ClickTarget::None);
                        }
                        if !(data.dream && data.tasks.is_empty()) {
                            self.render_tasks(&mut lines, &mut targets, width, data.tasks);
                        }
                    }
                    SidebarSection::Agents => {
                        self.render_agents(&mut lines, &mut targets, width, data.agents);
                    }
                }
            }
        }

        self.render_attention(&mut lines, &mut targets, width, data);
        (lines, targets)
    }

    fn build_details_lines(&self, width: u16) -> (Vec<Line<'static>>, Vec<ClickTarget>) {
        let mut out = DetailLines::new(width);
        let Some(index) = self.shown_turn() else {
            out.text(
                "No turns yet. Each turn's recalled memories, approvals, system events and usage show up here.",
                palette::MUTED,
                2,
            );
            return out.finish();
        };
        let Some(turn) = self.turns.get(index) else {
            out.text("Selected turn unavailable", palette::MUTED, 2);
            out.link("\u{21a9} follow latest");
            return out.finish();
        };
        let first_line = |text: &str| text.lines().next().unwrap_or("").to_owned();

        out.text(&first_line(&turn.prompt), palette::TEXT, 0);
        if turn.usage.is_none() {
            out.text("in progress", palette::YELLOW, 0);
        }
        if self.selected_turn.is_some() {
            out.link("\u{21a9} back to latest");
        }

        let entries: Vec<_> = turn
            .memories
            .iter()
            .flat_map(|memory| {
                crate::ui::components::messages::recall_message::recall_entries(&memory.body)
            })
            .collect();
        out.section(
            &format!("Memories \u{b7} {}", entries.len()),
            entries.is_empty(),
        );
        for entry in &entries {
            if let Some(kind) = &entry.kind {
                let mut spans = vec![
                    Span::raw("  "),
                    Span::styled(kind.clone(), Style::default().fg(palette::TEXT)),
                ];
                if let Some(age) = &entry.header {
                    spans.push(Span::styled(
                        format!(" \u{b7} {age}"),
                        Style::default().fg(palette::FAINT),
                    ));
                }
                out.push(Line::from(spans), ClickTarget::None);
            }
            out.text(&entry.content, palette::MUTED, 4);
        }

        out.section(
            &format!("Approvals \u{b7} {}", turn.approvals.len()),
            turn.approvals.is_empty(),
        );
        for approval in &turn.approvals {
            let (glyph, color) = if approval.failed {
                ("\u{2717}", palette::RED)
            } else {
                ("\u{2713}", palette::GREEN)
            };
            out.push(
                Line::from(vec![
                    Span::styled(format!("  {glyph} "), Style::default().fg(color)),
                    Span::styled(
                        approval.tool_name.clone(),
                        Style::default().fg(palette::TEXT),
                    ),
                ]),
                ClickTarget::None,
            );
            // One row of arguments is enough to tell calls apart; the full
            // arguments are a click away on the transcript row.
            let parameters = first_line(&approval.parameters);
            if !parameters.is_empty() {
                out.push(
                    Line::from(Span::styled(
                        format!(
                            "    {}",
                            truncate_to_width(&parameters, usize::from(width.saturating_sub(4)))
                        ),
                        Style::default().fg(palette::MUTED),
                    )),
                    ClickTarget::None,
                );
            }
            // Sessions saved before v0.2.30 prefix the label with a mode emoji.
            let label = approval
                .label
                .trim_start_matches(|c: char| !c.is_ascii())
                .trim_start();
            if !label.is_empty() {
                out.text(label, palette::FAINT, 4);
            }
            if let Some(reason) = &approval.reason {
                out.text(&first_line(reason), palette::RED_MUTED, 4);
            }
        }

        out.section(
            &format!("System events \u{b7} {}", turn.system_events.len()),
            turn.system_events.is_empty(),
        );
        for event in &turn.system_events {
            out.text(&event.label, palette::TEXT, 2);
            let text = first_line(&event.text);
            if !text.is_empty() {
                out.text(&text, palette::MUTED, 4);
            }
        }

        out.section(
            &format!("Memory writes \u{b7} {}", turn.memory_writes.len()),
            turn.memory_writes.is_empty(),
        );
        for write in &turn.memory_writes {
            let (glyph, color) = match write.failed {
                Some(true) => ("\u{2717}", palette::RED),
                Some(false) => ("\u{2713}", palette::GREEN),
                None => ("\u{25d0}", palette::YELLOW),
            };
            let mut title = write.action.clone();
            if let Some(scope) = &write.scope {
                title.push_str(&format!(" \u{b7} {scope}"));
            }
            out.push(
                Line::from(vec![
                    Span::styled(format!("  {glyph} "), Style::default().fg(color)),
                    Span::styled(title, Style::default().fg(palette::TEXT)),
                ]),
                ClickTarget::None,
            );
            if let Some(content) = &write.content {
                out.text(&first_line(content), palette::MUTED, 4);
            }
            if let Some(result) = &write.result {
                out.text(&first_line(result), palette::FAINT, 4);
            }
        }

        out.section("Usage", false);
        if let Some(usage) = &turn.usage {
            let mut rows = vec![
                ("Input", grouped(usage.input)),
                ("Cached", grouped(usage.cached)),
                ("Output", grouped(usage.output)),
                ("Total", grouped(usage.total)),
            ];
            if let Some(recall) = usage.recall {
                rows.push(("Memories", recall.to_string()));
            }
            for (label, value) in rows {
                out.push(
                    Line::from(vec![
                        Span::styled(format!("  {label:<9}"), Style::default().fg(palette::FAINT)),
                        Span::styled(value, Style::default().fg(palette::TEXT)),
                    ]),
                    ClickTarget::None,
                );
            }
        } else {
            out.text("in progress", palette::YELLOW, 2);
        }
        out.finish()
    }

    /// Whether a section has anything worth showing. Empty sections are hidden
    /// entirely (title included) to keep the sidebar uncluttered.
    fn section_has_content(&self, key: SidebarSection, data: SidebarData<'_>) -> bool {
        match key {
            // Show when diagnostics exist or a live LSP is configured.
            SidebarSection::Diagnostics => data.lsp_configured || !data.diagnostics.is_empty(),
            SidebarSection::Todos => !data.todo_list.todos.is_empty(),
            SidebarSection::Tasks => !data.tasks.is_empty() || data.dream,
            SidebarSection::Agents => !data.agents.is_empty(),
        }
    }

    // -- section title helpers --

    fn section_title(&self, section: &super::SectionState, data: SidebarData<'_>) -> String {
        match section.key {
            SidebarSection::Agents => {
                let running = data
                    .agents
                    .iter()
                    .filter(|agent| {
                        matches!(
                            agent.status,
                            AgentStatus::Running | AgentStatus::WaitingForParent
                        )
                    })
                    .count();
                format!("Agents ({running} running, {} total)", data.agents.len())
            }
            SidebarSection::Tasks => {
                if data.tasks.is_empty() {
                    "Tasks".to_string()
                } else {
                    let running = data
                        .tasks
                        .iter()
                        .filter(|t| t.status == TaskStatus::Running)
                        .count();
                    format!("Tasks ({running} running, {} total)", data.tasks.len())
                }
            }
            SidebarSection::Diagnostics => {
                if !data.lsp_configured && data.diagnostics.is_empty() {
                    "Diagnostics".to_string()
                } else {
                    // Compact counts (only non-zero) so the title fits the
                    // narrow sidebar: e.g. "Diagnostics (2E 5W 12L)".
                    let count = |s| data.diagnostics.iter().filter(|d| d.severity == s).count();
                    let mut parts = Vec::new();
                    for (n, letter) in [
                        (count(Severity::Error), 'E'),
                        (count(Severity::Warning), 'W'),
                        (count(Severity::Lint), 'L'),
                    ] {
                        if n > 0 {
                            parts.push(format!("{n}{letter}"));
                        }
                    }
                    if parts.is_empty() {
                        "Diagnostics".to_string()
                    } else {
                        format!("Diagnostics ({})", parts.join(" "))
                    }
                }
            }
            SidebarSection::Todos => {
                let pending = data
                    .todo_list
                    .todos
                    .iter()
                    .filter(|t| t.status == TodoStatus::Pending)
                    .count();
                let done = data
                    .todo_list
                    .todos
                    .iter()
                    .filter(|t| t.status == TodoStatus::Completed)
                    .count();
                if data.todo_list.todos.is_empty() {
                    "Todos".to_string()
                } else {
                    format!("Todos ({pending} pending, {done} done)")
                }
            }
        }
    }

    fn make_title_line(
        &self,
        title: &str,
        section: SidebarSection,
        collapsed: bool,
    ) -> Line<'static> {
        let _ = section;
        heading(title, Some(collapsed))
    }

    // -- per-section content renderers --

    fn render_attention(
        &self,
        lines: &mut Vec<Line<'static>>,
        targets: &mut Vec<ClickTarget>,
        width: u16,
        data: SidebarData<'_>,
    ) {
        let failed_providers = data
            .provider_models
            .iter()
            .filter(|provider| provider.state == ProviderModelState::Failed)
            .count();
        let servers: Vec<_> = data
            .mcp_servers
            .iter()
            .filter(|server| !matches!(server.state, McpConnectionState::Connected { .. }))
            .collect();
        if failed_providers == 0 && servers.is_empty() {
            return;
        }
        lines.push(Line::default());
        targets.push(ClickTarget::None);
        lines.push(heading("Attention", None));
        targets.push(ClickTarget::None);
        if failed_providers > 0 {
            lines.push(Line::from(Span::styled(
                format!(
                    "  ! {failed_providers} provider{} failed",
                    if failed_providers == 1 { "" } else { "s" }
                ),
                Style::default().fg(palette::RED),
            )));
            targets.push(ClickTarget::Providers);
        }
        for (index, server) in servers.into_iter().enumerate() {
            let (message, color) = match &server.state {
                McpConnectionState::Connecting => (
                    format!("  \u{25cc} {} connecting…", server.name),
                    palette::YELLOW,
                ),
                McpConnectionState::Failed { error } => (
                    format!("  ! {} failed — {error}", server.name),
                    palette::RED,
                ),
                McpConnectionState::Connected { .. } => continue,
            };
            for chunk in wrap_to_width(&message, usize::from(width).max(1)) {
                lines.push(Line::from(Span::styled(chunk, Style::default().fg(color))));
                targets.push(ClickTarget::McpServer(index));
            }
        }
    }

    fn render_diagnostics(
        &self,
        lines: &mut Vec<Line<'static>>,
        targets: &mut Vec<ClickTarget>,
        width: u16,
        diagnostics: &[Diagnostic],
        lsp_configured: bool,
    ) {
        if !lsp_configured && diagnostics.is_empty() {
            lines.push(Line::from(Span::styled(
                "  No diagnostics configured",
                Style::default().fg(palette::MUTED),
            )));
            targets.push(ClickTarget::None);
            return;
        }
        if diagnostics.is_empty() {
            lines.push(Line::from(Span::styled(
                "  No issues detected",
                Style::default().fg(palette::GREEN),
            )));
            targets.push(ClickTarget::None);
            return;
        }

        let mut sorted: Vec<&Diagnostic> = diagnostics.iter().collect();
        sorted.sort_by_key(|d| d.severity);
        let msg_max = (width.saturating_sub(4)) as usize; // 4-char indent

        for (i, d) in sorted.iter().enumerate() {
            let (severity_icon, severity_color) = match d.severity {
                Severity::Error => ("E", palette::RED),
                Severity::Warning => ("W", palette::YELLOW),
                Severity::Lint => ("L", palette::MUTED),
                Severity::Info => ("I", palette::BLUE),
            };

            // Show just basename:line so it fits.
            let file = std::path::Path::new(&d.file)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| d.file.clone());
            let loc = if d.line > 0 {
                format!("{file}:{}", d.line)
            } else {
                file
            };

            // Line 1: "  E basename:line" (no message on this line)
            let header = Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    severity_icon,
                    Style::default()
                        .fg(severity_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(loc, Style::default().fg(palette::MUTED)),
            ]);
            lines.push(header);
            targets.push(ClickTarget::Diagnostic(i));

            // Line 2+: "    message text" wrapped
            let msg_chunks = wrap_to_width(&d.message, msg_max);
            for chunk in &msg_chunks {
                lines.push(Line::from(vec![
                    Span::raw("    "),
                    Span::styled(chunk.clone(), Style::default().fg(palette::TEXT)),
                ]));
                targets.push(ClickTarget::None);
            }
        }
    }

    fn render_todos(
        &self,
        lines: &mut Vec<Line<'static>>,
        targets: &mut Vec<ClickTarget>,
        width: u16,
        todo_list: &TodoList,
    ) {
        if todo_list.todos.is_empty() {
            lines.push(Line::from(Span::styled(
                "  No todos",
                Style::default().fg(palette::MUTED),
            )));
            targets.push(ClickTarget::None);
            return;
        }

        let mut sorted: Vec<&crate::todos::Todo> = todo_list.todos.iter().collect();
        sorted.sort_by_key(|t| todo_status_order(&t.status));

        for (i, todo) in sorted.iter().enumerate() {
            let (icon, color) = match todo.status {
                TodoStatus::Pending => (TodoStatus::Pending.icon(), palette::MUTED),
                TodoStatus::InProgress => (TodoStatus::InProgress.icon(), palette::YELLOW),
                TodoStatus::Completed => (TodoStatus::Completed.icon(), palette::GREEN),
                TodoStatus::Cancelled => (TodoStatus::Cancelled.icon(), palette::RED),
            };

            let title_style = Style::default().fg(palette::TEXT);
            let cont_style = Style::default().fg(palette::MUTED);

            let prefix_spans: Vec<Span<'static>> = vec![
                Span::raw("  "),
                Span::styled(
                    format!("[{icon}]"),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
            ];
            let prefix_width = spans_width(&prefix_spans);

            let line_count_before = lines.len();
            wrapped_item(
                lines,
                prefix_spans,
                &todo.title,
                width,
                prefix_width,
                CONT_INDENT,
                title_style,
                cont_style,
            );
            for _ in 0..(lines.len() - line_count_before) {
                targets.push(ClickTarget::TodoItem(i));
            }
        }
    }

    fn render_tasks(
        &self,
        lines: &mut Vec<Line<'static>>,
        targets: &mut Vec<ClickTarget>,
        width: u16,
        tasks: &[SidebarTaskSnapshot],
    ) {
        if tasks.is_empty() {
            lines.push(Line::from(Span::styled(
                "  No background tasks",
                Style::default().fg(palette::MUTED),
            )));
            targets.push(ClickTarget::None);
            return;
        }

        for task in tasks {
            let (icon, color) = match task.status {
                TaskStatus::Running => ("▶", palette::YELLOW),
                TaskStatus::Completed => ("✓", palette::GREEN),
                TaskStatus::Failed => ("✗", palette::RED),
                TaskStatus::Killed => ("⊘", palette::MUTED),
            };

            let expanded = self.task_expanded(task.id);
            let arrow = if expanded { "▾" } else { "▸" };
            let elapsed = format_duration_secs(task.elapsed);
            let title_style = Style::default().fg(palette::TEXT);
            let cont_style = Style::default().fg(palette::MUTED);

            let prefix_spans: Vec<Span<'static>> = vec![
                Span::raw("  "),
                Span::styled(
                    icon.to_string(),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" {arrow} #{} ", task.id),
                    Style::default().fg(palette::MUTED),
                ),
            ];
            let prefix_width = spans_width(&prefix_spans);

            // Header line(s): clickable to toggle the output view.
            let line_count_before = lines.len();
            wrapped_item(
                lines,
                prefix_spans,
                &format!("{} ({elapsed})", task.name),
                width,
                prefix_width,
                CONT_INDENT,
                title_style,
                cont_style,
            );
            for _ in 0..(lines.len() - line_count_before) {
                targets.push(ClickTarget::Task(task.id));
            }

            if expanded {
                self.render_task_output(lines, targets, width, task);
            }
        }
    }

    fn render_agents(
        &self,
        lines: &mut Vec<Line<'static>>,
        targets: &mut Vec<ClickTarget>,
        width: u16,
        agents: &[AgentSnapshot],
    ) {
        for agent in agents {
            let (icon, color) = match agent.status {
                AgentStatus::Running | AgentStatus::WaitingForParent => ("▶", palette::YELLOW),
                AgentStatus::Completed => ("✓", palette::GREEN),
                AgentStatus::Failed => ("✗", palette::RED),
                AgentStatus::Cancelled => ("⊘", palette::MUTED),
            };
            let prefix_spans = vec![
                Span::raw("  "),
                Span::styled(
                    icon.to_string(),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" #{} ", agent.id),
                    Style::default().fg(palette::MUTED),
                ),
            ];
            let prefix_width = spans_width(&prefix_spans);
            // While a sub-agent runs, its current phase (including the memory
            // model's association pass) is shown next to the elapsed time.
            let phase = if agent.status == AgentStatus::WaitingForParent {
                " · waiting for parent".to_string()
            } else {
                agent
                    .phase
                    .map(|phase| format!(" · {}", phase.label()))
                    .unwrap_or_default()
            };
            let before = lines.len();
            wrapped_item(
                lines,
                prefix_spans,
                &format!(
                    "{} ({}){phase}",
                    agent.name,
                    format_duration_secs(agent.elapsed)
                ),
                width,
                prefix_width,
                CONT_INDENT,
                Style::default().fg(palette::TEXT),
                Style::default().fg(palette::MUTED),
            );
            for _ in 0..(lines.len() - before) {
                targets.push(ClickTarget::Agent(agent.id));
            }
        }
    }

    /// The expanded output view under a task header: exit code (when
    /// finished) and the last few output lines.
    fn render_task_output(
        &self,
        lines: &mut Vec<Line<'static>>,
        targets: &mut Vec<ClickTarget>,
        width: u16,
        task: &SidebarTaskSnapshot,
    ) {
        let dim = Style::default().fg(palette::MUTED);
        let text_style = Style::default().fg(palette::MUTED);
        let budget = (width.saturating_sub(6) as usize).max(8);

        if let Some(code) = task.exit_code {
            lines.push(Line::from(Span::styled(format!("     exit {code}"), dim)));
            targets.push(ClickTarget::None);
        }

        let Some(output) = &task.output else {
            return;
        };
        if output.lines.is_empty() {
            lines.push(Line::from(Span::styled("     (no output)", dim)));
            targets.push(ClickTarget::None);
            return;
        }
        if output.omitted_lines > 0 {
            lines.push(Line::from(Span::styled(
                format!("     … {} earlier lines", output.omitted_lines),
                dim,
            )));
            targets.push(ClickTarget::None);
        }
        for out_line in &output.lines {
            lines.push(Line::from(vec![
                Span::raw("     "),
                Span::styled(truncate_to_width(out_line, budget), text_style),
            ]));
            targets.push(ClickTarget::None);
        }
    }
}

// -- helpers --

/// Wraps `message` text to fit within `max_width`. The first line gets
/// `prefix_spans` prepended; continuation lines use `indent` and
/// `cont_style`.
#[allow(clippy::too_many_arguments)]
fn wrapped_item(
    lines: &mut Vec<Line<'static>>,
    prefix_spans: Vec<Span<'static>>,
    message: &str,
    max_width: u16,
    prefix_width: u16,
    indent: &str,
    first_style: Style,
    cont_style: Style,
) {
    if max_width <= prefix_width {
        lines.push(Line::from(prefix_spans));
        return;
    }

    let msg_max = (max_width - prefix_width) as usize;
    let chunks = wrap_to_width(message, msg_max);

    for (i, chunk) in chunks.iter().enumerate() {
        if i == 0 {
            let mut spans = prefix_spans.clone();
            spans.push(Span::styled(chunk.clone(), first_style));
            lines.push(Line::from(spans));
        } else {
            lines.push(Line::from(vec![
                Span::raw(indent.to_string()),
                Span::styled(chunk.clone(), cont_style),
            ]));
        }
    }
}

/// Total display width of a slice of spans.
fn spans_width(spans: &[Span<'_>]) -> u16 {
    spans.iter().map(|s| s.width() as u16).sum()
}

/// Ordering key for TodoStatus (Pending < InProgress < Completed < Cancelled).
pub(crate) fn todo_status_order(s: &TodoStatus) -> u8 {
    match s {
        TodoStatus::Pending => 0,
        TodoStatus::InProgress => 1,
        TodoStatus::Completed => 2,
        TodoStatus::Cancelled => 3,
    }
}

/// A section heading: muted and bold, with a fold arrow when collapsible.
fn heading(title: &str, collapsed: Option<bool>) -> Line<'static> {
    let arrow = match collapsed {
        Some(true) => "\u{25b8} ",
        Some(false) => "\u{25be} ",
        None => "",
    };
    Line::from(vec![
        Span::styled(arrow, Style::default().fg(palette::FAINT)),
        Span::styled(
            title.to_owned(),
            Style::default()
                .fg(palette::MUTED)
                .add_modifier(Modifier::BOLD),
        ),
    ])
}

/// `1452930` → `1,452,930`.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Line builder for the Details page: every piece of text wraps to the
/// sidebar width at a fixed indent instead of being cut off.
struct DetailLines {
    width: u16,
    lines: Vec<Line<'static>>,
    targets: Vec<ClickTarget>,
}

impl DetailLines {
    fn new(width: u16) -> Self {
        Self {
            width,
            lines: Vec::new(),
            targets: Vec::new(),
        }
    }

    fn push(&mut self, line: Line<'static>, target: ClickTarget) {
        self.lines.push(line);
        self.targets.push(target);
    }

    fn text(&mut self, text: &str, color: ratatui::style::Color, indent: u16) {
        let pad = " ".repeat(usize::from(indent));
        let room = usize::from(self.width.saturating_sub(indent)).max(1);
        for line in text.lines() {
            for chunk in wrap_to_width(line, room) {
                self.push(
                    Line::from(Span::styled(
                        format!("{pad}{chunk}"),
                        Style::default().fg(color),
                    )),
                    ClickTarget::None,
                );
            }
        }
    }

    fn link(&mut self, label: &str) {
        self.push(
            Line::from(Span::styled(
                label.to_owned(),
                Style::default().fg(palette::BLUE),
            )),
            ClickTarget::Latest,
        );
    }

    /// A blank row, the heading, and `none` when the section is empty, so an
    /// empty section reads as "nothing happened" rather than "not shown".
    fn section(&mut self, title: &str, empty: bool) {
        self.push(Line::default(), ClickTarget::None);
        self.push(heading(title, None), ClickTarget::None);
        if empty {
            self.text("none", palette::FAINT, 2);
        }
    }

    fn finish(self) -> (Vec<Line<'static>>, Vec<ClickTarget>) {
        (self.lines, self.targets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::{SidebarTaskOutput, SidebarTaskSnapshot};
    use std::time::Duration;

    fn buffer_text(buf: &Buffer) -> String {
        let mut text = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    fn render_status(
        sidebar: &mut Sidebar,
        area: Rect,
        providers: &[ProviderModelStatus],
        servers: &[McpServerStatus],
    ) -> Buffer {
        let mut buffer = Buffer::empty(area);
        sidebar.render(
            area,
            &mut buffer,
            &[],
            false,
            servers,
            providers,
            "",
            &["hidden-skill".into()],
            &TodoList::default(),
            &[],
            &[],
            false,
        );
        buffer
    }

    #[test]
    fn status_shows_identity_counts_and_attention_without_inventory() {
        let mut sidebar = Sidebar::new();
        sidebar.session_title = "Session title".into();
        sidebar.model = "test-model".into();
        let providers = vec![
            ProviderModelStatus {
                name: "healthy-provider".into(),
                state: ProviderModelState::Ready { model_count: 5 },
            },
            ProviderModelStatus {
                name: "broken-provider".into(),
                state: ProviderModelState::Failed,
            },
        ];
        let servers = vec![
            McpServerStatus {
                name: "healthy-server".into(),
                state: McpConnectionState::Connected { tool_count: 3 },
            },
            McpServerStatus::connecting("pending-server"),
            McpServerStatus {
                name: "broken-server".into(),
                state: McpConnectionState::Failed {
                    error: "invalid JSON".into(),
                },
            },
        ];
        let buffer = render_status(&mut sidebar, Rect::new(0, 0, 60, 20), &providers, &servers);
        let text = buffer_text(&buffer);
        for expected in [
            "Session title",
            "test-model",
            "Providers 2 · Skills 1 · MCP 3",
            "Attention",
            "1 provider failed",
            "pending-server connecting",
            "broken-server failed",
            "invalid JSON",
            "providers",
            "skills",
            "MCP",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        for inventory in [
            "healthy-provider",
            "broken-provider",
            "healthy-server",
            "hidden-skill",
        ] {
            assert!(!text.contains(inventory), "inventory leaked: {text}");
        }
        assert!(
            sidebar
                .click_map
                .iter()
                .any(|target| matches!(target, ClickTarget::Model))
        );
        assert!(
            sidebar
                .click_map
                .iter()
                .any(|target| matches!(target, ClickTarget::Providers))
        );
        assert!(
            sidebar
                .click_map
                .iter()
                .any(|target| matches!(target, ClickTarget::McpServer(_)))
        );
    }

    #[test]
    fn tab_hover_paints_only_the_hovered_tab() {
        let mut sidebar = Sidebar::new();
        sidebar.set_pointer_rows(Some((0, 1)), None, palette::SURFACE_HOVER);
        let buffer = render_status(&mut sidebar, Rect::new(0, 0, 40, 8), &[], &[]);
        let hover = sidebar.pointer_hover_background;
        // Status occupies the left half of the inner row, Details the right.
        assert_ne!(buffer[(5, 0)].bg, hover);
        assert_eq!(buffer[(30, 0)].bg, hover);
    }

    #[test]
    fn wrapped_attention_entry_hovers_as_one_item() {
        let mut sidebar = Sidebar::new();
        let failed = |name: &str| McpServerStatus {
            name: name.into(),
            state: McpConnectionState::Failed {
                error: "initialize failed: MCP call to 'initialize' timed out after 30s".into(),
            },
        };
        let servers = [failed("first"), failed("second")];
        render_status(&mut sidebar, Rect::new(0, 0, 32, 30), &[], &servers);
        let rows = |index| {
            sidebar
                .click_map
                .iter()
                .enumerate()
                .filter(|(_, target)| **target == ClickTarget::McpServer(index))
                .map(|(row, _)| row as u16)
                .collect::<Vec<_>>()
        };
        let (first, second) = (rows(0), rows(1));
        assert!(first.len() > 1, "entry should wrap: {first:?}");
        sidebar.set_pointer_rows(Some((first[0], 0)), None, palette::SURFACE_HOVER);
        let buffer = render_status(&mut sidebar, Rect::new(0, 0, 32, 30), &[], &servers);
        let hover = sidebar.pointer_hover_background;
        for row in &first {
            assert_eq!(
                buffer[(5, *row)].bg,
                hover,
                "row {row} of the hovered entry"
            );
        }
        for row in &second {
            assert_ne!(buffer[(5, *row)].bg, hover, "row {row} of the next entry");
        }
    }

    #[test]
    fn navigation_stays_fixed_when_scrolled_and_hovered() {
        let mut sidebar = Sidebar::new();
        sidebar.pointer_hover_row = Some(0);
        sidebar.scroll_offset = 100;
        let servers: Vec<_> = (0..20)
            .map(|index| McpServerStatus::connecting(format!("server-{index}")))
            .collect();
        let buffer = render_status(&mut sidebar, Rect::new(0, 0, 40, 8), &[], &servers);
        assert!(matches!(sidebar.click_map.first(), Some(ClickTarget::Tabs)));
        assert!(matches!(
            sidebar.click_map.last(),
            Some(ClickTarget::ManagementLinks)
        ));
        assert_eq!(sidebar.click_map.len(), 8);
        assert!(buffer_text(&buffer).contains("Now"));
        assert!(buffer_text(&buffer).contains("Turns"));
        assert!(buffer_text(&buffer).contains("providers"));
        assert_eq!(buffer[(1, 0)].bg, sidebar.pointer_hover_background);
    }

    #[test]
    fn details_follow_latest_or_selected_turn_with_all_recorded_context() {
        use super::super::turns::{
            ApprovalSummary, MemoryWriteSummary, RecallSummary, SystemEventSummary, TurnSummary,
            TurnUsage,
        };
        let mut sidebar = Sidebar::new();
        let turn = TurnSummary {
            start_index: 0,
            end_index: 8,
            prompt: "historical prompt".into(),
            memories: vec![RecallSummary {
                entry_index: 1,
                body: "recalled context".into(),
                count: 2,
            }],
            approvals: vec![ApprovalSummary {
                entry_index: 2,
                tool_name: "command".into(),
                parameters: "original arguments".into(),
                label: "approved".into(),
                reason: Some("explicit permission".into()),
                failed: true,
            }],
            system_events: vec![SystemEventSummary {
                entry_index: 3,
                label: "Compaction".into(),
                text: "compacted history\nhidden system continuation".into(),
            }],
            memory_writes: vec![MemoryWriteSummary {
                entry_index: 4,
                action: "remember".into(),
                content: Some("durable fact\nhidden memory continuation".into()),
                scope: Some("project".into()),
                result: None,
                failed: None,
            }],
            usage: Some(TurnUsage {
                input: 10,
                cached: 4,
                output: 5,
                total: 15,
                recall: Some(2),
            }),
        };
        let mut latest = turn.clone();
        latest.prompt = "latest prompt".into();
        sidebar.turns = vec![turn, latest];
        let (lines, targets) = sidebar.build_details_lines(120);
        let text = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(lines.len(), targets.len());
        assert!(!text.contains("back to latest"));
        assert!(text.contains("latest prompt"));
        assert!(!text.contains("historical prompt"));
        sidebar.selected_turn = Some(0);
        let (lines, targets) = sidebar.build_details_lines(120);
        let text = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(lines.len(), targets.len());
        for expected in [
            "↩ back to latest",
            "historical prompt",
            "recalled context",
            "original arguments",
            "  ✗ command",
            "    approved",
            "    explicit permission",
            "Compaction",
            "compacted history",
            "  ◐ remember · project",
            "durable fact",
            "  Input    10",
            "  Cached   4",
            "  Output   5",
            "  Total    15",
            "  Memories 2",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("latest prompt"));
        for title in [
            "Memories · 1",
            "Approvals · 1",
            "System events · 1",
            "Memory writes · 1",
            "Usage",
        ] {
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| line.to_string() == title)
                    .count(),
                1
            );
        }
        assert!(!text.contains("hidden system continuation"));
        assert!(!text.contains("hidden memory continuation"));
        sidebar.turns[0].usage = None;
        sidebar.turns[0].memories.clear();
        sidebar.turns[0].approvals.clear();
        sidebar.turns[0].system_events.clear();
        sidebar.turns[0].memory_writes.clear();
        let (lines, _) = sidebar.build_details_lines(30);
        assert_eq!(lines[0].to_string(), "historical prompt");
        assert_eq!(lines[1].to_string(), "in progress");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.to_string() == "  none")
                .count(),
            4
        );
        assert_eq!(lines.last().unwrap().to_string(), "  in progress");
    }

    #[test]
    fn details_handles_empty_and_invalid_selection() {
        let mut sidebar = Sidebar::new();
        sidebar.page = SidebarPage::Turns;
        let (lines, targets) = sidebar.build_details_lines(30);
        assert!(lines[0].to_string().starts_with("  No turns yet"));
        assert_eq!(lines.len(), targets.len());
        sidebar.selected_turn = Some(9);
        let (lines, targets) = sidebar.build_details_lines(30);
        assert_eq!(lines[0].to_string(), "  Selected turn unavailable");
        assert!(matches!(targets.last(), Some(ClickTarget::Latest)));
    }

    #[test]
    fn hidden_and_empty_sidebar_clear_rendered_hit_targets() {
        let mut sidebar = Sidebar::new();
        let area = Rect::new(10, 2, 32, 20);
        let mut buffer = Buffer::empty(area);
        let todos = crate::todos::TodoList::default();
        let render = |sidebar: &mut Sidebar, area, buffer: &mut Buffer| {
            sidebar.render(
                area,
                buffer,
                &[],
                false,
                &[],
                &[],
                "",
                &[],
                &todos,
                &[],
                &[],
                false,
            );
        };

        assert_eq!(sidebar.area(), None);
        render(&mut sidebar, area, &mut buffer);
        assert_eq!(sidebar.area(), Some(area));
        assert!(!sidebar.click_map.is_empty());
        sidebar.scroll_by(3);
        sidebar.hide();
        assert_eq!(sidebar.area(), None);
        assert!(sidebar.click_map.is_empty());
        assert_eq!(sidebar.scroll_offset(), 3);

        render(&mut sidebar, area, &mut buffer);
        assert_eq!(sidebar.area(), Some(area));
        for empty_area in [Rect::new(10, 2, 1, 20), Rect::new(10, 2, 32, 0)] {
            render(&mut sidebar, empty_area, &mut buffer);
            assert_eq!(sidebar.area(), None);
            assert!(sidebar.click_map.is_empty());
        }
    }

    #[test]
    fn wrapped_todo_rows_share_the_same_click_target() {
        let mut sidebar = Sidebar::new();
        let area = Rect::new(0, 0, 20, 20);
        let mut buf = Buffer::empty(area);
        let mut todos = crate::todos::TodoList::default();
        todos.add(
            "a todo title long enough to wrap onto another row".to_string(),
            None,
        );

        sidebar.render(
            area,
            &mut buf,
            &[],
            false,
            &[],
            &[],
            "",
            &[],
            &todos,
            &[],
            &[],
            false,
        );

        let clickable_rows = sidebar
            .click_map
            .iter()
            .filter(|target| matches!(target, ClickTarget::TodoItem(0)))
            .count();
        assert!(clickable_rows >= 2, "click map: {:?}", sidebar.click_map);
    }

    #[test]
    fn running_dream_shows_with_background_tasks_only_while_active() {
        let render = |dream: bool| {
            let mut sidebar = Sidebar::new();
            let area = Rect::new(0, 0, Sidebar::needed_width(), 10);
            let mut buf = Buffer::empty(area);
            sidebar.render(
                area,
                &mut buf,
                &[],
                false,
                &[],
                &[],
                "",
                &[],
                &crate::todos::TodoList::default(),
                &[],
                &[],
                dream,
            );
            buffer_text(&buf)
        };

        let active = render(true);
        assert!(active.contains("Tasks"), "got:\n{active}");
        assert!(active.contains("Dream"), "got:\n{active}");
        assert!(!active.contains("No background tasks"), "got:\n{active}");
        let idle = render(false);
        assert!(!idle.contains("Dream"), "got:\n{idle}");
        assert!(!idle.contains("Tasks"), "got:\n{idle}");
    }

    #[test]
    fn tasks_section_renders_above_diagnostics() {
        let mut sidebar = Sidebar::new();
        let area = Rect::new(0, 0, 32, 40);
        let mut buf = Buffer::empty(area);
        let tasks = vec![SidebarTaskSnapshot {
            id: 7,
            name: "cargo watch build monitor".to_string(),
            status: crate::tasks::TaskStatus::Running,
            exit_code: None,
            elapsed: Duration::from_secs(75),
            output: None,
        }];

        // `lsp_configured: true` keeps the (otherwise empty) diagnostics
        // section visible so the ordering assertion below has both sections.
        sidebar.render(
            area,
            &mut buf,
            &[],
            true,
            &[],
            &[],
            "",
            &[],
            &crate::todos::TodoList::default(),
            &tasks,
            &[],
            false,
        );

        let text = buffer_text(&buf);
        assert!(text.contains("Tasks (1 running, 1 total)"), "got:\n{text}");
        assert!(text.contains("#7"), "got:\n{text}");
        assert!(text.contains("1m15s"), "got:\n{text}");
        let tasks_pos = text.find("Tasks").expect("tasks section");
        let diag_pos = text.find("Diagnostics").expect("diagnostics section");
        assert!(tasks_pos < diag_pos, "Tasks must render above Diagnostics");
    }

    #[test]
    fn expanded_task_shows_output_tail_and_exit_code() {
        let mut sidebar = Sidebar::new();
        sidebar.toggle_task(3);
        let area = Rect::new(0, 0, 32, 40);
        let mut buf = Buffer::empty(area);
        let tasks = vec![SidebarTaskSnapshot {
            id: 3,
            name: "build".to_string(),
            status: crate::tasks::TaskStatus::Failed,
            exit_code: Some(101),
            elapsed: Duration::from_secs(9),
            output: Some(SidebarTaskOutput {
                lines: (4..=13).map(|i| format!("line {i}")).collect(),
                omitted_lines: 3,
            }),
        }];

        sidebar.render(
            area,
            &mut buf,
            &[],
            false,
            &[],
            &[],
            "",
            &[],
            &crate::todos::TodoList::default(),
            &tasks,
            &[],
            false,
        );

        let text = buffer_text(&buf);
        assert!(text.contains("exit 101"), "got:\n{text}");
        // Only the last 10 lines show, with an earlier-lines marker.
        assert!(text.contains("3 earlier lines"), "got:\n{text}");
        assert!(text.contains("line 13"), "got:\n{text}");
        assert!(!text.contains("line 2 "), "got:\n{text}");

        // Collapsing hides the output again.
        sidebar.toggle_task(3);
        let mut buf2 = Buffer::empty(area);
        sidebar.render(
            area,
            &mut buf2,
            &[],
            false,
            &[],
            &[],
            "",
            &[],
            &crate::todos::TodoList::default(),
            &tasks,
            &[],
            false,
        );
        assert!(!buffer_text(&buf2).contains("exit 101"));
    }

    #[test]
    fn waiting_agent_uses_existing_phase_text() {
        let sidebar = Sidebar::new();
        let mut lines = Vec::new();
        let mut targets = Vec::new();
        sidebar.render_agents(
            &mut lines,
            &mut targets,
            80,
            &[AgentSnapshot {
                settings: None,
                id: 2,
                name: "reviewer".into(),
                prompt: "review".into(),
                status: AgentStatus::WaitingForParent,
                elapsed: Duration::ZERO,
                result: None,
                phase: Some(crate::runner::RunnerPhase::Associating),
                pending_question: Some("question".into()),
                message_summary: String::new(),
            }],
        );
        let text = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("waiting for parent"));
        assert!(!text.contains("associating"));
        assert_eq!(lines.len(), targets.len());
    }

    #[test]
    fn agents_section_shows_live_status_and_label() {
        let mut sidebar = Sidebar::new();
        // Wide enough that the agent row stays on one line, so the phase
        // suffix can be asserted verbatim.
        let area = Rect::new(0, 0, 60, 20);
        let mut buf = Buffer::empty(area);
        let agents = vec![crate::agents::AgentSnapshot {
            settings: None,
            id: 2,
            name: "Review diagnostics".to_string(),
            prompt: "review diagnostics".to_string(),
            status: crate::agents::AgentStatus::Running,
            elapsed: Duration::from_secs(3),
            result: None,
            phase: Some(crate::runner::RunnerPhase::Associating),
            pending_question: None,
            message_summary: String::new(),
        }];

        sidebar.render(
            area,
            &mut buf,
            &[],
            false,
            &[],
            &[],
            "",
            &[],
            &crate::todos::TodoList::default(),
            &[],
            &agents,
            false,
        );

        let text = buffer_text(&buf);
        assert!(text.contains("Agents (1 running, 1 total)"), "got:\n{text}");
        assert!(text.contains("#2 Review diagnostics"), "got:\n{text}");
        // The child's live phase rides along with its row, so a sub-agent
        // associating memories is visible without opening its panel.
        assert!(text.contains("· associating"), "got:\n{text}");
    }
}
