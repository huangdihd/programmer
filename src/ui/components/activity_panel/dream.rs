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

const ITEM_HEIGHT: u16 = 2;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DreamStatusTone {
    Applied,
    Failed,
    #[default]
    Neutral,
    Running,
    Preview,
    Warning,
}

impl DreamStatusTone {
    fn color(self) -> Color {
        match self {
            Self::Applied => palette::GREEN,
            Self::Failed => palette::RED,
            Self::Neutral => palette::MUTED,
            Self::Running => palette::BLUE,
            Self::Preview => palette::PURPLE,
            Self::Warning => palette::YELLOW,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DreamPresentation {
    pub status: String,
    pub tone: DreamStatusTone,
    pub detail_lines: Vec<Line<'static>>,
    pub metadata: String,
    pub sources: String,
    pub searchable_text: String,
    pub raw_error: Option<String>,
    pub session_count: usize,
    pub relative_time: String,
    pub undo_unavailable: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct DreamState {
    presentations: BTreeMap<String, DreamPresentation>,
    pub(super) metadata_expanded: bool,
    pub(super) sources_expanded: bool,
    pub(super) error_expanded: bool,
    pub(super) diff_expanded: bool,
    rollback_diff: String,
    jump_to: Option<char>,
    error: Rect,
    diff: Rect,
    hints: Vec<(Rect, KeyCode)>,
    narrow: bool,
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
    error: bool,
}

#[derive(Debug)]
struct DreamDetailsCache {
    key: DreamDetailsKey,
    // Each logical line keeps Ratatui's word wrapping, style and alignment.
    // Prefix offsets let scrolling skip off-screen lines without reflowing them.
    paragraphs: Vec<(usize, u16, Paragraph<'static>)>,
    height: usize,
    toggles: Vec<(char, usize)>,
}

impl DreamDetailsCache {
    fn new(key: DreamDetailsKey, lines: Vec<Line<'static>>) -> Self {
        let mut height = 0;
        let paragraphs = lines
            .into_iter()
            .map(|line| {
                let paragraph = Paragraph::new(hanging_indent(line, key.width))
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
            toggles: Vec::new(),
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
    pub fn set_dream_rollback_diff(&mut self, details: String) {
        self.dream.rollback_diff = details;
        self.dream.diff_expanded = false;
    }

    pub(super) fn dream_search_text(&self, id: &str) -> Option<&str> {
        self.dream
            .presentations
            .get(id)
            .map(|presentation| presentation.searchable_text.as_str())
    }

    pub(super) fn dream_undo_unavailable(&self) -> String {
        self.selected_entry()
            .and_then(|entry| self.dream.presentations.get(&entry.id))
            .and_then(|presentation| presentation.undo_unavailable.clone())
            .unwrap_or_else(|| "Nothing to undo: this run changed no memories.".into())
    }

    pub(super) fn reset_dream_error(&mut self) {
        self.dream.error_expanded = false;
        self.dream.diff_expanded = false;
        self.dream.jump_to = None;
    }

    pub(super) fn toggle_dream_section(&mut self, key: KeyCode) {
        let KeyCode::Char(section) = key else {
            return;
        };
        if section == 'e'
            && self
                .selected_entry()
                .and_then(|entry| self.dream.presentations.get(&entry.id))
                .and_then(|presentation| presentation.raw_error.as_ref())
                .is_none()
        {
            return;
        }
        if section != 'd' && self.selected_entry().is_none() {
            return;
        }
        let expanded = match section {
            'e' => &mut self.dream.error_expanded,
            's' => &mut self.dream.sources_expanded,
            'm' => &mut self.dream.metadata_expanded,
            'd' if self.confirmation.is_some() => &mut self.dream.diff_expanded,
            _ => return,
        };
        *expanded = !*expanded;
        self.dream.jump_to = (*expanded).then_some(section);
        self.details_focused = true;
    }

    pub fn set_dream_presentations(&mut self, presentations: BTreeMap<String, DreamPresentation>) {
        if self.dream.presentations == presentations {
            return;
        }
        let selected_id = self.selected_entry().map(|entry| entry.id.clone());
        self.invalidate_dream_details();
        self.dream.presentations = presentations;
        *self.dream_search_cache.get_mut() = None;
        let selected = selected_id.and_then(|id| {
            self.visible_entries()
                .iter()
                .position(|entry| entry.id == id)
        });
        self.selected = selected.unwrap_or(0);
        if selected.is_none() {
            self.reset_details();
            self.reset_dream_error();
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
                            | ActivityMouseTarget::DreamRawError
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
                                | ActivityMouseTarget::DreamRawError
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
        if self.dream.diff.contains(position) {
            return Some(ActivityMouseTarget::DreamDiff);
        }
        if self.dream.confirm.contains(position) && self.confirmation.is_some() {
            return Some(ActivityMouseTarget::DreamConfirm);
        }
        if self.dream.cancel.contains(position) && self.confirmation.is_some() {
            return Some(ActivityMouseTarget::DreamCancel);
        }
        for (index, (area, _)) in self.dream.hints.iter().enumerate() {
            if area.contains(position) {
                return Some(ActivityMouseTarget::DreamHint(index));
            }
        }
        if self.dream.error.contains(position) {
            return Some(ActivityMouseTarget::DreamRawError);
        }
        if self.confirmation.is_some() {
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
        if let ActivityMouseTarget::DreamHint(index) = target {
            if self.search.is_active() && index == 0 {
                return ActivityAction::None;
            }
            if let Some((_, code)) = self.dream.hints.get(index) {
                return self.handle_key(KeyEvent::new(*code, modifiers));
            }
            return ActivityAction::None;
        }
        if target == ActivityMouseTarget::DreamDiff {
            self.toggle_dream_section(KeyCode::Char('d'));
            return ActivityAction::None;
        }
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
                    self.reset_dream_error();
                }
            }
            ActivityMouseTarget::DreamSources => {
                self.toggle_dream_section(KeyCode::Char('s'));
            }
            ActivityMouseTarget::DreamMetadata => {
                self.toggle_dream_section(KeyCode::Char('m'));
            }
            ActivityMouseTarget::DreamRawError => self.toggle_dream_section(KeyCode::Char('e')),
            ActivityMouseTarget::DreamTimeline => self.details_focused = false,
            ActivityMouseTarget::DreamDetails => self.details_focused = true,
            _ => {}
        }
        ActivityAction::None
    }

    pub(super) fn render_dream(&mut self, area: Rect, buffer: &mut Buffer) {
        self.dream.narrow = Modal::frame(area).width.saturating_sub(4) < 80;
        self.dream.hints.clear();
        self.dream.error = Rect::default();
        self.dream.diff = Rect::default();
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
        self.dream.hints = modal
            .hint_areas(area)
            .into_iter()
            .zip(self.dream_hints().into_iter().map(|(_, _, key)| key))
            .collect();
        for (index, (area, _)) in self.dream.hints.iter().enumerate() {
            if let Some(style) = self.mouse_style(ActivityMouseTarget::DreamHint(index)) {
                buffer.set_style(*area, style);
            }
        }
        // Keep graphical selection contrast independent of the modal chrome background.
        Clear.render(layout.body, buffer);
        if let Some((_, details)) = &self.confirmation {
            let details = details.clone();
            let inner = region(layout.body, "Details".into(), true, None, buffer);
            let mut lines = vec![
                Line::styled(
                    "Undo this run?",
                    Style::default()
                        .fg(palette::YELLOW)
                        .add_modifier(Modifier::BOLD),
                ),
                Line::default(),
            ];
            lines.extend(details.lines().map(|line| Line::from(line.to_owned())));
            lines.push(Line::default());
            let toggle = lines.len();
            lines.push(disclosure(
                'd',
                "Before / after for each memory",
                self.dream.diff_expanded,
            ));
            if self.dream.diff_expanded {
                lines.extend(self.dream.rollback_diff.lines().map(|line| {
                    Line::styled(line.to_owned(), Style::default().fg(palette::MUTED))
                }));
            }
            let mut cache = DreamDetailsCache::new(
                DreamDetailsKey {
                    id: "confirmation".into(),
                    width: inner.width.max(1),
                    sources: false,
                    metadata: false,
                    error: false,
                },
                lines,
            );
            cache.toggles.push(('d', cache.paragraphs[toggle].0));
            self.render_dream_cache(inner, buffer, &cache);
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
                    .spacing(2)
                    .split(content);
            self.render_dream_timeline(columns[0], buffer);
            self.render_dream_details(columns[1], buffer);
        }
    }

    fn dream_hints(&self) -> Vec<(&'static str, &'static str, KeyCode)> {
        if self.confirmation.is_some() {
            return vec![
                ("y", "Undo run", KeyCode::Char('y')),
                ("n", "Keep", KeyCode::Char('n')),
                ("d", "before/after", KeyCode::Char('d')),
                ("↑↓", "scroll", KeyCode::Down),
            ];
        }
        if self.search.is_active() {
            return vec![
                ("type", "filter", KeyCode::Char('/')),
                ("Enter", "keep filter", KeyCode::Enter),
                ("Esc", "clear", KeyCode::Esc),
            ];
        }
        let mut hints = if self.details_focused {
            let mut hints = vec![("↑↓", "scroll", KeyCode::Down)];
            if self
                .selected_entry()
                .and_then(|entry| self.dream.presentations.get(&entry.id))
                .is_some_and(|presentation| presentation.raw_error.is_some())
            {
                hints.push(("e", "raw error", KeyCode::Char('e')));
            }
            hints.extend([
                ("s", "sessions", KeyCode::Char('s')),
                ("m", "plan", KeyCode::Char('m')),
            ]);
            hints
        } else {
            vec![
                ("↑↓", "select", KeyCode::Down),
                (
                    if self.dream.narrow {
                        "Enter"
                    } else {
                        "Enter/Tab"
                    },
                    if self.dream.narrow { "open" } else { "details" },
                    KeyCode::Enter,
                ),
                ("/", "search", KeyCode::Char('/')),
            ]
        };
        if self
            .selected_entry()
            .is_some_and(|entry| entry.rollback_allowed)
        {
            hints.push(("r", "undo run", KeyCode::Char('r')));
        }
        hints.push((
            "Esc",
            if self.details_focused {
                "back"
            } else if self.search.is_filtering() {
                "clear search"
            } else {
                "close"
            },
            KeyCode::Esc,
        ));
        hints
    }

    fn dream_modal(&self) -> Modal {
        let escape = if self.confirmation.is_some() {
            "cancel"
        } else if self.details_focused {
            "back"
        } else if self.search.is_filtering() || self.search.is_active() {
            "clear search"
        } else {
            "close"
        };
        let mut modal = Modal::new(self.title.clone())
            .subtitle(self.dream_subtitle.clone())
            .close_hint(format!("Esc {escape}"))
            .hints(
                self.dream_hints()
                    .into_iter()
                    .map(|(key, action, _)| (key, action)),
            );
        if let Some(notice) = self.active_dream_notice() {
            modal = modal
                .notice(Line::from(notice.to_owned()).style(Style::default().fg(palette::YELLOW)));
        }
        modal
    }

    fn render_dream_timeline(&mut self, area: Rect, buffer: &mut Buffer) {
        self.dream.timeline = area;
        let visible = self.visible_entries();
        let inner = region(
            area,
            "Runs".into(),
            !self.details_focused,
            self.mouse_style(ActivityMouseTarget::DreamTimeline),
            buffer,
        );
        let sections = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(inner);
        let query = self.search.query();
        let search = if self.search.is_active() {
            format!("/ {query}█ {} of {}", visible.len(), self.entries.len())
        } else if self.search.is_filtering() {
            format!(
                "/ {query} · {} of {} · Esc clears",
                visible.len(),
                self.entries.len()
            )
        } else {
            "/ Search status, reason or memory".into()
        };
        Paragraph::new(search)
            .style(Style::default().fg(palette::MUTED))
            .render(sections[0], buffer);
        let rows = sections[1];
        if visible.is_empty() {
            let message = if self.dream_loading {
                "Loading Dream history…"
            } else if self.entries.is_empty() {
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
        for (index, entry) in visible.iter().enumerate().skip(offset).take(capacity) {
            let top = rows
                .y
                .saturating_add(((index - offset) as u16).saturating_mul(ITEM_HEIGHT));
            let presentation = self.dream.presentations.get(&entry.id);
            let status = presentation.map_or(entry.title.as_str(), |value| value.status.as_str());
            let time = presentation.map_or("", |value| value.relative_time.as_str());
            let tone = presentation.map_or(DreamStatusTone::Neutral, |value| value.tone);
            let time_width = unicode_width::UnicodeWidthStr::width(time)
                .min(usize::from(rows.width.saturating_sub(3))) as u16;
            let title_width = rows
                .width
                .saturating_sub(time_width + u16::from(time_width > 0));
            let mut title = vec![Span::styled(
                if index == self.selected { "▌ " } else { "  " },
                Style::default().fg(palette::BLUE),
            )];
            title.extend(status_spans(
                &ellipsize(status, title_width.saturating_sub(2)),
                tone,
            ));
            let title = Line::from(title);
            Paragraph::new(title).render(
                Rect::new(rows.x, top, title_width, u16::from(top < rows.bottom())),
                buffer,
            );
            Paragraph::new(time)
                .style(Style::default().fg(palette::FAINT))
                .render(
                    Rect::new(
                        rows.right().saturating_sub(time_width),
                        top,
                        time_width,
                        u16::from(top < rows.bottom()),
                    ),
                    buffer,
                );
            if top + 1 < rows.bottom() {
                Paragraph::new(format!(
                    "  {}",
                    ellipsize(&entry.summary, rows.width.saturating_sub(2))
                ))
                .style(Style::default().fg(palette::MUTED))
                .render(Rect::new(rows.x, top + 1, rows.width, 1), buffer);
            }
        }
        let selected_top = rows
            .y
            .saturating_add(((self.selected - offset) as u16).saturating_mul(ITEM_HEIGHT));
        // Selection is a persistent path marker, independent of keyboard focus.
        for y in selected_top..selected_top.saturating_add(ITEM_HEIGHT).min(rows.bottom()) {
            for x in rows.x..rows.right() {
                buffer[(x, y)].set_bg(palette::SURFACE_HOVER);
            }
            if rows.width > 0 {
                buffer[(rows.x, y)].set_symbol("▌").set_fg(palette::BLUE);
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
            "Details".into(),
            self.details_focused,
            self.mouse_style(ActivityMouseTarget::DreamDetails),
            buffer,
        );
        let Some(entry) = self.selected_entry() else {
            Paragraph::new("Nothing selected.")
                .style(Style::default().fg(palette::MUTED))
                .render(inner, buffer);
            self.details_limit = 0;
            return;
        };
        let key = DreamDetailsKey {
            id: entry.id.clone(),
            width: inner.width.max(1),
            sources: self.dream.sources_expanded,
            metadata: self.dream.metadata_expanded,
            error: self.dream.error_expanded,
        };
        if self
            .dream
            .cached_details
            .as_ref()
            .is_none_or(|cache| cache.key != key)
        {
            let presentation = self.dream.presentations.get(&entry.id);
            let mut lines = vec![Line::default()];
            if let Some(presentation) = presentation {
                let mut header = status_spans(&presentation.status, presentation.tone);
                header[0].style = header[0].style.add_modifier(Modifier::BOLD);
                header.push(Span::styled(
                    format!(
                        " · {} · {} sessions",
                        presentation.relative_time, presentation.session_count
                    ),
                    Style::default().fg(palette::MUTED),
                ));
                lines.push(Line::from(header));
            } else {
                lines.push(Line::from(entry.title.clone()));
            }
            lines.push(Line::default());
            let mut toggles = Vec::new();
            if let Some(presentation) = presentation {
                lines.extend(presentation.detail_lines.clone());
                if let Some(error) = &presentation.raw_error {
                    lines.push(Line::default());
                    toggles.push(('e', lines.len()));
                    lines.push(disclosure('e', "Raw error", self.dream.error_expanded));
                    if self.dream.error_expanded {
                        lines.extend(error.lines().map(|line| {
                            Line::styled(line.to_owned(), Style::default().fg(palette::RED_MUTED))
                        }));
                    }
                }
            } else {
                lines.extend(dream_markdown(&entry.details, inner.width));
            }
            lines.push(Line::default());
            toggles.push(('s', lines.len()));
            lines.push(disclosure(
                's',
                &format!(
                    "Sessions in this run ({})",
                    presentation.map_or(0, |value| value.session_count)
                ),
                self.dream.sources_expanded,
            ));
            if self.dream.sources_expanded
                && let Some(presentation) = presentation
            {
                lines.extend(dream_markdown(&presentation.sources, inner.width));
            }
            lines.push(Line::default());
            toggles.push(('m', lines.len()));
            lines.push(disclosure(
                'm',
                "Plan and ids",
                self.dream.metadata_expanded,
            ));
            if self.dream.metadata_expanded
                && let Some(presentation) = presentation
            {
                lines.extend(presentation.metadata.lines().map(|line| {
                    Line::styled(line.to_owned(), Style::default().fg(palette::MUTED))
                }));
            }
            let mut cache = DreamDetailsCache::new(key, lines);
            cache.toggles = toggles
                .into_iter()
                .map(|(section, index)| (section, cache.paragraphs[index].0))
                .collect();
            self.dream.cached_details = Some(cache);
            #[cfg(test)]
            {
                self.dream.detail_builds += 1;
            }
        }
        // Temporarily take ownership to keep cached paragraphs reusable while updating hit regions.
        let cache = self.dream.cached_details.take().expect("details prepared");
        self.render_dream_cache(inner, buffer, &cache);
        self.dream.cached_details = Some(cache);
    }

    fn render_dream_cache(&mut self, area: Rect, buffer: &mut Buffer, cache: &DreamDetailsCache) {
        self.details_limit = cache
            .height
            .saturating_sub(usize::from(area.height))
            .min(usize::from(u16::MAX)) as u16;
        if let Some(section) = self.dream.jump_to.take()
            && let Some((_, top)) = cache.toggles.iter().find(|(key, _)| *key == section)
        {
            self.details_scroll = (*top).min(usize::from(u16::MAX)) as u16;
        }
        self.details_scroll = self.details_scroll.min(self.details_limit);
        cache.render(area, buffer, self.details_scroll);
        for (section, top) in &cache.toggles {
            let scroll = usize::from(self.details_scroll);
            if *top < scroll || *top >= scroll + usize::from(area.height) {
                continue;
            }
            let hit = Rect::new(area.x, area.y + (*top - scroll) as u16, area.width, 1);
            let target = match section {
                'e' => {
                    self.dream.error = hit;
                    ActivityMouseTarget::DreamRawError
                }
                's' => {
                    self.dream.sources = hit;
                    ActivityMouseTarget::DreamSources
                }
                'm' => {
                    self.dream.metadata = hit;
                    ActivityMouseTarget::DreamMetadata
                }
                'd' => {
                    self.dream.diff = hit;
                    ActivityMouseTarget::DreamDiff
                }
                _ => continue,
            };
            if let Some(style) = self.mouse_style(target) {
                buffer.set_style(hit, style);
            }
        }
    }
}

fn status_spans(status: &str, tone: DreamStatusTone) -> Vec<Span<'static>> {
    let (label, count) = status
        .split_once(" ×")
        .map_or((status, None), |(label, count)| (label, Some(count)));
    let mut spans = vec![Span::styled(
        label.to_owned(),
        Style::default().fg(tone.color()),
    )];
    if let Some(count) = count {
        spans.push(Span::styled(
            format!(" ×{count}"),
            Style::default().fg(palette::FAINT),
        ));
    }
    spans
}

/// Wrap a multi-span row so continuation lines start under its text column,
/// keeping aligned columns (`New  fact  <title> · global`) readable when the
/// title wraps. The leading spans (two for three-plus spans, otherwise one) form
/// the fixed columns; everything after them wraps with its own styles.
fn hanging_indent(line: Line<'static>, width: u16) -> Text<'static> {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    let total: usize = line.spans.iter().map(|span| span.content.width()).sum();
    if line.spans.len() < 2 || total <= usize::from(width) {
        return Text::from(line);
    }
    let columns = if line.spans.len() >= 3 { 2 } else { 1 };
    let (prefix, rest) = line.spans.split_at(columns);
    let indent: usize = prefix.iter().map(|span| span.content.width()).sum();
    let available = usize::from(width).saturating_sub(indent);
    if available < 12 {
        return Text::from(line);
    }
    let mut rows: Vec<Vec<Span<'static>>> = vec![prefix.to_vec()];
    let mut used = 0;
    for (index, span) in rest.iter().enumerate() {
        // Keep short trailing tags such as ` · global` in one piece.
        let span_width = span.content.width();
        if index > 0 && used + span_width > available && span_width <= available {
            rows.push(vec![Span::raw(" ".repeat(indent))]);
            used = 0;
        }
        let mut chunk = String::new();
        for character in span.content.chars() {
            let character_width = character.width().unwrap_or(0);
            if used + character_width > available {
                if !chunk.is_empty() {
                    let row = rows.last_mut().expect("one row");
                    row.push(Span::styled(std::mem::take(&mut chunk), span.style));
                }
                rows.push(vec![Span::raw(" ".repeat(indent))]);
                used = 0;
            }
            chunk.push(character);
            used += character_width;
        }
        if !chunk.is_empty() {
            let row = rows.last_mut().expect("one row");
            row.push(Span::styled(chunk, span.style));
        }
    }
    Text::from(
        rows.into_iter()
            .map(|row| Line::from(row).style(line.style))
            .collect::<Vec<_>>(),
    )
}

fn disclosure(key: char, label: &str, expanded: bool) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key} "), Style::default().fg(palette::BLUE)),
        Span::styled(
            format!("{} {label}", if expanded { "▾" } else { "▸" }),
            Style::default().fg(palette::MUTED),
        ),
    ])
}

fn ellipsize(text: &str, width: u16) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if text.width() <= usize::from(width) {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut used = 0;
    for character in text.chars() {
        let character_width = character.width().unwrap_or(0);
        if used + character_width >= usize::from(width) {
            break;
        }
        result.push(character);
        used += character_width;
    }
    result.push('…');
    result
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
            Line::from(format!(" {title} ")).style(interaction.unwrap_or_else(|| {
                Style::default().fg(if focused {
                    palette::BLUE
                } else {
                    palette::MUTED
                })
            })),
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
    fn inline_disclosures_jump_on_expand_and_reset_only_raw_error() {
        let mut panel = panel(ActivityMode::Dream);
        panel.set_dream_presentations(BTreeMap::from([(
            "alpha".into(),
            DreamPresentation {
                status: "Failed ×2".into(),
                tone: DreamStatusTone::Failed,
                detail_lines: (0..30)
                    .map(|index| Line::from(format!("Attempt {index}")))
                    .collect(),
                raw_error: Some("raw diagnostic\n".repeat(30)),
                sources: "source excerpt\n\n".repeat(30),
                metadata: "plan ids".into(),
                session_count: 2,
                relative_time: "1h ago".into(),
                ..Default::default()
            },
        )]));
        press(&mut panel, KeyCode::Enter);
        render(&mut panel, 65, 24);
        assert!(panel.dream.error.is_empty());
        press(&mut panel, KeyCode::Char('e'));
        let screen = render(&mut panel, 65, 24);
        assert!(panel.details_scroll > 0);
        assert!(!panel.dream.error.is_empty());
        assert!(screen.contains("e ▾ Raw error"));
        let scroll = panel.details_scroll;
        press(&mut panel, KeyCode::Char('e'));
        assert_eq!(panel.details_scroll, scroll, "collapse must not jump");
        assert!(panel.dream.jump_to.is_none());
        press(&mut panel, KeyCode::Char('s'));
        render(&mut panel, 65, 24);
        assert!(!panel.dream.sources.is_empty());
        press(&mut panel, KeyCode::Char('m'));
        press(&mut panel, KeyCode::Char('e'));
        press(&mut panel, KeyCode::Esc);
        assert!(!panel.dream.error_expanded);
        assert!(panel.dream.sources_expanded);
        assert!(panel.dream.metadata_expanded);
        assert!(panel.dream.jump_to.is_none());
        press(&mut panel, KeyCode::Char('e'));
        assert!(panel.dream.error_expanded);
        render(&mut panel, 140, 30);
        let rows = panel.dream.rows;
        click(&mut panel, rows, ITEM_HEIGHT);
        assert_eq!(panel.selected, 1);
        assert!(!panel.dream.error_expanded);
        assert!(panel.dream.sources_expanded);
        assert!(panel.dream.metadata_expanded);
    }

    #[test]
    fn contextual_footer_clicks_and_confirmation_diff_are_actionable() {
        let mut panel = panel(ActivityMode::Dream);
        render(&mut panel, 45, 24);
        let enter = panel
            .dream
            .hints
            .iter()
            .find(|(_, key)| *key == KeyCode::Enter)
            .unwrap()
            .0;
        click(&mut panel, enter, 0);
        assert!(panel.details_focused);
        let screen = render(&mut panel, 65, 24);
        assert!(screen.contains("s sessions"));
        assert!(!screen.contains("Enter open"));
        panel.pending_rollback = Some("alpha".into());
        assert!(
            panel.show_rollback_confirmation(
                "alpha".into(),
                "Remove the newly created memory.".into()
            )
        );
        panel.set_dream_rollback_diff("raw-before-after-marker".into());
        let screen = render(&mut panel, 65, 24);
        assert!(screen.contains("Undo this run?"));
        assert!(!screen.contains("raw-before-after-marker"));
        let diff = panel.dream.diff;
        assert!(!diff.is_empty());
        click(&mut panel, diff, 0);
        assert!(panel.dream.diff_expanded);
        assert!(render(&mut panel, 65, 24).contains("raw-before-after-marker"));
        let cancel = panel.dream.cancel;
        click(&mut panel, cancel, 0);
        assert!(panel.confirmation.is_none());
    }

    #[test]
    fn ellipsis_respects_wide_characters_and_tiny_widths() {
        assert_eq!(ellipsize("中文内容", 5), "中文…");
        assert_eq!(ellipsize("long", 1), "…");
        assert_eq!(ellipsize("long", 0), "");
        assert_eq!(ellipsize("short", 5), "short");
    }

    #[test]
    fn baseline_narrow_layout_and_matching_mouse_release() {
        let mut panel = panel(ActivityMode::Dream);
        render(&mut panel, 40, 24);
        assert!(!panel.dream.rows.is_empty());
        assert!(panel.dream.details.is_empty());
        let rows = panel.dream.rows;
        mouse(
            &mut panel,
            rows,
            ITEM_HEIGHT,
            MouseEventKind::Down(MouseButton::Left),
        );
        assert_eq!(panel.selected, 0);
        mouse(
            &mut panel,
            rows,
            ITEM_HEIGHT,
            MouseEventKind::Up(MouseButton::Left),
        );
        assert_eq!(panel.selected, 1);
        press(&mut panel, KeyCode::Enter);
        render(&mut panel, 40, 24);
        assert!(panel.dream.rows.is_empty());
        assert!(!panel.dream.details.is_empty());
        panel.pending_rollback = Some("beta".into());
        assert!(panel.show_rollback_confirmation("beta".into(), "preview".into()));
        render(&mut panel, 40, 24);
        let confirm = panel.dream.confirm;
        let cancel = panel.dream.cancel;
        mouse(
            &mut panel,
            confirm,
            0,
            MouseEventKind::Down(MouseButton::Left),
        );
        assert_eq!(
            mouse(&mut panel, cancel, 0, MouseEventKind::Up(MouseButton::Left)),
            ActivityAction::None
        );
        assert!(panel.confirmation.is_some());
        assert_eq!(click(&mut panel, cancel, 0), ActivityAction::None);
        assert!(panel.confirmation.is_none());
    }

    #[test]
    fn narrow_modal_shows_contextual_navigation_and_action_hints() {
        let mut panel = panel(ActivityMode::Dream);
        let screen = render(&mut panel, 40, 24);
        for hint in [
            "↑↓ select",
            "Enter open",
            "Esc close",
            "/ search",
            "r undo run",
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

        // Inline disclosures follow the long detail body instead of being pinned.
        press(&mut panel, KeyCode::Enter);
        panel.render(area, &mut buffer);
        press(&mut panel, KeyCode::End);
        buffer.reset();
        panel.render(area, &mut buffer);
        let sources = panel.dream.sources;
        assert!(!sources.is_empty());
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
    fn compact_selection_and_status_survive_focus_changes_in_both_themes() {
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
                    ..Default::default()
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
                    .set_bg(palette::SURFACE_HOVER)
                    .set_fg(palette::GREEN);
                theme::apply(theme, expected.area, &mut expected);
                for y in rows.y..rows.y + ITEM_HEIGHT {
                    for x in rows.x..rows.right() {
                        assert_eq!(buffer[(x, y)].bg, expected[(0, 0)].bg);
                    }
                }
                assert_eq!(buffer[(rows.x + 2, rows.y)].fg, expected[(0, 0)].fg);
                assert_eq!(ITEM_HEIGHT, 2);
                assert_eq!(buffer[(rows.x, rows.y)].symbol(), "▌");
                assert_eq!(buffer[(rows.x, rows.y + 1)].symbol(), "▌");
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
                ..Default::default()
            },
        )]));
        press(&mut panel, KeyCode::Enter);
        press(&mut panel, KeyCode::Char('s'));
        panel.dream.jump_to = None;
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
                error: false,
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
        panel.dream.jump_to = None;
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
    fn initial_loading_and_refresh_preserve_notice() {
        let mut panel = panel(ActivityMode::Dream);
        panel.replace_entries(Vec::new());
        panel.set_dream_loading(true);
        assert!(render(&mut panel, 160, 40).contains("Loading Dream history…"));
        panel.set_dream_loading(false);
        assert!(!render(&mut panel, 160, 40).contains("Loading Dream history…"));
        panel.show_notice("Undo completed".into());
        panel.replace_entries(Vec::new());
        panel.set_dream_context("Refreshed".into(), Some("Queue warning".into()));
        panel.set_dream_presentations(BTreeMap::new());
        assert_eq!(panel.active_dream_notice(), Some("Undo completed"));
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
