//! Searchable model picker. Selection is returned to the app's `/model` handler.

use super::modal::{LIST_MARKER, Modal, filter_line, marker_style, selected_style};
use super::panel_search::{PanelSearch, SearchKey};
use crate::providers::{ProviderManager, ProviderModelState};
use crate::ui::interaction::InteractionAnimation;
use crate::ui::markdown_theme::palette;
use crate::ui::theme::role;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use std::cell::{Cell, RefCell};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ModelAction {
    None,
    Close,
    Select(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseTarget {
    Model(usize),
    Switch,
    Close,
}

#[derive(Debug)]
pub(crate) struct ModelPanel {
    models: Vec<String>,
    current: String,
    notice: Option<String>,
    search: PanelSearch,
    selected: usize,
    hit_regions: RefCell<Vec<(Rect, MouseTarget)>>,
    scroll_area: Cell<Option<Rect>>,
    hovered: Cell<Option<MouseTarget>>,
    pressed: Cell<Option<MouseTarget>>,
    interaction_animation: InteractionAnimation,
}

impl ModelPanel {
    pub(crate) fn new(manager: &ProviderManager, current: &str) -> Self {
        let mut panel = Self {
            models: Vec::new(),
            current: current.to_owned(),
            notice: None,
            search: PanelSearch::default(),
            selected: 0,
            hit_regions: RefCell::default(),
            scroll_area: Cell::new(None),
            hovered: Cell::new(None),
            pressed: Cell::new(None),
            interaction_animation: InteractionAnimation::default(),
        };
        panel.search.focus();
        panel.refresh(manager);
        panel.selected = panel
            .models
            .iter()
            .position(|model| model == current)
            .unwrap_or(0);
        panel
    }

    /// Keep discovery results live without moving an already highlighted model.
    pub(crate) fn refresh(&mut self, manager: &ProviderManager) {
        let selected = self
            .filtered()
            .get(self.selected)
            .map(|model| (*model).clone());
        self.models = manager
            .provider_names()
            .into_iter()
            .flat_map(|provider| {
                manager
                    .models_for(provider)
                    .into_iter()
                    .map(move |model| format!("{provider}/{model}"))
            })
            .collect();
        self.models.sort();
        self.models.dedup();
        let failed: Vec<_> = manager
            .model_statuses()
            .iter()
            .filter(|status| status.state == ProviderModelState::Failed)
            .map(|status| status.name.as_str())
            .collect();
        let refreshing = manager
            .model_statuses()
            .iter()
            .any(|status| status.state == ProviderModelState::Refreshing);
        self.notice = if !failed.is_empty() {
            Some(format!(
                "Model discovery failed for {} providers: {} — other available models remain selectable",
                failed.len(),
                failed.join(", ")
            ))
        } else if refreshing {
            Some("Discovering models… available models remain selectable".into())
        } else {
            None
        };
        let filtered = self.filtered();
        self.selected = selected
            .and_then(|selected| filtered.iter().position(|model| **model == selected))
            .unwrap_or(self.selected.min(filtered.len().saturating_sub(1)));
    }

    fn filtered(&self) -> Vec<&String> {
        self.models
            .iter()
            .filter(|model| self.search.matches(&[model]))
            .collect()
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ModelAction {
        // Unlike a management panel, Enter accepts immediately and Esc always
        // dismisses: neither requires leaving search mode first.
        match key.code {
            KeyCode::Esc => return ModelAction::Close,
            KeyCode::Enter => {
                return self
                    .filtered()
                    .get(self.selected)
                    .map(|model| ModelAction::Select((*model).clone()))
                    .unwrap_or(ModelAction::None);
            }
            _ => {}
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return ModelAction::None;
        }
        if let SearchKey::Consumed { changed } = self.search.handle_key(key) {
            if changed {
                self.selected = 0;
            }
            return ModelAction::None;
        }
        let last = self.filtered().len().saturating_sub(1);
        match key.code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = self.selected.saturating_add(1).min(last),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = last,
            _ => {}
        }
        ModelAction::None
    }

    pub(crate) fn handle_mouse(&mut self, mouse: MouseEvent) -> ModelAction {
        let target = self
            .hit_regions
            .borrow()
            .iter()
            .find(|(area, _)| area.contains((mouse.column, mouse.row).into()))
            .map(|(_, target)| *target);
        match mouse.kind {
            MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left) => {
                self.set_mouse_hover(target);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.set_mouse_hover(target);
                self.pressed.set(target);
                self.select_mouse_target(target);
                self.interaction_animation.cancel();
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.set_mouse_hover(target);
                if let Some(target) = self
                    .pressed
                    .replace(None)
                    .filter(|pressed| Some(*pressed) == target)
                {
                    self.interaction_animation.restart();
                    self.select_mouse_target(Some(target));
                    let code = match target {
                        MouseTarget::Model(_) | MouseTarget::Switch => KeyCode::Enter,
                        MouseTarget::Close => KeyCode::Esc,
                    };
                    return self.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self
                    .scroll_area
                    .get()
                    .is_some_and(|area| area.contains((mouse.column, mouse.row).into())) =>
            {
                let code = if mouse.kind == MouseEventKind::ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                };
                return self.handle_key(KeyEvent::new(code, mouse.modifiers));
            }
            _ => {}
        }
        ModelAction::None
    }

    fn select_mouse_target(&mut self, target: Option<MouseTarget>) {
        if let Some(MouseTarget::Model(index)) = target {
            self.selected = index;
        }
    }

    fn set_mouse_hover(&mut self, target: Option<MouseTarget>) {
        if self.hovered.get() != target {
            self.hovered.set(target);
            if target.is_some() {
                self.interaction_animation.restart();
            } else {
                self.interaction_animation.cancel();
            }
        }
    }

    pub(crate) fn interaction_animation_active(&self) -> bool {
        self.interaction_animation.active()
    }

    pub(crate) fn cancel_pointer_gesture(&mut self) {
        self.hovered.set(None);
        self.pressed.set(None);
        self.interaction_animation.cancel();
    }

    fn paint_mouse_feedback(&self, buffer: &mut Buffer) {
        let Some(target) = self.hovered.get() else {
            return;
        };
        let hits = self.hit_regions.borrow();
        let Some((area, _)) = hits.iter().find(|(_, candidate)| *candidate == target) else {
            return;
        };
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                if let Some(cell) = buffer.cell_mut((x, y)) {
                    if self.pressed.get() == Some(target) {
                        cell.set_bg(role::INTERACTION_PRESSED_BG);
                        cell.set_fg(role::SELECTION_TEXT);
                    } else {
                        cell.set_bg(self.interaction_animation.hover_background());
                    }
                }
            }
        }
    }

    pub(crate) fn handle_paste(&mut self, text: &str) {
        for character in text.chars().filter(|character| !character.is_control()) {
            self.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
    }

    pub(crate) fn render(&self, area: Rect, buffer: &mut Buffer) {
        self.hit_regions.borrow_mut().clear();
        self.scroll_area.set(None);
        let filtered = self.filtered();
        let mut modal = Modal::new("Models")
            .subtitle(format!(
                "{} available · current: {}",
                self.models.len(),
                self.current
            ))
            .hints([
                ("Type", "filter"),
                ("↑/↓", "select"),
                ("Enter", "switch"),
                ("Esc", "close"),
            ]);
        if let Some(notice) = &self.notice {
            modal = modal.notice(Line::styled(
                format!("! {notice}"),
                Style::default().fg(palette::YELLOW),
            ));
        }
        let body = modal.render(area, buffer).body.intersection(area);
        self.hit_regions.borrow_mut().extend(
            modal
                .hint_areas(area)
                .into_iter()
                .zip([
                    None,
                    None,
                    Some(MouseTarget::Switch),
                    Some(MouseTarget::Close),
                ])
                .filter_map(|(hit, target)| target.map(|target| (hit.intersection(area), target))),
        );
        if body.height == 0 {
            self.paint_mouse_feedback(buffer);
            return;
        }
        Paragraph::new(filter_line(
            self.search.query(),
            filtered.len(),
            self.models.len(),
        ))
        .render(Rect { height: 1, ..body }, buffer);
        let list = Rect {
            y: body.y + 1,
            height: body.height.saturating_sub(1),
            ..body
        };
        self.scroll_area.set(Some(list));
        if filtered.is_empty() {
            let message = if self.models.is_empty() {
                "No models available. Use /providers manage to configure providers."
            } else {
                "No matching models"
            };
            Paragraph::new(message).render(list, buffer);
            self.paint_mouse_feedback(buffer);
            return;
        }
        let offset = self
            .selected
            .saturating_sub(usize::from(list.height).saturating_sub(1));
        let lines: Vec<_> = filtered
            .iter()
            .enumerate()
            .skip(offset)
            .take(usize::from(list.height))
            .map(|(index, model)| {
                self.hit_regions.borrow_mut().push((
                    Rect {
                        y: list.y + (index - offset) as u16,
                        height: 1,
                        ..list
                    },
                    MouseTarget::Model(index),
                ));
                let selected = index == self.selected;
                let mut line = Line::from(vec![
                    Span::styled(if selected { LIST_MARKER } else { "  " }, marker_style()),
                    Span::raw((*model).clone()),
                    Span::styled(
                        if **model == self.current {
                            "  current"
                        } else {
                            ""
                        },
                        Style::default().fg(palette::BLUE),
                    ),
                ]);
                if selected {
                    line = line.style(selected_style());
                }
                line
            })
            .collect();
        Paragraph::new(lines).render(list, buffer);
        self.paint_mouse_feedback(buffer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel() -> ModelPanel {
        let mut search = PanelSearch::default();
        search.focus();
        ModelPanel {
            models: vec!["alpha/first".into(), "beta/second".into()],
            current: "beta/second".into(),
            notice: Some("Model discovery failed: offline".into()),
            search,
            selected: 1,
            hit_regions: RefCell::default(),
            scroll_area: Cell::new(None),
            hovered: Cell::new(None),
            pressed: Cell::new(None),
            interaction_animation: InteractionAnimation::default(),
        }
    }

    fn press(panel: &mut ModelPanel, code: KeyCode) -> ModelAction {
        panel.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn render(panel: &ModelPanel) -> Buffer {
        let area = Rect::new(0, 0, 100, 25);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        buffer
    }

    fn pointer(panel: &mut ModelPanel, target: MouseTarget, kind: MouseEventKind) -> ModelAction {
        let area = panel
            .hit_regions
            .borrow()
            .iter()
            .find(|(_, candidate)| *candidate == target)
            .unwrap()
            .0;
        panel.handle_mouse(MouseEvent {
            kind,
            column: area.x,
            row: area.y,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn pointer_feedback_and_activation_match_provider_list() {
        let mut panel = panel();
        let before = render(&panel);
        pointer(&mut panel, MouseTarget::Model(0), MouseEventKind::Moved);
        let after = render(&panel);
        let hits = panel.hit_regions.borrow().clone();
        let first = hits
            .iter()
            .find(|(_, target)| *target == MouseTarget::Model(0))
            .unwrap()
            .0;
        let second = hits
            .iter()
            .find(|(_, target)| *target == MouseTarget::Model(1))
            .unwrap()
            .0;
        assert_ne!(before[(first.x, first.y)].bg, after[(first.x, first.y)].bg);
        assert_eq!(before[(second.x, second.y)], after[(second.x, second.y)]);
        assert!(panel.interaction_animation_active());
        assert_eq!(
            pointer(
                &mut panel,
                MouseTarget::Model(0),
                MouseEventKind::Down(MouseButton::Left)
            ),
            ModelAction::None
        );
        assert_eq!(panel.selected, 0);
        let pressed = render(&panel);
        assert_eq!(pressed[(first.x, first.y)].bg, role::INTERACTION_PRESSED_BG);
        assert_eq!(
            pointer(
                &mut panel,
                MouseTarget::Model(1),
                MouseEventKind::Up(MouseButton::Left)
            ),
            ModelAction::None
        );
        pointer(
            &mut panel,
            MouseTarget::Model(0),
            MouseEventKind::Down(MouseButton::Left),
        );
        assert_eq!(
            pointer(
                &mut panel,
                MouseTarget::Model(0),
                MouseEventKind::Up(MouseButton::Left)
            ),
            ModelAction::Select("alpha/first".into())
        );
    }

    #[test]
    fn pointer_scroll_filter_footer_and_cancel() {
        let mut panel = panel();
        render(&panel);
        pointer(&mut panel, MouseTarget::Model(0), MouseEventKind::ScrollUp);
        assert_eq!(panel.selected, 0);
        pointer(
            &mut panel,
            MouseTarget::Model(0),
            MouseEventKind::ScrollDown,
        );
        assert_eq!(panel.selected, 1);
        panel.handle_paste("beta");
        render(&panel);
        pointer(
            &mut panel,
            MouseTarget::Model(0),
            MouseEventKind::Down(MouseButton::Left),
        );
        assert_eq!(
            pointer(
                &mut panel,
                MouseTarget::Model(0),
                MouseEventKind::Up(MouseButton::Left)
            ),
            ModelAction::Select("beta/second".into())
        );
        pointer(
            &mut panel,
            MouseTarget::Switch,
            MouseEventKind::Down(MouseButton::Left),
        );
        assert_eq!(
            pointer(
                &mut panel,
                MouseTarget::Switch,
                MouseEventKind::Up(MouseButton::Left)
            ),
            ModelAction::Select("beta/second".into())
        );
        pointer(
            &mut panel,
            MouseTarget::Close,
            MouseEventKind::Down(MouseButton::Left),
        );
        panel.cancel_pointer_gesture();
        assert_eq!(
            pointer(
                &mut panel,
                MouseTarget::Close,
                MouseEventKind::Up(MouseButton::Left)
            ),
            ModelAction::None
        );
        pointer(
            &mut panel,
            MouseTarget::Close,
            MouseEventKind::Down(MouseButton::Left),
        );
        assert_eq!(
            pointer(
                &mut panel,
                MouseTarget::Close,
                MouseEventKind::Up(MouseButton::Left)
            ),
            ModelAction::Close
        );
    }

    #[test]
    fn pointer_hits_follow_scrolled_rows() {
        let mut panel = panel();
        panel.models = (0..40)
            .map(|index| format!("provider/model-{index:02}"))
            .collect();
        panel.selected = 39;
        render(&panel);
        let target = panel
            .hit_regions
            .borrow()
            .iter()
            .find_map(|(_, target)| match target {
                MouseTarget::Model(index) => Some(*index),
                _ => None,
            })
            .unwrap();
        assert!(target > 0);
        pointer(
            &mut panel,
            MouseTarget::Model(target),
            MouseEventKind::Down(MouseButton::Left),
        );
        assert_eq!(
            pointer(
                &mut panel,
                MouseTarget::Model(target),
                MouseEventKind::Up(MouseButton::Left)
            ),
            ModelAction::Select(format!("provider/model-{target:02}"))
        );
    }

    #[test]
    fn typing_filters_and_enter_accepts_without_leaving_search() {
        let mut panel = panel();
        press(&mut panel, KeyCode::Char('A'));
        panel.handle_paste("LPHA");
        assert_eq!(panel.filtered(), vec!["alpha/first"]);
        assert_eq!(
            press(&mut panel, KeyCode::Enter),
            ModelAction::Select("alpha/first".into())
        );
        assert_eq!(press(&mut panel, KeyCode::Esc), ModelAction::Close);
    }

    #[test]
    fn partial_discovery_failure_keeps_other_providers_selectable() {
        use crate::config::programmer_config::{ProgrammerConfig, ProviderConfig};
        use std::collections::HashMap;

        let mut configuration = ProgrammerConfig::default();
        for name in ["available", "offline"] {
            configuration.providers.insert(
                name.into(),
                ProviderConfig {
                    base_url: "http://127.0.0.1:1/v1".into(),
                    api_key: String::new(),
                    models: Some(vec!["first".into()]),
                    default_model: None,
                },
            );
        }
        let mut manager = ProviderManager::from_config(&configuration);
        let requested = vec!["offline".into()];
        let generation = manager.begin_model_refresh(&requested);
        manager.finish_model_refresh(
            &requested,
            generation,
            HashMap::new(),
            HashMap::from([("offline".into(), "unavailable".into())]),
        );
        let mut panel = ModelPanel::new(&manager, "available/first");
        assert!(
            panel
                .notice
                .as_deref()
                .unwrap()
                .contains("1 providers: offline")
        );
        assert_eq!(
            press(&mut panel, KeyCode::Enter),
            ModelAction::Select("available/first".into())
        );
        let area = Rect::new(0, 0, 140, 30);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("! Model discovery failed for 1 providers: offline"));
    }

    #[test]
    fn navigation_and_empty_results_are_bounded() {
        let mut panel = panel();
        press(&mut panel, KeyCode::Up);
        assert_eq!(
            press(&mut panel, KeyCode::Enter),
            ModelAction::Select("alpha/first".into())
        );
        press(&mut panel, KeyCode::Down);
        press(&mut panel, KeyCode::Down);
        assert_eq!(
            press(&mut panel, KeyCode::Enter),
            ModelAction::Select("beta/second".into())
        );
        panel.handle_paste("missing");
        press(&mut panel, KeyCode::Down);
        assert_eq!(press(&mut panel, KeyCode::Enter), ModelAction::None);
        press(&mut panel, KeyCode::Backspace);
        assert_eq!(panel.selected, 0);
    }

    #[test]
    fn rendering_shows_current_and_partial_failure_and_handles_small_areas() {
        let panel = panel();
        let area = Rect::new(0, 0, 100, 25);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("  current"));
        assert!(text.contains("Models"));
        assert!(text.contains(LIST_MARKER));
        for key in ["Type", "↑/↓", "Enter", "Esc"] {
            assert!(text.contains(key), "missing hint: {key}");
        }
        assert!(text.contains("Model discovery failed: offline"));
        for width in 0..15 {
            for height in 0..10 {
                let area = Rect::new(0, 0, width, height);
                panel.render(area, &mut Buffer::empty(area));
            }
        }
    }
}
