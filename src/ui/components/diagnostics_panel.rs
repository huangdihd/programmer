// Copyright (C) 2026 huangdihd
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

//! Modal editor for `.programmer/diagnostics.toml`.

use crate::diagnostics::{Checker, CheckerKind, DiagnosticsProfile};
use crate::ui::components::modal::{LIST_MARKER, Modal, form_row, selected_style};
use crate::ui::interaction::InteractionAnimation;
use crate::ui::markdown_theme::palette;
use crate::ui::theme::role;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Widget};
use std::cell::Cell;

const LABELS: [&str; 7] = [
    "name",
    "kind (command/lsp)",
    "command",
    "parser",
    "pattern",
    "run_on (comma-separated)",
    "lint (true/false)",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PanelAction {
    None,
    Close,
    Saved(DiagnosticsProfile),
}

#[derive(Debug)]
struct Form {
    original: Option<usize>,
    fields: [String; 7],
    focus: usize,
    error: Option<String>,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            original: None,
            fields: [
                String::new(),
                "command".to_string(),
                String::new(),
                "gnu".to_string(),
                String::new(),
                String::new(),
                "false".to_string(),
            ],
            focus: 0,
            error: None,
        }
    }
}

#[derive(Debug)]
enum Mode {
    List,
    ConfirmDelete(usize),
    Form(Box<Form>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseTarget {
    Checker(usize),
    FormField(usize),
    Add,
    Edit,
    Delete,
    ConfirmDelete,
    Cancel,
    Save,
    Close,
}

#[derive(Debug)]
pub struct DiagnosticsPanel {
    profile: DiagnosticsProfile,
    selected: usize,
    mode: Mode,
    mouse_hover: Option<MouseTarget>,
    mouse_pressed: Option<MouseTarget>,
    interaction_animation: InteractionAnimation,
    list_offset: Cell<usize>,
}

impl DiagnosticsPanel {
    pub(crate) fn load() -> Result<Self, String> {
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let profile = match DiagnosticsProfile::load(&cwd) {
            Some(result) => result?,
            None => DiagnosticsProfile::default(),
        };
        Ok(Self {
            profile,
            selected: 0,
            mode: Mode::List,
            mouse_hover: None,
            mouse_pressed: None,
            interaction_animation: InteractionAnimation::default(),
            list_offset: Cell::new(0),
        })
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> PanelAction {
        match &mut self.mode {
            Mode::List => self.handle_list_key(key),
            Mode::ConfirmDelete(_) => self.handle_confirm_key(key),
            Mode::Form(_) => self.handle_form_key(key),
        }
    }

    pub(crate) fn handle_paste(&mut self, data: &str) {
        if let Mode::Form(form) = &mut self.mode {
            let clean = data.replace(['\r', '\n'], " ");
            form.fields[form.focus].push_str(&clean);
        }
    }

    /// Handle pointer input using the same actions as the keyboard UI.
    /// Activation occurs only when a left-button release matches its press.
    pub(crate) fn handle_mouse(&mut self, mouse: MouseEvent, area: Rect) -> PanelAction {
        let target = self.mouse_target(mouse.column, mouse.row, area);
        match mouse.kind {
            MouseEventKind::Moved => self.set_mouse_hover(target),
            MouseEventKind::Down(MouseButton::Left) => {
                self.set_mouse_hover(target);
                self.mouse_pressed = target;
                self.select_mouse_target(target);
                self.interaction_animation.cancel();
            }
            MouseEventKind::Drag(MouseButton::Left) => self.set_mouse_hover(target),
            MouseEventKind::Up(MouseButton::Left) => {
                self.set_mouse_hover(target);
                let activate = self
                    .mouse_pressed
                    .take()
                    .filter(|pressed| Some(*pressed) == target);
                if activate.is_some() {
                    self.interaction_animation.restart();
                }
                return activate.map_or(PanelAction::None, |target| {
                    self.activate_mouse_target(target)
                });
            }
            MouseEventKind::ScrollUp if self.pointer_over_list(mouse.column, mouse.row, area) => {
                return self.handle_key(KeyEvent::new(KeyCode::Up, mouse.modifiers));
            }
            MouseEventKind::ScrollDown if self.pointer_over_list(mouse.column, mouse.row, area) => {
                return self.handle_key(KeyEvent::new(KeyCode::Down, mouse.modifiers));
            }
            _ => {}
        }
        PanelAction::None
    }

    pub(crate) fn interaction_animation_active(&self) -> bool {
        self.interaction_animation.active()
    }

    pub(crate) fn cancel_pointer_gesture(&mut self) {
        self.mouse_hover = None;
        self.mouse_pressed = None;
        self.interaction_animation.cancel();
    }

    fn set_mouse_hover(&mut self, target: Option<MouseTarget>) {
        if self.mouse_hover != target {
            self.mouse_hover = target;
            if target.is_some() {
                self.interaction_animation.restart();
            } else {
                self.interaction_animation.cancel();
            }
        }
    }

    fn select_mouse_target(&mut self, target: Option<MouseTarget>) {
        match target {
            Some(MouseTarget::Checker(index)) => self.selected = index,
            Some(MouseTarget::FormField(index)) => {
                if let Mode::Form(form) = &mut self.mode {
                    form.focus = index;
                }
            }
            _ => {}
        }
    }

    fn activate_mouse_target(&mut self, target: MouseTarget) -> PanelAction {
        self.select_mouse_target(Some(target));
        let code = match target {
            MouseTarget::Checker(_) | MouseTarget::Edit => KeyCode::Enter,
            MouseTarget::FormField(_) => return PanelAction::None,
            MouseTarget::Add => KeyCode::Char('a'),
            MouseTarget::Delete => KeyCode::Char('d'),
            MouseTarget::ConfirmDelete => KeyCode::Char('y'),
            MouseTarget::Cancel => KeyCode::Esc,
            MouseTarget::Save => KeyCode::Enter,
            MouseTarget::Close => KeyCode::Esc,
        };
        self.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn mouse_target(&self, column: u16, row: u16, area: Rect) -> Option<MouseTarget> {
        if !area.contains((column, row).into()) {
            return None;
        }
        let chunks = self.panel_chunks(area);
        let content = Block::default().title(" ").inner(chunks[1]);
        if content.contains((column, row).into()) {
            let content_row = usize::from(row - content.y);
            return match &self.mode {
                Mode::List | Mode::ConfirmDelete(_) => {
                    let visible = usize::from(content.height).div_ceil(2);
                    if visible == 0 {
                        return None;
                    }
                    let offset = self.list_offset.get();
                    let index = offset + content_row / 2;
                    (content_row / 2 < visible && index < self.profile.checkers.len())
                        .then_some(MouseTarget::Checker(index))
                }
                Mode::Form(_) => {
                    (content_row < LABELS.len()).then_some(MouseTarget::FormField(content_row))
                }
            };
        }
        self.modal()
            .hint_areas(area)
            .into_iter()
            .zip(self.hints())
            .find(|(hit, _)| hit.contains((column, row).into()))
            .and_then(|(_, (_, _, target))| target)
    }

    fn pointer_over_list(&self, column: u16, row: u16, area: Rect) -> bool {
        matches!(self.mode, Mode::List)
            && Block::default()
                .title(" ")
                .inner(self.panel_chunks(area)[1])
                .contains((column, row).into())
    }

    fn mouse_style(&self, target: MouseTarget) -> Option<Style> {
        if self.mouse_pressed == Some(target) && self.mouse_hover == Some(target) {
            Some(
                Style::default()
                    .fg(role::SELECTION_TEXT)
                    .bg(role::INTERACTION_PRESSED_BG)
                    .bold(),
            )
        } else if self.mouse_hover == Some(target) {
            Some(
                Style::default()
                    .fg(role::SELECTION_TEXT)
                    .bg(self.interaction_animation.hover_background()),
            )
        } else {
            None
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) -> PanelAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return PanelAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected =
                    (self.selected + 1).min(self.profile.checkers.len().saturating_sub(1));
            }
            KeyCode::Char('a') => self.mode = Mode::Form(Box::default()),
            KeyCode::Char('e') | KeyCode::Enter => {
                if let Some(checker) = self.profile.checkers.get(self.selected) {
                    self.mode = Mode::Form(Box::new(Form {
                        original: Some(self.selected),
                        fields: checker_fields(checker),
                        focus: 0,
                        error: None,
                    }));
                }
            }
            KeyCode::Char('d') if !self.profile.checkers.is_empty() => {
                self.mode = Mode::ConfirmDelete(self.selected);
            }
            _ => {}
        }
        PanelAction::None
    }

    fn handle_confirm_key(&mut self, key: KeyEvent) -> PanelAction {
        match key.code {
            KeyCode::Char('y' | 'Y') => {
                let Mode::ConfirmDelete(index) = self.mode else {
                    unreachable!();
                };
                self.profile.checkers.remove(index);
                self.selected = self
                    .selected
                    .min(self.profile.checkers.len().saturating_sub(1));
                self.mode = Mode::List;
                PanelAction::Saved(self.profile.clone())
            }
            KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                self.mode = Mode::List;
                PanelAction::None
            }
            _ => PanelAction::None,
        }
    }

    fn handle_form_key(&mut self, key: KeyEvent) -> PanelAction {
        let Mode::Form(form) = &mut self.mode else {
            unreachable!();
        };
        match key.code {
            KeyCode::Esc => self.mode = Mode::List,
            KeyCode::Tab | KeyCode::Down => form.focus = (form.focus + 1) % LABELS.len(),
            KeyCode::BackTab | KeyCode::Up => {
                form.focus = (form.focus + LABELS.len() - 1) % LABELS.len();
            }
            KeyCode::Backspace => {
                form.fields[form.focus].pop();
            }
            KeyCode::Char(character) => form.fields[form.focus].push(character),
            KeyCode::Enter => return self.submit_form(),
            _ => {}
        }
        PanelAction::None
    }

    fn submit_form(&mut self) -> PanelAction {
        let Mode::Form(form) = &mut self.mode else {
            unreachable!();
        };
        let checker = match checker_from_fields(&form.fields) {
            Ok(checker) => checker,
            Err(error) => {
                form.error = Some(error);
                return PanelAction::None;
            }
        };
        let mut candidate = self.profile.clone();
        if let Some(index) = form.original {
            candidate.checkers[index] = checker;
        } else {
            candidate.checkers.push(checker);
            self.selected = candidate.checkers.len() - 1;
        }
        if let Err(error) = candidate.validate() {
            form.error = Some(error);
            return PanelAction::None;
        }
        self.profile = candidate;
        self.mode = Mode::List;
        PanelAction::Saved(self.profile.clone())
    }

    fn hints(&self) -> Vec<(&'static str, &'static str, Option<MouseTarget>)> {
        match self.mode {
            Mode::List => vec![
                ("↑↓", "navigate", None),
                ("a", "add", Some(MouseTarget::Add)),
                ("Enter/e", "edit", Some(MouseTarget::Edit)),
                ("d", "delete", Some(MouseTarget::Delete)),
                ("q/Esc", "close", Some(MouseTarget::Close)),
            ],
            Mode::ConfirmDelete(_) => vec![
                ("y", "yes", Some(MouseTarget::ConfirmDelete)),
                ("n/Esc", "cancel", Some(MouseTarget::Cancel)),
            ],
            Mode::Form(_) => vec![
                ("Tab/↑↓", "field", None),
                ("Enter", "save", Some(MouseTarget::Save)),
                ("Esc", "cancel", Some(MouseTarget::Cancel)),
            ],
        }
    }

    fn modal(&self) -> Modal {
        let modal = Modal::new("Diagnostics")
            .subtitle(format!("{} checkers", self.profile.checkers.len()))
            .close_hint(if matches!(self.mode, Mode::List) {
                "Esc close"
            } else {
                "Esc cancel"
            })
            .hints(
                self.hints()
                    .into_iter()
                    .map(|(key, action, _)| (key, action)),
            );
        if matches!(self.mode, Mode::ConfirmDelete(_)) {
            modal.notice(Line::from("Delete checker?"))
        } else if let Mode::Form(form) = &self.mode {
            match &form.error {
                Some(error) => modal.notice(Line::styled(
                    error.clone(),
                    Style::default().fg(palette::RED),
                )),
                None => modal,
            }
        } else {
            modal
        }
    }

    fn panel_chunks(&self, area: Rect) -> [Rect; 3] {
        let layout = self.modal().layout(area);
        [layout.header, layout.body, layout.footer]
    }

    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer) {
        let layout = self.modal().render(area, buf);
        let chunks = [layout.header, layout.body, layout.footer];

        match &self.mode {
            Mode::List | Mode::ConfirmDelete(_) => {
                let items = self
                    .profile
                    .checkers
                    .iter()
                    .enumerate()
                    .map(|(index, checker)| {
                        let kind = match checker.kind {
                            CheckerKind::Command => "command",
                            CheckerKind::Lsp => "lsp",
                        };
                        let lint = if checker.lint { "  lint" } else { "" };
                        let item = ListItem::new(vec![
                            Line::from(vec![
                                Span::styled(
                                    &checker.name,
                                    Style::default().fg(palette::TEXT).bold(),
                                ),
                                Span::styled(
                                    format!("  {kind}"),
                                    Style::default().fg(palette::CYAN),
                                ),
                                Span::styled(lint, Style::default().fg(palette::PURPLE)),
                            ]),
                            Line::from(vec![
                                Span::styled("  ", Style::default()),
                                Span::styled(&checker.command, Style::default().fg(palette::MUTED)),
                                Span::styled(
                                    format!("  · {}", checker.parser),
                                    Style::default().fg(palette::FAINT),
                                ),
                            ]),
                        ]);
                        if let Some(style) = self.mouse_style(MouseTarget::Checker(index)) {
                            item.style(style)
                        } else {
                            item
                        }
                    });
                let list = List::new(items)
                    .block(
                        Block::default()
                            .borders(Borders::NONE)
                            .border_style(Style::default().fg(role::BORDER))
                            .title(" .programmer/diagnostics.toml "),
                    )
                    .highlight_style(selected_style())
                    .highlight_symbol(LIST_MARKER);
                let mut state = ListState::default()
                    .with_selected((!self.profile.checkers.is_empty()).then_some(self.selected));
                ratatui::widgets::StatefulWidget::render(list, chunks[1], buf, &mut state);
                self.list_offset.set(state.offset());
            }
            Mode::Form(form) => {
                let lines = LABELS
                    .iter()
                    .enumerate()
                    .map(|(index, label)| {
                        let line = form_row(label, &form.fields[index], index == form.focus, 26);
                        if let Some(style) = self.mouse_style(MouseTarget::FormField(index)) {
                            line.style(style)
                        } else {
                            line
                        }
                    })
                    .collect::<Vec<_>>();
                Paragraph::new(lines)
                    .block(
                        Block::default()
                            .borders(Borders::NONE)
                            .border_style(Style::default().fg(role::FOCUS))
                            .title_style(Style::default().fg(role::FOCUS).bold())
                            .title(if form.original.is_some() {
                                " Edit checker "
                            } else {
                                " Add checker "
                            }),
                    )
                    .render(chunks[1], buf);
            }
        }
    }
}

fn checker_fields(checker: &Checker) -> [String; 7] {
    [
        checker.name.clone(),
        match checker.kind {
            CheckerKind::Command => "command",
            CheckerKind::Lsp => "lsp",
        }
        .to_string(),
        checker.command.clone(),
        checker.parser.clone(),
        checker.pattern.clone().unwrap_or_default(),
        checker.run_on.join(", "),
        checker.lint.to_string(),
    ]
}

fn checker_from_fields(fields: &[String; 7]) -> Result<Checker, String> {
    let name = fields[0].trim();
    if name.is_empty() {
        return Err("name is required".to_string());
    }
    let kind = match fields[1].trim().to_ascii_lowercase().as_str() {
        "command" => CheckerKind::Command,
        "lsp" => CheckerKind::Lsp,
        _ => return Err("kind must be command or lsp".to_string()),
    };
    let lint = fields[6]
        .trim()
        .parse::<bool>()
        .map_err(|_| "lint must be true or false".to_string())?;
    Ok(Checker {
        name: name.to_string(),
        kind,
        command: fields[2].trim().to_string(),
        parser: fields[3].trim().to_string(),
        pattern: (!fields[4].trim().is_empty()).then(|| fields[4].trim().to_string()),
        run_on: fields[5]
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect(),
        lint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn checker(name: &str) -> Checker {
        Checker {
            name: name.to_string(),
            kind: CheckerKind::Command,
            command: "cargo check".to_string(),
            parser: "gnu".to_string(),
            pattern: None,
            run_on: Vec::new(),
            lint: false,
        }
    }

    fn panel_with_checkers(count: usize) -> DiagnosticsPanel {
        DiagnosticsPanel {
            profile: DiagnosticsProfile {
                checkers: (0..count)
                    .map(|index| checker(&format!("checker-{index}")))
                    .collect(),
            },
            selected: 0,
            mode: Mode::List,
            mouse_hover: None,
            mouse_pressed: None,
            interaction_animation: InteractionAnimation::default(),
            list_offset: Cell::new(0),
        }
    }

    #[test]
    fn renders_modal_title_selection_and_original_hints() {
        use ratatui::{buffer::Buffer, layout::Rect};
        let mut panel = panel_with_checkers(1);
        let area = Rect::new(0, 0, 140, 30);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let text = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for expected in [
            "Diagnostics",
            "checkers",
            "›",
            "↑↓ navigate",
            "a add",
            "Enter/e edit",
            "d delete",
            "q/Esc close",
            ".programmer/diagnostics.toml",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        panel.mode = Mode::ConfirmDelete(0);
        panel.render(area, &mut buffer);
        let text = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for expected in ["Delete checker?", "y yes", "n/Esc cancel"] {
            assert!(text.contains(expected));
        }
        panel.mode = Mode::Form(Box::default());
        panel.render(area, &mut buffer);
        let text = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for expected in ["Add checker", "Tab/↑↓ field", "Enter save", "Esc cancel"] {
            assert!(text.contains(expected));
        }
    }

    #[test]
    fn mouse_requires_matching_release_and_scopes_wheel_to_list() {
        let area = Rect::new(0, 0, 80, 10);
        let chunks = panel_with_checkers(1).panel_chunks(area);
        let list = Block::default().title(" ").inner(chunks[1]);
        let mut panel = panel_with_checkers(3);

        assert_eq!(
            panel.handle_mouse(mouse(MouseEventKind::ScrollDown, 0, 0), area),
            PanelAction::None
        );
        assert_eq!(panel.selected, 0);
        assert_eq!(
            panel.handle_mouse(mouse(MouseEventKind::ScrollDown, list.x, list.y), area),
            PanelAction::None
        );
        assert_eq!(panel.selected, 1);

        let footer = chunks[2];
        let add_x = panel.modal().hint_areas(area)[1].x;
        let edit_x = panel.modal().hint_areas(area)[2].x;
        assert_eq!(
            panel.handle_mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), add_x, footer.y),
                area
            ),
            PanelAction::None
        );
        assert_eq!(
            panel.handle_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), edit_x, footer.y),
                area
            ),
            PanelAction::None
        );
        assert!(matches!(panel.mode, Mode::List));
    }

    #[test]
    fn mouse_delete_only_confirms_on_matching_button_release() {
        let area = Rect::new(0, 0, 100, 12);
        let chunks = panel_with_checkers(1).panel_chunks(area);
        let footer = chunks[2];
        let delete_x = panel_with_checkers(1).modal().hint_areas(area)[3].x;
        let mut panel = panel_with_checkers(1);

        panel.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), delete_x, footer.y),
            area,
        );
        assert_eq!(
            panel.handle_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), delete_x, footer.y),
                area
            ),
            PanelAction::None
        );
        assert!(matches!(panel.mode, Mode::ConfirmDelete(0)));

        let footer = panel.modal().layout(area).footer;
        let yes_x = footer.x;
        let cancel_x = panel.modal().hint_areas(area)[1].x;
        panel.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), yes_x, footer.y),
            area,
        );
        assert_eq!(
            panel.handle_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), cancel_x, footer.y),
                area
            ),
            PanelAction::None
        );
        assert_eq!(panel.profile.checkers.len(), 1);
        assert!(matches!(panel.mode, Mode::ConfirmDelete(0)));

        panel.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), yes_x, footer.y),
            area,
        );
        assert!(matches!(
            panel.handle_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), yes_x, footer.y),
                area
            ),
            PanelAction::Saved(_)
        ));
        assert!(panel.profile.checkers.is_empty());
    }

    #[test]
    fn form_notice_and_pointer_rows_share_modal_layout() {
        let mut panel = panel_with_checkers(1);
        panel.mode = Mode::Form(Box::new(Form {
            error: Some("invalid checker".into()),
            ..Form::default()
        }));
        let area = Rect::new(3, 2, 100, 25);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let layout = panel.modal().layout(area);
        let notice = layout.notice.unwrap();
        let text: String = (notice.x..notice.right())
            .map(|x| buffer[(x, notice.y)].symbol())
            .collect();
        assert!(text.contains("invalid checker"));
        let content = Block::default().title(" ").inner(layout.body);
        assert_eq!(buffer[(content.x, content.y)].symbol(), "›");
        for index in 0..LABELS.len() {
            assert_eq!(
                panel.mouse_target(content.x, content.y + index as u16, area),
                Some(MouseTarget::FormField(index))
            );
        }
        for (rectangle, (_, _, target)) in panel
            .modal()
            .hint_areas(area)
            .into_iter()
            .zip(panel.hints())
        {
            assert_eq!(panel.mouse_target(rectangle.x, rectangle.y, area), target);
        }
    }

    #[test]
    fn scrolled_checker_pointer_matches_rendered_rows() {
        let mut panel = panel_with_checkers(30);
        panel.selected = 29;
        for area in [Rect::new(0, 0, 100, 20), Rect::new(3, 2, 65, 19)] {
            let mut buffer = Buffer::empty(area);
            panel.render(area, &mut buffer);
            let content = Block::default()
                .title(" ")
                .inner(panel.modal().layout(area).body);
            assert!(panel.list_offset.get() > 0);
            for row in (0..content.height).step_by(2) {
                let index = panel.list_offset.get() + usize::from(row / 2);
                if index >= panel.profile.checkers.len() {
                    break;
                }
                assert_eq!(
                    panel.mouse_target(content.x, content.y + row, area),
                    Some(MouseTarget::Checker(index))
                );
                let text: String = (content.x..content.right())
                    .map(|x| buffer[(x, content.y + row)].symbol())
                    .collect();
                assert!(text.contains(&panel.profile.checkers[index].name), "{text}");
            }
        }
    }

    #[test]
    fn fields_parse_command_checker() {
        let fields = [
            "cargo".into(),
            "command".into(),
            "cargo check --message-format=json".into(),
            "rustc-json".into(),
            String::new(),
            "*.rs, Cargo.toml".into(),
            "false".into(),
        ];
        let checker = checker_from_fields(&fields).unwrap();
        assert_eq!(checker.run_on, ["*.rs", "Cargo.toml"]);
        assert_eq!(checker.kind, CheckerKind::Command);
    }
}
