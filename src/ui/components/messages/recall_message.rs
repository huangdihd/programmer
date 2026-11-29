use async_openai::types::responses::{
    EasyInputContent, InputContent, InputItem, InputRole, Item, MessageItem, Role,
};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui_widgets::paragraph::Paragraph;
use unicode_width::UnicodeWidthChar;

use crate::ui::markdown_theme::palette;

const IDS_PREFIX: &str = "<!-- programmer-associated-memory-ids: ";
const MARKER: &str = "<!-- programmer-associated-memory: persistent recalled context -->";
const HEADING: &str = "Relevant memories from previous sessions:\n";

/// The injected snapshot, not a lookup against today's mutable memory store.
pub struct RecallMessage {
    body: String,
    count: usize,
}

impl RecallMessage {
    pub fn from_input(input: &InputItem) -> Option<Self> {
        let text = match input {
            InputItem::Item(Item::Message(MessageItem::Input(message)))
                if message.role == InputRole::Developer =>
            {
                text_parts(&message.content)
            }
            InputItem::EasyMessage(message) if message.role == Role::Developer => {
                match &message.content {
                    EasyInputContent::Text(text) => text.clone(),
                    EasyInputContent::ContentList(parts) => text_parts(parts),
                }
            }
            _ => return None,
        };
        Self::parse(&text)
    }

    fn parse(text: &str) -> Option<Self> {
        if !text.starts_with(IDS_PREFIX) && !text.starts_with(MARKER) && !text.starts_with(HEADING)
        {
            return None;
        }
        // Strip only recognized, complete framing. Unexpected text stays visible
        // rather than disappearing when an older or malformed snapshot is opened.
        let mut body = text;
        if body.starts_with(IDS_PREFIX)
            && let Some((header, remaining)) = body.split_once('\n')
            && header.ends_with(" -->")
        {
            body = remaining;
        }
        if let Some(remaining) = body.strip_prefix(MARKER) {
            body = remaining.strip_prefix('\n').unwrap_or(remaining);
        }
        body = body.strip_prefix(HEADING).unwrap_or(body);
        let count = body.lines().filter(|line| line.starts_with("- [")).count();
        Some(Self {
            body: body.to_owned(),
            count,
        })
    }

    pub fn into_paragraph(self, expanded: bool, width: u16) -> Paragraph<'static> {
        let muted = Style::new().fg(palette::MUTED);
        let noun = if self.count == 1 {
            "memory"
        } else {
            "memories"
        };
        let mut lines = vec![Line::from(vec![
            Span::styled(if expanded { "▾ " } else { "▸ " }, muted),
            Span::styled(format!("◇ Recalled {} {noun}", self.count), muted),
        ])];
        if !expanded {
            return Paragraph::new(lines);
        }
        for line in self.body.lines() {
            if let Some(entry) = line.strip_prefix("- [")
                && let Some((kind, remainder)) = entry.split_once("] (")
                && let Some((header, content)) = remainder.split_once(") ")
            {
                append_wrapped(&mut lines, kind, Style::new().fg(palette::BLUE), width);
                append_wrapped(&mut lines, &format!("({header})"), muted, width);
                append_wrapped(&mut lines, content, Style::new().fg(palette::TEXT), width);
            } else {
                // Unknown entry formats and continuation lines remain verbatim.
                append_wrapped(&mut lines, line, Style::new().fg(palette::TEXT), width);
            }
        }
        Paragraph::new(lines)
    }
}

/// Pre-wrap detail rows so every continuation retains the same indentation.
fn append_wrapped(lines: &mut Vec<Line<'static>>, text: &str, style: Style, width: u16) {
    let indent = " ".repeat(usize::from(width.min(2)));
    let available = usize::from(width.saturating_sub(2)).max(1);
    let mut row = indent.clone();
    let mut used = 0;
    for character in text.chars() {
        let character_width = character.width().unwrap_or(0);
        if used > 0 && used + character_width > available {
            lines.push(Line::from(Span::styled(row, style)));
            row = indent.clone();
            used = 0;
        }
        row.push(character);
        used += character_width;
    }
    lines.push(Line::from(Span::styled(row, style)));
}

fn text_parts(parts: &[InputContent]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            InputContent::InputText(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_single_and_multiple_entries_preserve_multiline_content() {
        for (body, count) in [
            ("- [Preference] (saved now) one\n", 1),
            (
                "- [Preference] (saved now) one\ncontinued\n\n- [Decision] (saved yesterday) two\n",
                2,
            ),
        ] {
            let text = format!("{IDS_PREFIX}[\"id\"] -->\n{MARKER}\n{HEADING}{body}");
            let recall = RecallMessage::parse(&text).unwrap();
            assert_eq!(recall.body, body);
            assert_eq!(recall.count, count);
        }
    }

    #[test]
    fn recall_legacy_heading_and_malformed_body_are_lossless() {
        let body = "unstructured text\n- [broken\n  continuation\n";
        for prefix in [HEADING.to_owned(), format!("{MARKER}\n")] {
            let recall = RecallMessage::parse(&format!("{prefix}{body}")).unwrap();
            assert_eq!(recall.body, body);
            assert_eq!(recall.count, 1);
        }
        let malformed = format!("{IDS_PREFIX}broken\nkeep everything");
        assert_eq!(RecallMessage::parse(&malformed).unwrap().body, malformed);
        assert!(RecallMessage::parse("unrelated developer instructions").is_none());
    }

    #[test]
    fn recall_render_is_one_muted_row_and_details_wrap_at_aligned_indent() {
        use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};
        let text = format!("{HEADING}- [Convention] (saved now) abcdefghijklmnop\ncontinued");
        let collapsed = RecallMessage::parse(&text)
            .unwrap()
            .into_paragraph(false, 40);
        assert_eq!(collapsed.line_count(40), 1);
        let area = Rect::new(0, 0, 40, 1);
        let mut buffer = Buffer::empty(area);
        collapsed.render(area, &mut buffer);
        let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("▸ ◇ Recalled 1 memory"));
        assert_eq!(buffer[(0, 0)].fg, palette::MUTED);

        let expanded = RecallMessage::parse(&text)
            .unwrap()
            .into_paragraph(true, 12);
        let area = Rect::new(0, 0, 12, 8);
        let mut buffer = Buffer::empty(area);
        expanded.render(area, &mut buffer);
        let row = |y| (0..12).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        assert_eq!(row(1), "  Convention");
        assert_eq!(buffer[(2, 1)].fg, palette::BLUE);
        assert_eq!(buffer[(2, 2)].fg, palette::MUTED);
        assert_eq!(row(4), "  abcdefghij");
        assert_eq!(row(5), "  klmnop    ");
        assert_eq!(row(6), "  continued ");
    }

    #[test]
    fn recall_requires_developer_role_in_both_input_forms() {
        for role in ["developer", "user", "system", "assistant"] {
            let input = InputItem::EasyMessage(
                serde_json::from_value(serde_json::json!({
                    "role": role, "content": format!("{HEADING}- [Preference] (saved now) text")
                }))
                .unwrap(),
            );
            assert_eq!(
                RecallMessage::from_input(&input).is_some(),
                role == "developer"
            );
        }
    }
}
