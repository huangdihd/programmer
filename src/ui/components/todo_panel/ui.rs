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

use super::{AddMode, TodoPanel};
use crate::todos::TodoStatus;
use crate::ui::components::modal::{LIST_MARKER, Modal, form_row, selected_style};
use crate::ui::markdown_theme::palette;
use crate::ui::text::truncate_to_width;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget, Wrap};

impl TodoPanel {
    pub(super) fn modal(&self) -> Modal {
        let hints = match self.add_mode {
            AddMode::Hidden => vec![
                ("↑↓", "navigate"),
                ("Enter", "toggle"),
                ("a", "add"),
                ("d", "delete"),
                ("Esc", "close"),
            ],
            AddMode::Title { .. } => vec![("Enter", "next (description)"), ("Esc", "cancel")],
            AddMode::Description { .. } => vec![("Enter", "save"), ("Esc", "skip description")],
        };
        Modal::new("Todos")
            .subtitle(format!("{} items", self.list.todos.len()))
            .close_hint(match self.add_mode {
                AddMode::Hidden => "Esc close",
                AddMode::Title { .. } => "Esc cancel",
                AddMode::Description { .. } => "Esc skip description",
            })
            .hints(hints)
    }

    /// Render the todo panel into the given area.
    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let inner = self.modal().render(area, buf).body;

        match &self.add_mode {
            AddMode::Hidden => self.render_list(inner, buf),
            AddMode::Title { input } => self.render_add_title(inner, buf, input),
            AddMode::Description { input, .. } => self.render_add_description(inner, buf, input),
        }
    }

    fn render_list(&self, area: Rect, buf: &mut Buffer) {
        if self.list.todos.is_empty() {
            let msg = Paragraph::new("No todos yet. Press 'a' to add one.")
                .style(Style::default().fg(palette::MUTED))
                .wrap(Wrap { trim: true });
            msg.render(area, buf);

            return;
        }

        let visible_count = Self::VISIBLE_ITEMS
            .min(self.list.todos.len())
            .min(usize::from(area.height / 2));
        let offset = self.visible_offset(area.height);
        let highlight_style = selected_style();

        for i in 0..visible_count {
            let idx = offset + i;
            if idx >= self.list.todos.len() {
                break;
            }
            let todo = &self.list.todos[idx];
            let is_selected = idx == self.selected;

            let (icon, status_color) = match todo.status {
                TodoStatus::Pending => (TodoStatus::Pending.icon(), palette::MUTED),
                TodoStatus::InProgress => (TodoStatus::InProgress.icon(), palette::YELLOW),
                TodoStatus::Completed => (TodoStatus::Completed.icon(), palette::GREEN),
                TodoStatus::Cancelled => (TodoStatus::Cancelled.icon(), palette::RED),
            };

            let marker = if is_selected { LIST_MARKER } else { "  " };
            let title = truncate_to_width(&todo.title, 50);

            let line_style = if is_selected {
                highlight_style
            } else {
                Style::default()
            };

            let line = Line::from(vec![
                Span::raw(marker),
                Span::styled(icon, Style::default().fg(status_color)),
                Span::raw(format!(" {title}")),
            ]);
            let description = Line::styled(
                format!("  {}", todo.description.as_deref().unwrap_or("")),
                Style::default().fg(palette::MUTED),
            );
            Paragraph::new(vec![line, description])
                .style(line_style)
                .render(Rect::new(area.x, area.y + 2 * i as u16, area.width, 2), buf);
        }
    }

    fn render_add_title(&self, area: Rect, buf: &mut Buffer, input: &str) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);

        Paragraph::new(Line::from(vec![Span::styled(
            "New todo — title:",
            Style::default().fg(palette::TEXT).bold(),
        )]))
        .render(chunks[0], buf);

        let input_line = form_row("Title", input, true, 12);
        Paragraph::new(input_line).render(chunks[1], buf);
    }

    fn render_add_description(&self, area: Rect, buf: &mut Buffer, input: &str) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);

        Paragraph::new(Line::from(vec![Span::styled(
            "Description (optional, Enter to save):",
            Style::default().fg(palette::TEXT).bold(),
        )]))
        .render(chunks[0], buf);

        let input_line = form_row("Description", input, true, 12);
        Paragraph::new(input_line).render(chunks[1], buf);
    }
}
