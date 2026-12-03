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

//! Status and per-turn Details sidebar, toggled with `Ctrl+B`.
//!
//! Operational sections retain their disclosure and item actions. The sidebar
//! owns page/turn selection and the visible click map; wheel scrolling applies
//! to the body between the navigation rows.

mod turn_loader;
pub(crate) mod turns;
pub mod ui;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarPage {
    #[default]
    Status,
    Details,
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
            page: SidebarPage::Status,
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
                SidebarPage::Status
            } else {
                SidebarPage::Details
            }),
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

    pub(crate) fn select_turn(&mut self, turn: Option<usize>) {
        self.selected_turn = turn;
        self.select_page(SidebarPage::Details);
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
        assert_eq!(sidebar.page, SidebarPage::Status);
        assert_eq!(
            sidebar.target_at(25, 5),
            Some(ClickTarget::Page(SidebarPage::Status))
        );
        assert_eq!(
            sidebar.target_at(26, 5),
            Some(ClickTarget::Page(SidebarPage::Details))
        );
        assert_eq!(sidebar.target_at(20, 8), Some(ClickTarget::Providers));
        assert_eq!(sidebar.target_at(21, 8), Some(ClickTarget::Skills));
        assert_eq!(sidebar.target_at(31, 8), Some(ClickTarget::Mcp));
        assert_eq!(sidebar.target_at(10, 5), None);
        assert_eq!(sidebar.target_at(42, 5), None);
        sidebar.select_turn(Some(0));
        assert_eq!(sidebar.page, SidebarPage::Details);
        assert_eq!(sidebar.selected_turn, Some(0));
        sidebar.scroll_by(10);
        sidebar.select_turn(None);
        assert_eq!(sidebar.selected_turn, None);
        assert_eq!(sidebar.scroll_offset(), 0);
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
