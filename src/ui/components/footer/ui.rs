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

use super::footer::Footer;
use crate::classifier::WorkMode;
use crate::ui::markdown_theme::palette;
use crate::ui::theme::role;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Paragraph, Widget};

const DIM: Color = palette::MUTED;

impl Widget for &Footer {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // Cancellation context must not be squeezed out by model and branding.
        if self.status.status
            == crate::ui::components::status_bar::status_bar::StatusState::Cancelling
        {
            (&self.status).render(area, buf);
            return;
        }
        let sandbox_text = self.sandbox_text();
        let model_text = self.model_text();
        let thinking_text = self.thinking_text();

        // LSP indicator: shown whenever the project has an LSP checker
        // configured (from startup) or a server is live. Command-backend
        // projects see no extra clutter.
        let lsp = crate::diagnostics::lsp_status();
        let (lsp_text, lsp_style) = if lsp.checking {
            (
                " \u{25c8} LSP \u{27f3} ".to_string(),
                Style::default().fg(palette::YELLOW),
            )
        } else if lsp.failed {
            (
                " \u{25c8} LSP \u{2717} ".to_string(),
                Style::default().fg(palette::RED),
            )
        } else if lsp.servers > 0 {
            (
                format!(" \u{25c8} LSP {} ", lsp.servers),
                Style::default().fg(DIM),
            )
        } else if self.lsp_configured {
            (
                " \u{25c8} LSP ".to_string(),
                Style::default().fg(palette::FAINT),
            )
        } else {
            (String::new(), Style::default())
        };

        let chunks = self.layout(area);

        // Far left: the work mode as a small chip. One accent; YOLO is the
        // only mode that warns, because it skips review entirely.
        let chip_style = match self.work_mode {
            WorkMode::Manual => Style::default()
                .fg(palette::TEXT)
                .bg(palette::SURFACE_HOVER),
            WorkMode::Auto => Style::default()
                .fg(palette::BLUE)
                .bg(palette::SURFACE_HOVER),
            WorkMode::Plan => Style::default()
                .fg(palette::BLUE)
                .bg(palette::SURFACE_HOVER),
            WorkMode::Yolo => Style::default().fg(palette::CODE_BG).bg(palette::YELLOW),
        }
        .add_modifier(Modifier::BOLD);
        let chip = self.mode_chip();
        let chip_area = Rect {
            x: chunks[0].x.saturating_add(2).min(chunks[0].right()),
            width: chunks[0].width.saturating_sub(3),
            ..chunks[0]
        };
        Paragraph::new(chip)
            .style(chip_style)
            .render(chip_area, buf);

        Paragraph::new(sandbox_text)
            .style(Style::default().fg(DIM))
            .render(chunks[1], buf);

        (&self.status).render(chunks[2], buf);

        let expand_all = self.expand_all_text();
        if !expand_all.is_empty() {
            Paragraph::new(expand_all)
                .style(Style::default().fg(palette::BLUE))
                .render(chunks[3], buf);
        }

        if !lsp_text.is_empty() {
            Paragraph::new(lsp_text)
                .style(lsp_style)
                .render(chunks[4], buf);
        }

        // Keep the active model and independently clickable thinking level
        // anchored at the right edge.
        if !model_text.is_empty() {
            Paragraph::new(model_text)
                .right_aligned()
                .style(Style::default().fg(role::SUBTLE))
                .render(chunks[5], buf);
            Paragraph::new(thinking_text)
                .style(Style::default().fg(role::SUBTLE))
                .render(chunks[6], buf);
        }
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use crate::ui::components::status_bar::status_bar::StatusState;

    #[test]
    fn cancelling_footer_prioritizes_wait_context_over_model_and_branding() {
        let mut footer = Footer::new();
        footer.current_model = "a-very-long-provider-model-name".into();
        footer.status.set(StatusState::Cancelling);
        footer.status.detail = Some("waiting for tool batch: command (last observed)".into());
        let area = Rect::new(0, 0, 80, 1);
        let mut buffer = Buffer::empty(area);
        (&footer).render(area, &mut buffer);
        let line = (0..area.width)
            .map(|x| buffer[(x, 0)].symbol())
            .collect::<String>();
        assert!(line.contains("Cancelling"));
        assert!(line.contains("tool batch: command"));
        assert!(!line.contains("provider"));
        assert!(!line.contains("GPL"));
    }

    #[test]
    fn expand_all_is_announced_in_the_footer_only_while_active() {
        let render = |expand_all: bool| {
            let mut footer = Footer::new();
            footer.current_model = "provider/model".into();
            footer.expand_all = expand_all;
            let area = Rect::new(0, 0, 100, 1);
            let mut buffer = Buffer::empty(area);
            (&footer).render(area, &mut buffer);
            (0..area.width)
                .map(|x| buffer[(x, 0)].symbol())
                .collect::<String>()
        };
        assert!(render(true).contains("all expanded"));
        assert!(!render(false).contains("expanded"));
        assert!(render(true).contains("provider/model"));
    }
}
