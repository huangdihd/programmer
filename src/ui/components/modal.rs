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

//! Shared chrome for management panels (providers, MCP, skills, …): a
//! centered rounded frame with a title row, an optional notice, a body the
//! panel fills, and a footer of key hints.
//!
//! Panels must route both rendering and mouse hit-testing through
//! [`Modal::layout`], so clicks always land on what was drawn.

use crate::ui::markdown_theme::palette;
use crate::ui::theme::role;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

/// Below this size the modal takes the whole screen instead of floating.
const FLOAT_MIN_WIDTH: u16 = 72;
const FLOAT_MIN_HEIGHT: u16 = 18;
const MAX_WIDTH: u16 = 128;

/// Marker drawn before the selected row of a list. One accent, one glyph.
pub(crate) const LIST_MARKER: &str = "› ";

/// Background and text of the selected list row.
pub(crate) fn selected_style() -> Style {
    Style::default()
        .fg(palette::TEXT)
        .bg(palette::SURFACE_HOVER)
        .add_modifier(Modifier::BOLD)
}

/// Style for [`LIST_MARKER`] on the selected row.
pub(crate) fn marker_style() -> Style {
    Style::default().fg(palette::BLUE)
}

/// Where each part of a modal sits for a given screen area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModalLayout {
    /// The whole frame, border included.
    pub frame: Rect,
    /// Title row.
    pub header: Rect,
    /// Notice row, when the modal has one.
    pub notice: Option<Rect>,
    /// Space the panel draws its own content into.
    pub body: Rect,
    /// Key-hint rows at the bottom.
    pub footer: Rect,
}

/// A management panel's frame. Build it the same way for render and for
/// hit-testing, then call [`Modal::layout`] or [`Modal::render`].
#[derive(Debug, Clone, Default)]
pub(crate) struct Modal {
    title: String,
    subtitle: Option<String>,
    notice: Option<Line<'static>>,
    hints: Vec<(String, String)>,
    close_hint: Option<String>,
}

impl Modal {
    pub(crate) fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            close_hint: Some("Esc close".into()),
            ..Self::default()
        }
    }

    /// Faint text after the title, e.g. `12 configured · 6 failed`.
    pub(crate) fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        let subtitle = subtitle.into();
        self.subtitle = (!subtitle.is_empty()).then_some(subtitle);
        self
    }

    /// A one-row notice under the title (a warning, a confirmation prompt).
    pub(crate) fn notice(mut self, notice: Line<'static>) -> Self {
        self.notice = Some(notice);
        self
    }

    /// Key hints for the footer, as `(key, action)` pairs.
    pub(crate) fn hints<K: Into<String>, A: Into<String>>(
        mut self,
        hints: impl IntoIterator<Item = (K, A)>,
    ) -> Self {
        self.hints = hints
            .into_iter()
            .map(|(key, action)| (key.into(), action.into()))
            .collect();
        self
    }

    /// Replace the right-aligned close hint on the title row (`Esc back`),
    /// or hide it with an empty string.
    pub(crate) fn close_hint(mut self, hint: impl Into<String>) -> Self {
        let hint = hint.into();
        self.close_hint = (!hint.is_empty()).then_some(hint);
        self
    }

    /// The frame for `area`: floating and centered when there is room,
    /// otherwise the full area.
    pub(crate) fn frame(area: Rect) -> Rect {
        if area.width < FLOAT_MIN_WIDTH || area.height < FLOAT_MIN_HEIGHT {
            return area;
        }
        let width = (area.width * 9 / 10).clamp(FLOAT_MIN_WIDTH, MAX_WIDTH);
        let height = (area.height * 17 / 20).max(FLOAT_MIN_HEIGHT);
        Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        }
    }

    pub(crate) fn layout(&self, area: Rect) -> ModalLayout {
        let frame = Self::frame(area);
        // Border plus one column of padding on each side.
        let inner = Rect {
            x: frame.x.saturating_add(2),
            y: frame.y.saturating_add(1),
            width: frame.width.saturating_sub(4),
            height: frame.height.saturating_sub(2),
        };
        let header = Rect { height: 1, ..inner };
        let mut top = inner.y.saturating_add(1);
        let notice = self.notice.as_ref().map(|_| {
            let row = Rect {
                y: top,
                height: 1,
                ..inner
            };
            top = top.saturating_add(1);
            row
        });
        // A blank row separates the heading from the body.
        top = top.saturating_add(1);
        let footer_height = (hint_lines(&self.hints, inner.width).len() as u16).max(1);
        let footer = Rect {
            y: inner.bottom().saturating_sub(footer_height),
            height: footer_height,
            ..inner
        };
        // And another separates the body from the hints.
        let body_bottom = footer.y.saturating_sub(1).max(top);
        let body = Rect {
            y: top.min(body_bottom),
            height: body_bottom.saturating_sub(top),
            ..inner
        };
        ModalLayout {
            frame,
            header,
            notice,
            body,
            footer,
        }
    }

    /// Hit regions for footer hints, in the same order as [`Self::hints`].
    /// Keep pointer targets aligned with the wrapped footer at every width.
    pub(crate) fn hint_areas(&self, area: Rect) -> Vec<Rect> {
        let footer = self.layout(area).footer;
        let width = usize::from(footer.width).max(1);
        let mut used = 0;
        let mut row = footer.y;
        self.hints
            .iter()
            .map(|(key, action)| {
                let pair = key.width() + 1 + action.width();
                let gap = if used == 0 { 0 } else { 2 };
                if used > 0 && used + gap + pair > width {
                    row = row.saturating_add(1);
                    used = 0;
                }
                if used > 0 {
                    used += 2;
                }
                let column = used.min(width);
                used += pair;
                Rect::new(
                    footer.x.saturating_add(column as u16),
                    row,
                    pair.min(width.saturating_sub(column)) as u16,
                    u16::from(row < footer.bottom()),
                )
            })
            .collect()
    }

    /// Clear the frame, draw the chrome and return the layout so the panel
    /// can draw its body.
    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer) -> ModalLayout {
        let layout = self.layout(area);
        Clear.render(layout.frame, buf);
        let floating = layout.frame != area;
        let mut block = Block::default().style(Style::default().bg(palette::SURFACE));
        if floating {
            block = block
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(role::BORDER));
        }
        block.render(layout.frame, buf);

        let mut title = vec![Span::styled(
            self.title.clone(),
            Style::default()
                .fg(palette::TEXT)
                .add_modifier(Modifier::BOLD),
        )];
        if let Some(subtitle) = &self.subtitle {
            title.push(Span::styled(
                format!("  {subtitle}"),
                Style::default().fg(palette::FAINT),
            ));
        }
        Paragraph::new(Line::from(title)).render(layout.header, buf);
        if let Some(close) = &self.close_hint {
            let width = (close.width() as u16).min(layout.header.width);
            let title_width = self.title.width() as u16
                + self
                    .subtitle
                    .as_ref()
                    .map_or(0, |subtitle| subtitle.width() as u16 + 2);
            // Never paint the close hint over the title.
            if title_width + 2 + width <= layout.header.width {
                Paragraph::new(Span::styled(
                    close.clone(),
                    Style::default().fg(palette::FAINT),
                ))
                .render(
                    Rect {
                        x: layout.header.right() - width,
                        width,
                        ..layout.header
                    },
                    buf,
                );
            }
        }
        if let (Some(row), Some(notice)) = (layout.notice, &self.notice) {
            Paragraph::new(notice.clone()).render(row, buf);
        }
        Paragraph::new(hint_lines(&self.hints, layout.footer.width)).render(layout.footer, buf);
        layout
    }
}

/// Footer hints wrapped to `width`: keys in the body tone, actions faint,
/// pairs separated by two spaces.
fn hint_lines(hints: &[(String, String)], width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (key, action) in hints {
        let pair = key.width() + 1 + action.width();
        let gap = if spans.is_empty() { 0 } else { 2 };
        if !spans.is_empty() && used + gap + pair > width {
            lines.push(Line::from(std::mem::take(&mut spans)));
            used = 0;
        }
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
            used += 2;
        }
        spans.push(Span::styled(
            key.clone(),
            Style::default()
                .fg(palette::MUTED)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {action}"),
            Style::default().fg(palette::FAINT),
        ));
        used += pair;
    }
    if !spans.is_empty() {
        lines.push(Line::from(spans));
    }
    lines
}

/// The search row a panel shows while filtering: `filter  query▏  3 of 12`.
pub(crate) fn filter_line(query: &str, shown: usize, total: usize) -> Line<'static> {
    Line::from(vec![
        Span::styled("filter  ", Style::default().fg(palette::FAINT)),
        Span::styled(query.to_owned(), Style::default().fg(palette::TEXT)),
        Span::styled("\u{258f}", Style::default().fg(palette::BLUE)),
        Span::styled(
            format!("  {shown} of {total}"),
            Style::default().fg(palette::FAINT),
        ),
    ])
}

/// One labelled field of an edit form. The focused field gets the marker
/// and a caret; labels are right-aligned to `label_width`.
pub(crate) fn form_row(
    label: &str,
    value: &str,
    focused: bool,
    label_width: usize,
) -> Line<'static> {
    let marker = if focused { LIST_MARKER } else { "  " };
    let label_style = if focused {
        Style::default()
            .fg(palette::TEXT)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette::MUTED)
    };
    let mut spans = vec![
        Span::styled(marker, marker_style()),
        Span::styled(format!("{label:>label_width$}  "), label_style),
        Span::styled(value.to_owned(), Style::default().fg(palette::TEXT)),
    ];
    if focused {
        spans.push(Span::styled("\u{258f}", Style::default().fg(palette::BLUE)));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(buf: &Buffer, area: Rect) -> Vec<String> {
        (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn floats_centered_when_there_is_room_and_fills_small_screens() {
        let wide = Rect::new(0, 0, 140, 42);
        let frame = Modal::frame(wide);
        assert!(frame.width < wide.width && frame.height < wide.height);
        assert_eq!(frame.x * 2 + frame.width, wide.width);
        assert!(frame.width <= MAX_WIDTH);

        let small = Rect::new(0, 0, 60, 16);
        assert_eq!(Modal::frame(small), small);
    }

    #[test]
    fn layout_parts_stay_inside_the_frame_and_do_not_overlap() {
        let modal = Modal::new("Providers")
            .notice(Line::from("! refresh incomplete"))
            .hints([("↑↓", "navigate"), ("Enter", "set default")]);
        let layout = modal.layout(Rect::new(0, 0, 140, 42));
        for part in [
            layout.header,
            layout.body,
            layout.footer,
            layout.notice.unwrap(),
        ] {
            assert!(layout.frame.contains(part.as_position()), "{part:?}");
            assert!(part.right() <= layout.frame.right());
            assert!(part.bottom() <= layout.frame.bottom());
        }
        assert!(layout.notice.unwrap().y > layout.header.y);
        assert!(layout.body.y > layout.notice.unwrap().y);
        assert!(layout.footer.y > layout.body.bottom());
        assert!(layout.body.height > 10);
    }

    #[test]
    fn renders_title_subtitle_close_hint_and_hints() {
        let area = Rect::new(0, 0, 100, 24);
        let mut buf = Buffer::empty(area);
        let layout = Modal::new("Providers")
            .subtitle("12 configured")
            .hints([("↑↓", "navigate"), ("q/Esc", "close")])
            .render(area, &mut buf);
        let header = text(&buf, layout.header).concat();
        assert!(header.starts_with("Providers  12 configured"), "{header}");
        assert!(header.ends_with("Esc close"), "{header}");
        let footer = text(&buf, layout.footer).concat();
        assert!(footer.starts_with("↑↓ navigate  q/Esc close"), "{footer}");
        assert!(text(&buf, area)[usize::from(layout.frame.y)].contains('╭'));
    }

    #[test]
    fn hints_wrap_instead_of_running_off_the_frame() {
        let hints: Vec<(String, String)> = (0..12)
            .map(|index| (format!("k{index}"), "does a thing".to_owned()))
            .collect();
        let lines = hint_lines(&hints, 40);
        assert!(lines.len() > 1);
        for line in &lines {
            assert!(line.width() <= 40, "{line:?}");
        }
    }

    #[test]
    fn form_row_marks_only_the_focused_field() {
        let focused = form_row("name", "openai", true, 8).to_string();
        let idle = form_row("base_url", "https://x", false, 8).to_string();
        assert!(focused.starts_with("› "));
        assert!(focused.ends_with('▏'));
        assert!(idle.starts_with("  base_url  "));
    }
}
