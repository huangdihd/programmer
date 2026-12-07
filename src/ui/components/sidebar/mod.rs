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

//! `Now` (live status) and `Turns` (per-turn record) sidebar, toggled with `Ctrl+B`.
//!
//! Operational sections retain their disclosure and item actions. The sidebar
//! owns page/turn selection and the visible click map; wheel scrolling applies
//! to the body between the navigation rows.

mod turn_loader;
pub(crate) mod turns;
pub mod ui;

/// Columns at each end of the turn row that act as the `‹` / `›` buttons.
pub(crate) const TURN_ARROW_WIDTH: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarPage {
    #[default]
    Now,
    Turns,
}

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use std::collections::HashSet;

/// Identifies one collapsible section within the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarSection {
    Agents,
    Diagnostics,
    Todos,
    Tasks,
}

/// Per-section UI state.
#[derive(Debug)]
pub(crate) struct SectionState {
    key: SidebarSection,
    collapsed: bool,
}

/// What occupies a given line in the rendered sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickTarget {
    Tabs,
    Page(SidebarPage),
    /// The fixed `‹ Turn n / m ›` row on the Turns page; `target_at`
    /// resolves it to `TurnPrev`, `Latest` or `TurnNext` by column.
    TurnNav,
    TurnPrev,
    TurnNext,
    Model,
    Providers,
    Skills,
    Mcp,
    ManagementLinks,
    Latest,
    /// Nothing actionable.
    None,
    /// Section title; click toggles collapse.
    Section(SidebarSection),
    /// A todo item; the usize is the index into the sorted todo slice.
    TodoItem(usize),
    /// A diagnostic entry; the usize is the index into the sorted diagnostics
    /// slice.
    Diagnostic(usize),
    /// A background task header; click toggles its output view.
    Task(u64),
    /// A sub-agent header; click opens its live conversation.
    Agent(u64),
    /// An MCP server in Attention (index among listed servers); click opens
    /// the MCP panel. Distinct per server so a wrapped entry hovers as one.
    McpServer(usize),
}

/// The sidebar panel itself.
#[derive(Debug)]
pub struct Sidebar {
    pub(crate) page: SidebarPage,
    pub(crate) selected_turn: Option<usize>,
    pub(crate) session_title: String,
    pub(crate) model: String,
    pub(crate) turns: Vec<turns::TurnSummary>,
    pub(crate) turn_loader: turn_loader::TurnLoader,
    area: Option<Rect>,
    /// Ordered list of sections (top → bottom).
    sections: Vec<SectionState>,
    /// Vertical scroll offset in lines (for the entire sidebar content).
    scroll_offset: u16,
    /// Whether keyboard input is routed to the sidebar.
    pub has_focus: bool,
    /// Click map built by the last render: for each rendered line (after
    /// scrolling), what is clickable there.
    pub click_map: Vec<ClickTarget>,
    /// View-relative pointer row for hover/pressed feedback.
    pointer_hover_row: Option<u16>,
    pointer_pressed_row: Option<u16>,
    /// Which button of a navigation row is under the pointer / held.
    pointer_hover_segment: u8,
    pointer_pressed_segment: u8,
    pointer_hover_background: ratatui::style::Color,
    /// Ids of background tasks whose output is expanded.
    expanded_tasks: std::collections::HashSet<u64>,
}

impl Sidebar {
    pub fn new() -> Self {
        let sections = vec![
            SectionState {
                key: SidebarSection::Todos,
                collapsed: false,
            },
            SectionState {
                key: SidebarSection::Tasks,
                collapsed: false,
            },
            SectionState {
                key: SidebarSection::Agents,
                collapsed: false,
            },
            SectionState {
                key: SidebarSection::Diagnostics,
                collapsed: false,
            },
        ];
        Sidebar {
            page: SidebarPage::Now,
            selected_turn: None,
            session_title: String::new(),
            model: String::new(),
            turns: Vec::new(),
            turn_loader: turn_loader::TurnLoader::default(),
            area: None,
            sections,
            scroll_offset: 0,
            has_focus: false,
            click_map: Vec::new(),
            pointer_hover_row: None,
            pointer_pressed_row: None,
            pointer_hover_segment: 0,
            pointer_pressed_segment: 0,
            pointer_hover_background: crate::ui::markdown_theme::palette::SURFACE_HOVER,
            expanded_tasks: std::collections::HashSet::new(),
        }
    }

    pub(crate) fn target_at(&self, column: u16, row: u16) -> Option<ClickTarget> {
        let area = self.area?;
        if column <= area.x || column >= area.right() || row < area.y || row >= area.bottom() {
            return None;
        }
        let target = self.click_map.get(usize::from(row - area.y))?;
        let width = u32::from(area.width.saturating_sub(1));
        let column = u32::from(column - area.x - 1);
        Some(match target {
            ClickTarget::Tabs => ClickTarget::Page(if ((column + 1) * 2 - 1) / width == 0 {
                SidebarPage::Now
            } else {
                SidebarPage::Turns
            }),
            ClickTarget::TurnNav => {
                let width = width.max(1);
                if column < TURN_ARROW_WIDTH {
                    ClickTarget::TurnPrev
                } else if column + TURN_ARROW_WIDTH >= width {
                    ClickTarget::TurnNext
                } else {
                    ClickTarget::Latest
                }
            }
            ClickTarget::ManagementLinks => match ((column + 1) * 3 - 1) / width {
                0 => ClickTarget::Providers,
                1 => ClickTarget::Skills,
                _ => ClickTarget::Mcp,
            },
            target => target.clone(),
        })
    }

    pub(crate) fn select_page(&mut self, page: SidebarPage) {
        self.page = page;
        self.scroll_offset = 0;
    }

    /// Pin a turn on the Turns page; `None` follows the latest turn.
    pub(crate) fn select_turn(&mut self, turn: Option<usize>) {
        self.selected_turn = turn;
        self.scroll_offset = 0;
    }

    /// The turn the Turns page shows: the pinned one, else the latest.
    pub(crate) fn shown_turn(&self) -> Option<usize> {
        self.selected_turn
            .or_else(|| self.turns.len().checked_sub(1))
    }

    /// Step to the previous turn; stepping back from "latest" pins the turn
    /// before it.
    pub(crate) fn previous_turn(&mut self) {
        if let Some(shown) = self.shown_turn()
            && shown > 0
        {
            self.select_turn(Some(shown.min(self.turns.len()) - 1));
        }
    }

    /// Step to the next turn; reaching the last one follows the latest again.
    pub(crate) fn next_turn(&mut self) {
        let Some(selected) = self.selected_turn else {
            return;
        };
        let next = selected + 1;
        if next + 1 >= self.turns.len() {
            self.select_turn(None);
        } else {
            self.select_turn(Some(next));
        }
    }

    pub(crate) fn area(&self) -> Option<Rect> {
        self.area
    }

    pub(crate) fn set_pointer_rows(
        &mut self,
        hover: Option<(u16, u8)>,
        pressed: Option<(u16, u8)>,
        hover_background: ratatui::style::Color,
    ) {
        self.pointer_hover_row = hover.map(|(row, _)| row);
        self.pointer_hover_segment = hover.map_or(0, |(_, segment)| segment);
        self.pointer_pressed_row = pressed.map(|(row, _)| row);
        self.pointer_pressed_segment = pressed.map_or(0, |(_, segment)| segment);
        self.pointer_hover_background = hover_background;
    }

    /// Hidden panels must not retain hit targets from the previous frame.
    pub(crate) fn hide(&mut self) {
        self.area = None;
        self.click_map.clear();
    }

    /// Fixed width of the sidebar in columns.
    pub fn needed_width() -> u16 {
        32
    }

    /// Current vertical scroll offset.
    pub fn scroll_offset(&self) -> u16 {
        self.scroll_offset
    }

    /// Toggle the collapse state of a section.
    pub fn toggle_section(&mut self, section: SidebarSection) {
        if let Some(s) = self.sections.iter_mut().find(|s| s.key == section) {
            s.collapsed = !s.collapsed;
        }
    }

    /// Toggle a background task's output view.
    pub fn toggle_task(&mut self, id: u64) {
        if !self.expanded_tasks.remove(&id) {
            self.expanded_tasks.insert(id);
        }
    }

    /// Whether a task's output view is expanded.
    pub(crate) fn task_expanded(&self, id: u64) -> bool {
        self.expanded_tasks.contains(&id)
    }

    pub(crate) fn expanded_task_ids(&self) -> &HashSet<u64> {
        &self.expanded_tasks
    }

    pub(crate) fn retain_existing_tasks(&mut self, tasks: &crate::tasks::TaskManager) {
        let existing = tasks.task_ids();
        self.expanded_tasks.retain(|id| existing.contains(id));
    }

    // -- scrolling --

    pub fn scroll_down(&mut self) {
        self.scroll_by(1);
    }

    pub fn scroll_up(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_sub(1);
    }

    pub fn scroll_by(&mut self, lines: u16) {
        self.scroll_offset = self.scroll_offset.saturating_add(lines);
    }

    pub fn scroll_up_by(&mut self, lines: u16) {
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
    }

    /// Clamp scroll_offset so it doesn't exceed available content.
    pub fn clamp_scroll(&mut self, total_lines: usize, visible_lines: usize) {
        let max_scroll = total_lines
            .saturating_sub(visible_lines)
            .min(usize::from(u16::MAX)) as u16;
        if self.scroll_offset > max_scroll {
            self.scroll_offset = max_scroll;
        }
    }

    // -- keyboard (minimal) --

    pub fn handle_key(&mut self, key: KeyEvent, visible_lines: u16) {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll_up();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll_down();
            }
            KeyCode::PageUp => self.scroll_up_by(visible_lines),
            KeyCode::PageDown => self.scroll_by(visible_lines),
            KeyCode::Left | KeyCode::Char('h') if self.page == SidebarPage::Turns => {
                self.previous_turn();
            }
            KeyCode::Right | KeyCode::Char('l') if self.page == SidebarPage::Turns => {
                self.next_turn();
            }
            KeyCode::Home => self.scroll_offset = 0,
            KeyCode::End => self.scroll_offset = u16::MAX,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    #[test]
    fn navigation_targets_use_rendered_column_boundaries() {
        let mut sidebar = Sidebar::new();
        sidebar.area = Some(Rect::new(10, 5, 32, 4));
        sidebar.click_map = vec![
            ClickTarget::Tabs,
            ClickTarget::None,
            ClickTarget::None,
            ClickTarget::ManagementLinks,
        ];
        assert_eq!(sidebar.page, SidebarPage::Now);
        assert_eq!(
            sidebar.target_at(25, 5),
            Some(ClickTarget::Page(SidebarPage::Now))
        );
        assert_eq!(
            sidebar.target_at(26, 5),
            Some(ClickTarget::Page(SidebarPage::Turns))
        );
        assert_eq!(sidebar.target_at(20, 8), Some(ClickTarget::Providers));
        assert_eq!(sidebar.target_at(21, 8), Some(ClickTarget::Skills));
        assert_eq!(sidebar.target_at(31, 8), Some(ClickTarget::Mcp));
        assert_eq!(sidebar.target_at(10, 5), None);
        assert_eq!(sidebar.target_at(42, 5), None);
        sidebar.select_turn(Some(0));
        assert_eq!(
            sidebar.page,
            SidebarPage::Now,
            "pinning a turn never switches pages"
        );
        assert_eq!(sidebar.selected_turn, Some(0));
        sidebar.scroll_by(10);
        sidebar.select_turn(None);
        assert_eq!(sidebar.selected_turn, None);
        assert_eq!(sidebar.scroll_offset(), 0);
    }

    #[test]
    fn turn_switcher_steps_through_turns_and_returns_to_latest() {
        let mut sidebar = Sidebar::new();
        sidebar.previous_turn();
        assert_eq!(sidebar.selected_turn, None, "no turns: nothing to pin");
        let turn = turns::TurnSummary {
            start_index: 0,
            end_index: 0,
            prompt: String::new(),
            memories: Vec::new(),
            approvals: Vec::new(),
            system_events: Vec::new(),
            memory_writes: Vec::new(),
            usage: None,
        };
        sidebar.turns = vec![turn; 3];
        assert_eq!(sidebar.shown_turn(), Some(2));
        sidebar.next_turn();
        assert_eq!(sidebar.selected_turn, None, "already on the latest");
        sidebar.previous_turn();
        assert_eq!(sidebar.selected_turn, Some(1));
        sidebar.previous_turn();
        sidebar.previous_turn();
        assert_eq!(sidebar.selected_turn, Some(0), "stops at the first turn");
        sidebar.next_turn();
        assert_eq!(sidebar.selected_turn, Some(1));
        sidebar.next_turn();
        assert_eq!(sidebar.selected_turn, None, "the last turn follows latest");

        sidebar.page = SidebarPage::Turns;
        sidebar.handle_key(key(KeyCode::Left), 10);
        assert_eq!(sidebar.selected_turn, Some(1));
        sidebar.handle_key(key(KeyCode::Right), 10);
        assert_eq!(sidebar.selected_turn, None);
        sidebar.page = SidebarPage::Now;
        sidebar.handle_key(key(KeyCode::Left), 10);
        assert_eq!(sidebar.selected_turn, None, "arrows only step on Turns");

        sidebar.area = Some(Rect::new(10, 5, 33, 4));
        sidebar.click_map = vec![ClickTarget::Tabs, ClickTarget::TurnNav];
        assert_eq!(sidebar.target_at(11, 6), Some(ClickTarget::TurnPrev));
        assert_eq!(sidebar.target_at(14, 6), Some(ClickTarget::TurnPrev));
        assert_eq!(sidebar.target_at(15, 6), Some(ClickTarget::Latest));
        assert_eq!(sidebar.target_at(38, 6), Some(ClickTarget::Latest));
        assert_eq!(sidebar.target_at(39, 6), Some(ClickTarget::TurnNext));
        assert_eq!(sidebar.target_at(42, 6), Some(ClickTarget::TurnNext));
    }

    #[test]
    fn keyboard_scroll_supports_lines_pages_and_boundaries() {
        let mut sidebar = Sidebar::new();
        sidebar.handle_key(key(KeyCode::Down), 10);
        sidebar.handle_key(key(KeyCode::PageDown), 10);
        assert_eq!(sidebar.scroll_offset(), 11);

        sidebar.handle_key(key(KeyCode::PageUp), 10);
        assert_eq!(sidebar.scroll_offset(), 1);
        sidebar.handle_key(key(KeyCode::Home), 10);
        assert_eq!(sidebar.scroll_offset(), 0);
        sidebar.handle_key(key(KeyCode::End), 10);
        sidebar.clamp_scroll(30, 10);
        assert_eq!(sidebar.scroll_offset(), 20);
    }
}
