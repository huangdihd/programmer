//! Searchable model picker. Selection is returned to the app's `/model` handler.

use super::modal::{LIST_MARKER, Modal, filter_line, marker_style, selected_style};
use super::panel_search::{PanelSearch, SearchKey};
use crate::providers::{ProviderManager, ProviderModelState};
use crate::ui::markdown_theme::palette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ModelAction {
    None,
    Close,
    Select(String),
}

#[derive(Debug)]
pub(crate) struct ModelPanel {
    models: Vec<String>,
    current: String,
    notice: Option<String>,
    search: PanelSearch,
    selected: usize,
}

impl ModelPanel {
    pub(crate) fn new(manager: &ProviderManager, current: &str) -> Self {
        let mut panel = Self {
            models: Vec::new(),
            current: current.to_owned(),
            notice: None,
            search: PanelSearch::default(),
            selected: 0,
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

    pub(crate) fn handle_paste(&mut self, text: &str) {
        for character in text.chars().filter(|character| !character.is_control()) {
            self.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
    }

    pub(crate) fn render(&self, area: Rect, buffer: &mut Buffer) {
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
        if body.height == 0 {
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
        if filtered.is_empty() {
            let message = if self.models.is_empty() {
                "No models available. Use /providers manage to configure providers."
            } else {
                "No matching models"
            };
            Paragraph::new(message).render(list, buffer);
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
        }
    }

    fn press(panel: &mut ModelPanel, code: KeyCode) -> ModelAction {
        panel.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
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
