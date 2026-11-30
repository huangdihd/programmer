// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! Dream presentation only. The adapter owns typed audit data; the application
//! still owns conflict checking and rollback authorization.
use super::*;
use crate::ui::components::messages::assistant::text::render_read_only_markdown;
use crate::ui::markdown_theme::palette;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::Position,
    style::{Color, Modifier},
    text::{Span, Text},
};

const ITEM_HEIGHT: u16 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DreamStatusTone {
    Pending,
    Applied,
    Failed,
    Neutral,
}

impl DreamStatusTone {
    fn color(self) -> Color {
        match self {
            Self::Pending => palette::YELLOW,
            Self::Applied => palette::GREEN,
            Self::Failed => palette::RED,
            Self::Neutral => palette::MUTED,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DreamPresentation {
    pub status: String,
    pub tone: DreamStatusTone,
    pub detail_lines: Vec<Line<'static>>,
    pub metadata: String,
    pub sources: String,
}

#[derive(Debug, Default)]
pub(super) struct DreamState {
    presentations: BTreeMap<String, DreamPresentation>,
    pub(super) metadata_expanded: bool,
    pub(super) sources_expanded: bool,
    offset: usize,
    timeline: Rect,
    rows: Rect,
    details: Rect,
    metadata: Rect,
    sources: Rect,
    confirm: Rect,
    cancel: Rect,
    cached_details: Option<DreamDetailsCache>,
    #[cfg(test)]
    detail_builds: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct DreamDetailsKey {
    id: String,
    width: u16,
    sources: bool,
    metadata: bool,
}

#[derive(Debug)]
struct DreamDetailsCache {
    key: DreamDetailsKey,
    // Each logical line keeps Ratatui's word wrapping, style and alignment.
    // Prefix offsets let scrolling skip off-screen lines without reflowing them.
    paragraphs: Vec<(usize, u16, Paragraph<'static>)>,
    height: usize,
}

impl DreamDetailsCache {
    fn new(key: DreamDetailsKey, lines: Vec<Line<'static>>) -> Self {
        let mut height = 0;
        let paragraphs = lines
            .into_iter()
            .map(|line| {
                let paragraph = Paragraph::new(line)
                    .style(Style::default().fg(palette::TEXT))
                    .wrap(Wrap { trim: false });
                let line_height = paragraph.line_count(key.width).min(usize::from(u16::MAX)) as u16;
                let start = height;
                height += usize::from(line_height);
                (start, line_height, paragraph)
            })
            .collect();
        Self {
            key,
            paragraphs,
            height,
        }
    }

    fn render(&self, area: Rect, buffer: &mut Buffer, scroll: u16) {
        let start = usize::from(scroll);
        let end = start + usize::from(area.height);
        let first = self
            .paragraphs
            .partition_point(|(top, height, _)| top + usize::from(*height) <= start);
        for (top, height, paragraph) in &self.paragraphs[first..] {
            if *top >= end {
                break;
            }
            let offset = start.saturating_sub(*top) as u16;
            let row = top.saturating_sub(start) as u16;
            let target = Rect::new(
                area.x,
                area.y + row,
                area.width,
                height.saturating_sub(offset).min(area.height - row),
            );
            if offset == 0 {
                paragraph.render(target, buffer);
            } else {
                paragraph.clone().scroll((offset, 0)).render(target, buffer);
            }
        }
    }
}

impl ActivityPanel {
    pub fn set_dream_presentations(&mut self, presentations: BTreeMap<String, DreamPresentation>) {
        if self.dream.presentations != presentations {
            self.invalidate_dream_details();
            self.dream.presentations = presentations;
        }
    }

    pub(super) fn invalidate_dream_details(&mut self) {
        self.dream.cached_details = None;
    }

    pub(super) fn handle_dream_mouse(&mut self, event: MouseEvent) -> ActivityAction {
        let target = self.dream_mouse_target(Position::new(event.column, event.row));
        match event.kind {
            MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left) => {
                self.set_mouse_hover(target)
            }
            MouseEventKind::Down(MouseButton::Left) => self.begin_mouse_press(target),
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(target) = self.finish_mouse_press(target) {
                    return self.activate_dream_mouse_target(target, event.modifiers);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if self.confirmation.is_some() {
                    self.scroll_details(if event.kind == MouseEventKind::ScrollUp {
                        KeyCode::Up
                    } else {
                        KeyCode::Down
                    });
                } else if matches!(
                    target,
                    Some(
                        ActivityMouseTarget::DreamTimeline
                            | ActivityMouseTarget::DreamRun(_)
                            | ActivityMouseTarget::DreamDetails
                            | ActivityMouseTarget::DreamSources
                            | ActivityMouseTarget::DreamMetadata
                    )
                ) {
                    self.search
                        .handle_key(KeyEvent::new(KeyCode::Enter, event.modifiers));
                    self.details_focused = matches!(
                        target,
                        Some(
                            ActivityMouseTarget::DreamDetails
                                | ActivityMouseTarget::DreamSources
                                | ActivityMouseTarget::DreamMetadata
                        )
                    );
                    let code = if event.kind == MouseEventKind::ScrollUp {
                        KeyCode::Up
                    } else {
                        KeyCode::Down
                    };
                    return self.handle_key(KeyEvent::new(code, event.modifiers));
                }
            }
            _ => {}
        }
        ActivityAction::None
    }

    fn dream_mouse_target(&self, position: Position) -> Option<ActivityMouseTarget> {
        if self.confirmation.is_some() {
            if self.dream.confirm.contains(position) {
                return Some(ActivityMouseTarget::DreamConfirm);
            }
            if self.dream.cancel.contains(position) {
                return Some(ActivityMouseTarget::DreamCancel);
            }
            return None;
        }
        if self.dream.rows.contains(position) {
            let index =
                self.dream.offset + usize::from((position.y - self.dream.rows.y) / ITEM_HEIGHT);
            return (index < self.visible_entries().len())
                .then_some(ActivityMouseTarget::DreamRun(index));
        }
        if self.dream.sources.contains(position) {
            return Some(ActivityMouseTarget::DreamSources);
        }
        if self.dream.metadata.contains(position) {
            return Some(ActivityMouseTarget::DreamMetadata);
        }
        if self.dream.timeline.contains(position) {
            Some(ActivityMouseTarget::DreamTimeline)
        } else if self.dream.details.contains(position) {
            Some(ActivityMouseTarget::DreamDetails)
        } else {
            None
        }
    }

    fn activate_dream_mouse_target(
        &mut self,
        target: ActivityMouseTarget,
        modifiers: crossterm::event::KeyModifiers,
    ) -> ActivityAction {
        if matches!(target, ActivityMouseTarget::DreamConfirm) {
            return self.handle_key(KeyEvent::new(KeyCode::Char('y'), modifiers));
        }
        if matches!(target, ActivityMouseTarget::DreamCancel) {
            return self.handle_key(KeyEvent::new(KeyCode::Char('n'), modifiers));
        }
        self.search
            .handle_key(KeyEvent::new(KeyCode::Enter, modifiers));
        match target {
            ActivityMouseTarget::DreamRun(index) => {
                self.details_focused = false;
                if index != self.selected {
                    self.selected = index;
                    self.pending_rollback = None;
                    self.reset_details();
                }
            }
            ActivityMouseTarget::DreamSources => {
                self.details_focused = true;
                self.dream.sources_expanded = !self.dream.sources_expanded;
            }
            ActivityMouseTarget::DreamMetadata => {
                self.details_focused = true;
                self.dream.metadata_expanded = !self.dream.metadata_expanded;
            }
            ActivityMouseTarget::DreamTimeline => self.details_focused = false,
            ActivityMouseTarget::DreamDetails => self.details_focused = true,
            _ => {}
        }
        ActivityAction::None
    }

    pub(super) fn render_dream(&mut self, area: Rect, buffer: &mut Buffer) {
        self.dream.timeline = Rect::default();
        self.dream.rows = Rect::default();
        self.dream.details = Rect::default();
        self.dream.sources = Rect::default();
        self.dream.metadata = Rect::default();
        self.dream.confirm = Rect::default();
        self.dream.cancel = Rect::default();
        if area.is_empty() {
            return;
        }
        let modal = self.dream_modal();
        let layout = modal.render(area, buffer);
        // Keep graphical selection contrast independent of the modal chrome background.
        Clear.render(layout.body, buffer);
        if let Some((id, details)) = &self.confirmation {
            let id = id.clone();
            let details = details.clone();
            let inner = region(
                layout.body,
                format!("Confirm rollback: {id}"),
                true,
                None,
                buffer,
            );
            self.render_dream_text(inner, buffer, Text::from(details));
            let buttons = modal.hint_areas(area);
            self.dream.confirm = buttons[0];
            self.dream.cancel = buttons[1];
            for (target, button) in [
                (ActivityMouseTarget::DreamConfirm, self.dream.confirm),
                (ActivityMouseTarget::DreamCancel, self.dream.cancel),
            ] {
                if let Some(style) = self.mouse_style(target) {
                    buffer.set_style(button, style);
                }
            }
            return;
        }
        let content = layout.body;
        if content.width < 80 {
            if self.details_focused {
                self.render_dream_details(content, buffer);
            } else {
                self.render_dream_timeline(content, buffer);
            }
        } else {
            let columns =
                Layout::horizontal([Constraint::Percentage(37), Constraint::Percentage(63)])
                    .split(content);
            self.render_dream_timeline(columns[0], buffer);
            self.render_dream_details(columns[1], buffer);
        }
    }

    fn dream_modal(&self) -> Modal {
        let mut modal = Modal::new(self.title.clone());
        if self.confirmation.is_some() {
            modal = modal.close_hint("Esc cancel").hints([
                ("y", "Confirm whole-run rollback"),
                ("n", "Cancel"),
                ("↑↓", "scroll"),
            ]);
        } else {
            let escape = if self.details_focused {
                "timeline"
            } else {
                "close"
            };
            modal = modal.close_hint(format!("Esc {escape}")).hints([
                (
                    "↑↓/jk",
                    if self.details_focused {
                        "scroll"
                    } else {
                        "select run"
                    },
                ),
                ("Enter", "details"),
                ("Esc", escape),
                ("Tab/⇧Tab", "focus"),
                ("/", "search"),
                ("R", "refresh"),
                ("r", "rollback"),
                ("s", "sources"),
                ("m", "metadata"),
                ("q", "close"),
            ]);
        }
        if let Some(notice) = &self.notice {
            modal = modal.notice(
                Line::from(format!("Notice: {notice}")).style(Style::default().fg(palette::YELLOW)),
            );
        }
        modal
    }

    fn render_dream_timeline(&mut self, area: Rect, buffer: &mut Buffer) {
        self.dream.timeline = area;
        let visible = self.visible_entries();
        let inner = region(
            area,
            format!("1 Timeline ({}/{})", visible.len(), self.entries.len()),
            !self.details_focused,
            self.mouse_style(ActivityMouseTarget::DreamTimeline),
            buffer,
        );
        let sections = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(inner);
        let search = self
            .search
            .block_title(visible.len(), self.entries.len())
            .unwrap_or_else(|| Line::from("/ Search runs"));
        Paragraph::new(search)
            .style(Style::default().fg(palette::MUTED))
            .render(sections[0], buffer);
        let rows = sections[1];
        if visible.is_empty() {
            let message = if self.entries.is_empty() {
                "No Dream history in this view.\n\nHistory starts with newly audited runs.\nOld runs are not reconstructed.\nEmpty history does not mean empty memory.\n\n/memory dream shows queue status."
            } else {
                "No matching runs. Clear or change the search."
            };
            Paragraph::new(message)
                .style(Style::default().fg(palette::MUTED))
                .wrap(Wrap { trim: false })
                .render(rows, buffer);
            self.dream.rows = Rect::default();
            return;
        }
        let capacity = usize::from((rows.height / ITEM_HEIGHT).max(1));
        let offset = self
            .dream
            .offset
            .min(self.selected)
            .max(self.selected.saturating_sub(capacity - 1));
        let lines: Vec<_> = visible
            .iter()
            .enumerate()
            .skip(offset)
            .take(capacity)
            .flat_map(|(index, entry)| {
                let presentation = self.dream.presentations.get(&entry.id);
                let style =
                    Style::default()
                        .fg(palette::TEXT)
                        .add_modifier(if index == self.selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        });
                let mut title = vec![Span::raw(format!(
                    "{} ",
                    if index == self.selected { "›" } else { " " }
                ))];
                if let Some((presentation, suffix)) = presentation.and_then(|value| {
                    entry
                        .title
                        .strip_prefix(&value.status)
                        .map(|suffix| (value, suffix))
                }) {
                    title.push(Span::styled(
                        presentation.status.clone(),
                        Style::default().fg(presentation.tone.color()),
                    ));
                    title.push(Span::raw(suffix.to_owned()));
                } else {
                    title.push(Span::raw(entry.title.clone()));
                }
                [
                    Line::default(),
                    Line::from(title).style(style),
                    Line::from(format!("  {}", entry.summary))
                        .style(Style::default().fg(palette::MUTED)),
                    Line::default(),
                ]
            })
            .collect();
        Paragraph::new(lines).render(rows, buffer);
        let selected_top = rows
            .y
            .saturating_add(((self.selected - offset) as u16).saturating_mul(ITEM_HEIGHT));
        // Selection is a persistent path marker, independent of keyboard focus.
        for y in selected_top..selected_top.saturating_add(ITEM_HEIGHT).min(rows.bottom()) {
            for x in rows.x..rows.right() {
                buffer[(x, y)].set_bg(palette::SURFACE);
            }
        }
        self.dream.offset = offset;
        self.dream.rows = Rect {
            height: rows.height.min(capacity as u16 * ITEM_HEIGHT),
            ..rows
        };
        if let Some(index) = self
            .mouse_pressed
            .or(self.mouse_hover)
            .and_then(|target| match target {
                ActivityMouseTarget::DreamRun(index) => Some(index),
                _ => None,
            })
            && let Some(background) = self.mouse_background(ActivityMouseTarget::DreamRun(index))
        {
            fill_dream_row(rows, index.saturating_sub(offset), background, buffer);
        }
    }

    fn render_dream_details(&mut self, area: Rect, buffer: &mut Buffer) {
        self.dream.details = area;
        let inner = region(
            area,
            "2 Details".into(),
            self.details_focused,
            self.mouse_style(ActivityMouseTarget::DreamDetails),
            buffer,
        );
        let sections = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);
        let Some(entry) = self.selected_entry() else {
            Paragraph::new("Select a run to inspect its changes and source excerpts.")
                .style(Style::default().fg(palette::MUTED))
                .wrap(Wrap { trim: false })
                .render(sections[0], buffer);
            return;
        };
        let key = DreamDetailsKey {
            id: entry.id.clone(),
            width: sections[0].width.max(1),
            sources: self.dream.sources_expanded,
            metadata: self.dream.metadata_expanded,
        };
        if self
            .dream
            .cached_details
            .as_ref()
            .is_none_or(|cache| cache.key != key)
        {
            let presentation = self.dream.presentations.get(&entry.id);
            let mut lines = vec![
                Line::default(),
                Line::from(entry.title.clone())
                    .style(Style::default().add_modifier(Modifier::BOLD)),
                Line::from(entry.summary.clone()).style(Style::default().fg(palette::MUTED)),
                Line::default(),
            ];
            if let Some(presentation) = presentation {
                lines.extend(presentation.detail_lines.clone());
                if self.dream.sources_expanded {
                    lines.push(Line::default());
                    lines.push(Line::from("Source excerpts (not full conversations):"));
                    lines.extend(dream_markdown(&presentation.sources, sections[0].width));
                }
                if self.dream.metadata_expanded {
                    lines.push(Line::default());
                    lines.push(Line::from("Metadata / recorded plan:"));
                    lines.extend(
                        presentation
                            .metadata
                            .lines()
                            .map(|line| Line::from(line.to_owned())),
                    );
                }
            } else {
                lines.extend(dream_markdown(&entry.details, sections[0].width));
            }
            lines.push(Line::default());
            lines.push(
                Line::from(if entry.rollback_allowed {
                    "r · Preview whole-run rollback (conflict checked)"
                } else {
                    "Rollback unavailable for this record."
                })
                .style(Style::default().fg(palette::MUTED)),
            );
            self.dream.cached_details = Some(DreamDetailsCache::new(key, lines));
            #[cfg(test)]
            {
                self.dream.detail_builds += 1;
            }
        }
        let cache = self
            .dream
            .cached_details
            .as_ref()
            .expect("details prepared");
        self.details_limit = cache
            .height
            .saturating_sub(usize::from(sections[0].height))
            .min(usize::from(u16::MAX)) as u16;
        self.details_scroll = self.details_scroll.min(self.details_limit);
        cache.render(sections[0], buffer, self.details_scroll);
        self.dream.sources = sections[1];
        self.dream.metadata = sections[2];
        for (area, expanded, label) in [
            (
                sections[1],
                self.dream.sources_expanded,
                "Source excerpts [s]",
            ),
            (
                sections[2],
                self.dream.metadata_expanded,
                "Metadata / recorded plan [m]",
            ),
        ] {
            let target = if label.starts_with("Source") {
                ActivityMouseTarget::DreamSources
            } else {
                ActivityMouseTarget::DreamMetadata
            };
            Paragraph::new(format!("{} {label}", if expanded { "▾" } else { "▸" }))
                .style(
                    self.mouse_style(target)
                        .unwrap_or_else(|| Style::default().fg(palette::MUTED)),
                )
                .render(area, buffer);
        }
    }

    fn render_dream_text(&mut self, area: Rect, buffer: &mut Buffer, text: Text<'static>) {
        if area.is_empty() {
            self.details_limit = 0;
            return;
        }
        let paragraph = Paragraph::new(text)
            .style(Style::default().fg(palette::TEXT))
            .wrap(Wrap { trim: false });
        self.details_limit = paragraph
            .line_count(area.width)
            .saturating_sub(usize::from(area.height))
            .min(usize::from(u16::MAX)) as u16;
        self.details_scroll = self.details_scroll.min(self.details_limit);
        paragraph
            .scroll((self.details_scroll, 0))
            .render(area, buffer);
    }
}

fn dream_markdown(source: &str, width: u16) -> Vec<Line<'static>> {
    render_read_only_markdown(source, width.max(1)).lines
}

fn fill_dream_row(
    area: Rect,
    visible_index: usize,
    background: ratatui::style::Color,
    buffer: &mut Buffer,
) {
    let top = area
        .y
        .saturating_add((visible_index as u16).saturating_mul(ITEM_HEIGHT));
    for y in top..top.saturating_add(ITEM_HEIGHT).min(area.bottom()) {
        for x in area.x..area.right() {
            buffer[(x, y)].set_bg(background);
        }
    }
}

fn region(
    area: Rect,
    title: String,
    focused: bool,
    interaction: Option<Style>,
    buffer: &mut Buffer,
) -> Rect {
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(palette::BORDER))
        .title(
            Line::from(format!(" {}{title} ", if focused { "● " } else { "" })).style(
                interaction.unwrap_or_else(|| {
                    Style::default().fg(if focused { role::FOCUS } else { palette::MUTED })
                }),
            ),
        );
    let inner = block.inner(area);
    block.render(area, buffer);
    inner
}

#[cfg(test)]
mod tests {
    use super::super::tests::{entry, panel, press, render};
    use super::*;
    use crate::ui::theme::{self, Theme};
    use crossterm::event::KeyModifiers;

    fn mouse(
        panel: &mut ActivityPanel,
        area: Rect,
        row: u16,
        kind: MouseEventKind,
    ) -> ActivityAction {
        panel.handle_mouse(MouseEvent {
            kind,
            column: area.x,
            row: area.y + row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn click(panel: &mut ActivityPanel, area: Rect, row: u16) -> ActivityAction {
        assert_eq!(
            mouse(panel, area, row, MouseEventKind::Down(MouseButton::Left)),
            ActivityAction::None
        );
        mouse(panel, area, row, MouseEventKind::Up(MouseButton::Left))
    }

    #[test]
    fn narrow_modal_keeps_all_navigation_and_action_hints() {
        let mut panel = panel(ActivityMode::Dream);
        let screen = render(&mut panel, 40, 24);
        for hint in [
            "↑↓/jk select run",
            "Enter details",
            "Esc close",
            "Tab/⇧Tab focus",
            "/ search",
            "R refresh",
            "r rollback",
            "s sources",
            "m metadata",
            "q close",
        ] {
            assert!(screen.contains(hint), "missing {hint}:\n{screen}");
        }
    }

    #[test]
    fn modal_layout_matches_timeline_and_wrapped_confirmation_hits() {
        let mut panel = panel(ActivityMode::Dream);
        for area in [Rect::new(3, 2, 140, 36), Rect::new(3, 2, 40, 22)] {
            panel.confirmation = None;
            panel.notice = Some("Refresh failed".into());
            let mut buffer = Buffer::empty(area);
            panel.render(area, &mut buffer);
            let layout = panel.dream_modal().layout(area);
            assert_eq!(panel.dream.timeline.x, layout.body.x);
            assert_eq!(panel.dream.timeline.y, layout.body.y);
            assert_eq!(panel.dream.timeline.bottom(), layout.body.bottom());
            assert_eq!(
                panel.dream_mouse_target(Position::new(layout.header.x, layout.header.y)),
                None
            );
            panel.confirmation = Some(("alpha".into(), "Rollback preview".into()));
            panel.render(area, &mut buffer);
            let buttons = panel.dream_modal().hint_areas(area);
            assert_eq!(panel.dream.confirm, buttons[0]);
            assert_eq!(panel.dream.cancel, buttons[1]);
            assert_eq!(
                panel.dream_mouse_target(Position::new(buttons[1].x, buttons[1].y)),
                Some(ActivityMouseTarget::DreamCancel)
            );
            assert_eq!(buffer[(buttons[0].x, buttons[0].y)].symbol(), "y");
        }
    }

    #[test]
    fn mouse_feedback_requires_matching_release_and_confirmation_buttons_activate() {
        let mut panel = panel(ActivityMode::Dream);
        let area = Rect::new(0, 0, 120, 25);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let rows = panel.dream.rows;
        let second = Rect::new(rows.x, rows.y + ITEM_HEIGHT, 1, 1);

        assert_eq!(
            mouse(&mut panel, second, 0, MouseEventKind::Moved),
            ActivityAction::None
        );
        buffer.reset();
        panel.render(area, &mut buffer);
        assert_eq!(
            buffer[(second.x, second.y)].bg,
            panel.interaction_animation.hover_background()
        );
        assert_eq!(
            mouse(
                &mut panel,
                second,
                0,
                MouseEventKind::Down(MouseButton::Left)
            ),
            ActivityAction::None
        );
        assert_eq!(panel.selected, 0, "press alone must not select");
        buffer.reset();
        panel.render(area, &mut buffer);
        assert_eq!(
            buffer[(second.x, second.y)].bg,
            role::INTERACTION_PRESSED_BG
        );
        assert_eq!(
            mouse(&mut panel, rows, 0, MouseEventKind::Up(MouseButton::Left)),
            ActivityAction::None
        );
        assert_eq!(panel.selected, 0, "mismatched release must not select");
        assert_eq!(click(&mut panel, second, 0), ActivityAction::None);
        assert_eq!(panel.selected, 1);

        buffer.reset();
        panel.render(area, &mut buffer);
        let sources = panel.dream.sources;
        assert!(!panel.dream.sources_expanded);
        assert_eq!(
            mouse(
                &mut panel,
                sources,
                0,
                MouseEventKind::Down(MouseButton::Left)
            ),
            ActivityAction::None
        );
        assert!(!panel.dream.sources_expanded, "press alone must not toggle");
        assert_eq!(
            mouse(
                &mut panel,
                sources,
                0,
                MouseEventKind::Up(MouseButton::Left)
            ),
            ActivityAction::None
        );
        assert!(panel.dream.sources_expanded);

        panel.pending_rollback = Some("beta".into());
        assert!(panel.show_rollback_confirmation("beta".into(), "preview".into()));
        buffer.reset();
        panel.render(area, &mut buffer);
        let confirm = panel.dream.confirm;
        assert_eq!(
            mouse(
                &mut panel,
                confirm,
                0,
                MouseEventKind::Down(MouseButton::Left)
            ),
            ActivityAction::None
        );
        assert!(panel.confirmation.is_some());
        assert_eq!(
            mouse(
                &mut panel,
                confirm,
                0,
                MouseEventKind::Up(MouseButton::Left)
            ),
            ActivityAction::ConfirmRollback("beta".into())
        );

        panel.pending_rollback = Some("beta".into());
        assert!(panel.show_rollback_confirmation("beta".into(), "preview".into()));
        buffer.reset();
        panel.render(area, &mut buffer);
        let cancel = panel.dream.cancel;
        assert_eq!(click(&mut panel, cancel, 0), ActivityAction::None);
        assert!(panel.confirmation.is_none());
    }

    #[test]
    fn padded_selection_and_status_survive_focus_changes_in_both_themes() {
        for theme in [Theme::Dark, Theme::Light] {
            let mut panel = panel(ActivityMode::Dream);
            panel.entries[0].title = "Applied · just now".into();
            panel.set_dream_presentations(BTreeMap::from([(
                "alpha".into(),
                DreamPresentation {
                    status: "Applied".into(),
                    tone: DreamStatusTone::Applied,
                    detail_lines: vec![Line::from("Actual change")],
                    metadata: "private-metadata-marker".into(),
                    sources: "private-source-marker".into(),
                },
            )]));
            for key in [
                KeyCode::Home,
                KeyCode::Enter,
                KeyCode::Tab,
                KeyCode::BackTab,
                KeyCode::Esc,
            ] {
                press(&mut panel, key);
                let area = Rect::new(2, 3, 140, 30);
                let mut buffer = Buffer::empty(area);
                panel.render(area, &mut buffer);
                let rows = panel.dream.rows;
                theme::apply(theme, area, &mut buffer);
                let mut expected = Buffer::empty(Rect::new(0, 0, 1, 1));
                expected[(0, 0)]
                    .set_bg(palette::SURFACE)
                    .set_fg(palette::GREEN);
                theme::apply(theme, expected.area, &mut expected);
                for y in rows.y..rows.y + ITEM_HEIGHT {
                    for x in rows.x..rows.right() {
                        assert_eq!(buffer[(x, y)].bg, expected[(0, 0)].bg);
                    }
                }
                assert_eq!(buffer[(rows.x + 2, rows.y + 1)].fg, expected[(0, 0)].fg);
                for top in [rows.y, rows.y + ITEM_HEIGHT] {
                    for y in [top, top + ITEM_HEIGHT - 1] {
                        for x in rows.x..rows.right() {
                            assert_eq!(buffer[(x, y)].symbol(), " ");
                        }
                    }
                }
                assert_ne!(
                    buffer[(rows.x, rows.y + ITEM_HEIGHT)].bg,
                    expected[(0, 0)].bg
                );
                let screen: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
                assert!(!screen.contains("private-metadata-marker"));
                assert!(!screen.contains("private-source-marker"));
            }
            press(&mut panel, KeyCode::Char('m'));
            press(&mut panel, KeyCode::Char('s'));
            let screen = render(&mut panel, 140, 40);
            assert!(screen.contains("private-metadata-marker"));
            assert!(screen.contains("private-source-marker"));
        }
    }

    fn markdown_panel() -> ActivityPanel {
        let mut panel = panel(ActivityMode::Dream);
        panel.set_dream_presentations(BTreeMap::from([(
            "alpha".into(),
            DreamPresentation {
                status: "Applied".into(),
                tone: DreamStatusTone::Applied,
                detail_lines: vec![
                    Line::styled("**Before**", Style::default().fg(palette::RED)),
                    Line::styled("**After**", Style::default().fg(palette::GREEN)),
                ],
                metadata: r##"{"raw": "**literal**", "heading": "# literal"}"##.into(),
                sources: "# Source heading\n\nA **strong** claim with `inline_code`.\n\n- first item\n- second item\n\n```rust\nlet answer = 42;\n```".into(),
            },
        )]));
        press(&mut panel, KeyCode::Enter);
        press(&mut panel, KeyCode::Char('s'));
        panel
    }

    fn word_cell<'a>(buffer: &'a Buffer, word: &str) -> &'a ratatui::buffer::Cell {
        for row in buffer.content.chunks(usize::from(buffer.area.width)) {
            let text: String = row.iter().map(|cell| cell.symbol()).collect();
            if let Some(index) = text.find(word) {
                return &row[text[..index].chars().count()];
            }
        }
        panic!("missing rendered word: {word}");
    }

    #[test]
    fn cached_details_reuse_layout_across_scrolling_and_unchanged_refreshes() {
        let mut panel = markdown_panel();
        let source = "## Heading\n\nA **bold** item with 中文 and `code`.\n\n- one\n- two\n\n```rust\nlet answer = 42;\n```\n\n".repeat(500);
        panel.dream.presentations.get_mut("alpha").unwrap().sources = source;
        render(&mut panel, 120, 24);
        assert_eq!(panel.dream.detail_builds, 1);
        for _ in 0..25 {
            press(&mut panel, KeyCode::End);
            render(&mut panel, 120, 24);
            press(&mut panel, KeyCode::Home);
            render(&mut panel, 120, 24);
        }
        panel.replace_entries(panel.entries.clone());
        panel.set_dream_presentations(panel.dream.presentations.clone());
        render(&mut panel, 120, 30);
        assert_eq!(
            panel.dream.detail_builds, 1,
            "scrolling, height and unchanged refresh must not rebuild"
        );
        render(&mut panel, 100, 30);
        assert_eq!(panel.dream.detail_builds, 2, "width must reflow");
        let mut presentations = panel.dream.presentations.clone();
        presentations
            .get_mut("alpha")
            .unwrap()
            .sources
            .push_str("\nChanged source");
        panel.set_dream_presentations(presentations);
        render(&mut panel, 100, 30);
        assert_eq!(
            panel.dream.detail_builds, 3,
            "changed records invalidate cache"
        );
        press(&mut panel, KeyCode::Char('s'));
        render(&mut panel, 100, 30);
        assert_eq!(panel.dream.detail_builds, 4);
    }

    #[test]
    #[ignore = "manual timing probe; correctness uses deterministic cache-build assertions"]
    fn dream_details_render_timing() {
        let mut panel = markdown_panel();
        panel.dream.presentations.get_mut("alpha").unwrap().sources =
            "## Heading\n\nA **bold** item with 中文 and `code`.\n\n- one\n- two\n\n```rust\nlet answer = 42;\n```\n\n".repeat(500);
        let area = Rect::new(0, 0, 120, 30);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let start = std::time::Instant::now();
        for _ in 0..10 {
            panel.invalidate_dream_details();
            buffer.reset();
            panel.render(area, &mut buffer);
        }
        let rebuild = start.elapsed() / 10;
        let start = std::time::Instant::now();
        for index in 0..100 {
            press(
                &mut panel,
                if index % 2 == 0 {
                    KeyCode::End
                } else {
                    KeyCode::Home
                },
            );
            buffer.reset();
            panel.render(area, &mut buffer);
        }
        eprintln!(
            "Dream details, 500 Markdown sections, 120x30: rebuild/frame={rebuild:?}, cached scroll/frame={:?}",
            start.elapsed() / 100
        );
    }

    #[test]
    fn cached_viewport_matches_full_paragraph_wrapping_and_styles() {
        let mut lines = dream_markdown(
            "# Heading\n\nText **bold** 中文中文 and `code`.\n\n> quote\n\n- first\n- second\n\n```rust\nlet x = 42;\n```",
            30,
        );
        lines.push(Line::styled(
            "长文本 e\u{301} 👩‍💻 and words repeated repeatedly until they wrap around",
            Style::default().fg(palette::RED),
        ));
        for width in [1, 8, 30, 60] {
            let key = DreamDetailsKey {
                id: "test".into(),
                width,
                sources: true,
                metadata: false,
            };
            let cache = DreamDetailsCache::new(key, lines.clone());
            let paragraph = Paragraph::new(lines.clone())
                .style(Style::default().fg(palette::TEXT))
                .wrap(Wrap { trim: false });
            assert_eq!(cache.height, paragraph.line_count(width));
            for scroll in [0, 1, 5, 10] {
                let area = Rect::new(0, 0, width, 8);
                let mut expected = Buffer::empty(area);
                paragraph
                    .clone()
                    .scroll((scroll, 0))
                    .render(area, &mut expected);
                let mut actual = Buffer::empty(area);
                cache.render(area, &mut actual, scroll);
                // Paragraph paints base style into empty rows too.
                for cell in &mut actual.content {
                    if cell.fg == Color::Reset {
                        cell.set_fg(palette::TEXT);
                    }
                }
                assert_eq!(actual, expected, "width={width}, scroll={scroll}");
            }
        }
    }

    #[test]
    fn source_markdown_styles_prose_without_changing_typed_diff_or_raw_metadata() {
        let mut panel = markdown_panel();
        press(&mut panel, KeyCode::Char('m'));
        let area = Rect::new(0, 0, 140, 50);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        for word in ["Source heading", "strong"] {
            assert!(word_cell(&buffer, word).modifier.contains(Modifier::BOLD));
        }
        assert_ne!(word_cell(&buffer, "inline_code").fg, palette::TEXT);
        assert_eq!(word_cell(&buffer, "**Before**").fg, palette::RED);
        assert_eq!(word_cell(&buffer, "**After**").fg, palette::GREEN);
        let screen = render(&mut panel, 140, 50);
        for literal in [
            "# Source heading",
            "**strong**",
            "`inline_code`",
            "- first item",
            "```",
            "⧉ copy",
        ] {
            assert!(!screen.contains(literal), "unexpected literal: {literal}");
        }
        for content in [
            "inline_code",
            "first item",
            "second item",
            "let answer = 42;",
            r##"{"raw": "**literal**", "heading": "# literal"}"##,
        ] {
            assert!(screen.contains(content), "missing content: {content}");
        }
    }

    #[test]
    fn fallback_prose_is_markdown_but_rollback_confirmation_stays_literal() {
        let mut panel = panel(ActivityMode::Dream);
        panel.entries[0].details = "# Fallback\n\n**important** and `code`\n\n- item".into();
        press(&mut panel, KeyCode::Enter);
        let screen = render(&mut panel, 65, 30);
        assert!(screen.contains("Fallback"));
        assert!(screen.contains("important and code"));
        assert!(!screen.contains("# Fallback"));
        assert!(!screen.contains("**important**"));
        panel.confirmation = Some((
            "alpha".into(),
            "# Confirm\n**literal** `code`\n- item".into(),
        ));
        let screen = render(&mut panel, 65, 30);
        assert!(screen.contains("# Confirm"));
        assert!(screen.contains("**literal** `code`"));
        assert!(screen.contains("- item"));
    }

    #[test]
    fn source_markdown_scrolls_and_reflows_at_narrow_widths() {
        let mut panel = markdown_panel();
        let source = &mut panel.dream.presentations.get_mut("alpha").unwrap().sources;
        for index in 0..25 {
            source.push_str(&format!(
                "\n\n- **Row {index}** has enough prose to wrap across a narrow viewport."
            ));
        }
        source.push_str("\n\n**ENDMARKER**");
        for width in [45, 24, 79, 120] {
            press(&mut panel, KeyCode::Home);
            render(&mut panel, width, 30);
            assert_eq!(panel.details_scroll, 0);
            assert!(panel.details_limit > 0);
            press(&mut panel, KeyCode::End);
            let screen = render(&mut panel, width, 30);
            assert_eq!(panel.details_scroll, panel.details_limit);
            assert!(screen.contains("ENDMARKER"));
            assert!(!screen.contains("**ENDMARKER**"));
        }
        for width in 0..8 {
            render(&mut panel, width, 30);
        }
        press(&mut panel, KeyCode::Char('s'));
        render(&mut panel, 45, 30);
        assert_eq!(panel.details_scroll, 0);
        assert_eq!(panel.details_limit, 0);
    }

    #[test]
    fn mouse_padding_scroll_offsets_and_narrow_hierarchy_are_consistent() {
        let mut panel = panel(ActivityMode::Dream);
        panel.entries = (0..30)
            .map(|index| entry(&format!("event-{index}")))
            .collect();
        press(&mut panel, KeyCode::End);
        render(&mut panel, 120, 24);
        let offset = panel.dream.offset;
        assert!(offset > 0);
        let rows = panel.dream.rows;
        for row in 0..ITEM_HEIGHT * 2 {
            click(&mut panel, rows, row);
            assert_eq!(panel.selected, offset + usize::from(row / ITEM_HEIGHT));
            assert!(!panel.details_focused);
        }
        let details = panel.dream.details;
        click(&mut panel, details, 0);
        assert!(panel.details_focused);
        render(&mut panel, 45, 20);
        assert!(panel.dream.rows.is_empty());
        assert!(!panel.dream.details.is_empty());
        assert_eq!(press(&mut panel, KeyCode::Esc), ActivityAction::None);
        render(&mut panel, 45, 20);
        assert!(panel.dream.details.is_empty());
        assert!(!panel.dream.rows.is_empty());
        for width in 0..8 {
            for height in 0..8 {
                render(&mut panel, width, height);
            }
        }
        render(&mut panel, 0, 0);
        assert!(panel.dream.rows.is_empty());
        assert!(panel.dream.details.is_empty());
    }

    #[test]
    fn filtered_details_escape_ascends_before_clearing_search_and_closing() {
        let mut panel = panel(ActivityMode::Dream);
        press(&mut panel, KeyCode::Char('/'));
        press(&mut panel, KeyCode::Char('a'));
        press(&mut panel, KeyCode::Enter);
        press(&mut panel, KeyCode::Enter);
        assert!(panel.details_focused);
        assert_eq!(press(&mut panel, KeyCode::Esc), ActivityAction::None);
        assert!(!panel.details_focused);
        assert!(panel.search.is_filtering());
        assert_eq!(press(&mut panel, KeyCode::Esc), ActivityAction::None);
        assert!(!panel.search.is_filtering());
        assert_eq!(press(&mut panel, KeyCode::Esc), ActivityAction::Close);
        panel.replace_entries(Vec::new());
        let screen = render(&mut panel, 160, 40);
        assert!(screen.contains("Empty history does not mean"));
        assert!(screen.contains("empty memory"));
        press(&mut panel, KeyCode::Enter);
        assert!(!panel.details_focused);
    }
}
