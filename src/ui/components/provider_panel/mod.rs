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

//! Full-screen provider management panel.
//!
//! Opened with `--providers` on the command line or `/providers manage` inside
//! the app. Lets the user add, edit, and delete providers and pick the default
//! one. Every change is reported to the caller via [`PanelAction::Saved`] so
//! the app can persist the config and rebuild the provider manager.

use crate::config::programmer_config::{ProgrammerConfig, ProviderConfig};
use crate::providers::ProviderManager;
use crate::ui::components::completion_popup::CompletionPopup;
use crate::ui::components::modal::{LIST_MARKER, Modal, form_row, selected_style};
use crate::ui::components::panel_search::{PanelSearch, SearchKey};
use crate::ui::interaction::InteractionAnimation;
use crate::ui::markdown_theme::palette;
use crate::ui::theme::role;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Widget};
use std::cell::{Cell, RefCell};

/// What the app should do after the panel handled a key.
#[derive(Debug, PartialEq)]
pub enum PanelAction {
    /// Nothing to do; the panel only updated its own state.
    None,
    /// Close the panel.
    Close,
    /// The config was modified: persist it and rebuild the provider manager.
    Saved,
    /// Re-fetch auto-discovered model lists without changing config.
    RefreshModels,
}

/// Editable fields of the add/edit form, in focus order.
const FORM_LABELS: [&str; 4] = ["name", "base_url", "api_key", "default_model"];

#[derive(Debug, Clone)]
struct ModelCompletion {
    /// Matching model names.
    candidates: Vec<String>,
    /// Highlighted index.
    selected: usize,
    /// Scroll offset for the popup (items scrolled off the top).
    scroll_offset: usize,
}

#[derive(Debug, Default)]
struct Form {
    /// `Some(original_name)` when editing an existing provider.
    original: Option<String>,
    /// name, base_url, api_key, default_model.
    fields: [String; 4],
    focus: usize,
    error: Option<String>,
    /// Completion popup state for the default_model field.
    completion: Option<ModelCompletion>,
}

#[derive(Debug)]
struct GlobalForm {
    fields: [String; 3],
    focus: usize,
    error: Option<String>,
}

#[derive(Debug)]
enum Mode {
    List,
    ConfirmDelete(String),
    Form(Form),
    /// Scrollable model list of one provider; Enter picks the default model.
    Models {
        provider: String,
        filter: String,
        selected: usize,
    },
    RoleMenu {
        provider: String,
        model: String,
        selected: usize,
    },
    GlobalSettings(GlobalForm),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseTarget {
    Provider(usize),
    Add,
    Edit,
    Models,
    Refresh,
    GlobalSettings,
    Search,
    Delete,
    Close,
    ConfirmDelete(bool),
    FormField(usize),
    FormSave,
    FormCancel,
    Completion(usize),
    Model(usize),
    Role(usize),
    GlobalField(usize),
    GlobalSave,
    GlobalCancel,
}

type ModalHint = (&'static str, &'static str, Option<MouseTarget>);

#[derive(Debug, Clone, Copy)]
struct HitRegion {
    area: Rect,
    target: MouseTarget,
}

#[derive(Debug)]
pub struct ProviderPanel {
    mode: Mode,
    selected: usize,
    search: PanelSearch,
    hit_regions: RefCell<Vec<HitRegion>>,
    scroll_area: Cell<Option<Rect>>,
    hovered: Cell<Option<MouseTarget>>,
    pressed: Cell<Option<MouseTarget>>,
    interaction_animation: InteractionAnimation,
}

fn rename_global_model_provider(value: &mut Option<String>, old: &str, new: &str) {
    if let Some(model) = value
        && let Some((provider, name)) = model.split_once('/')
        && provider == old
    {
        *model = format!("{new}/{name}");
    }
}

impl ProviderPanel {
    pub fn new() -> Self {
        ProviderPanel {
            mode: Mode::List,
            selected: 0,
            search: PanelSearch::default(),
            hit_regions: RefCell::new(Vec::new()),
            scroll_area: Cell::new(None),
            hovered: Cell::new(None),
            pressed: Cell::new(None),
            interaction_animation: InteractionAnimation::default(),
        }
    }

    /// Provider names in a stable display order.
    fn sorted_names(config: &ProgrammerConfig) -> Vec<String> {
        let mut names: Vec<String> = config.providers.keys().cloned().collect();
        names.sort();
        names
    }

    /// Provider names passing the current search filter (name or base_url).
    fn filtered_names(&self, config: &ProgrammerConfig) -> Vec<String> {
        Self::sorted_names(config)
            .into_iter()
            .filter(|name| {
                let base_url = config
                    .providers
                    .get(name)
                    .map(|p| p.base_url.clone())
                    .unwrap_or_default();
                self.search.matches(&[name.as_str(), base_url.as_str()])
            })
            .collect()
    }

    /// Handle a key event, possibly mutating `config`.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        config: &mut ProgrammerConfig,
        pm: &ProviderManager,
    ) -> PanelAction {
        match &mut self.mode {
            Mode::List => self.handle_list_key(key, config, pm),
            Mode::ConfirmDelete(_) => self.handle_confirm_key(key, config),
            Mode::Form(_) => self.handle_form_key(key, config, pm),
            Mode::Models { .. } => self.handle_models_key(key, config, pm),
            Mode::RoleMenu { .. } => self.handle_role_key(key, config),
            Mode::GlobalSettings(_) => self.handle_global_settings_key(key, config),
        }
    }

    /// Append pasted text to the focused form field (e.g. pasting an API key).
    pub fn handle_paste(&mut self, data: &str) {
        if let Mode::Form(form) = &mut self.mode {
            // Config values are single-line; strip newlines from the paste.
            let clean: String = data.chars().filter(|c| *c != '\n' && *c != '\r').collect();
            form.fields[form.focus].push_str(&clean);
        }
    }

    /// Handle a pointer event using hit regions from the most recent render.
    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        config: &mut ProgrammerConfig,
        pm: &ProviderManager,
    ) -> PanelAction {
        let target = self
            .hit_regions
            .borrow()
            .iter()
            .find(|hit| hit.area.contains((mouse.column, mouse.row).into()))
            .map(|hit| hit.target);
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
                let activate = self
                    .pressed
                    .replace(None)
                    .filter(|pressed| Some(*pressed) == target);
                if let Some(target) = activate {
                    self.interaction_animation.restart();
                    return self.activate_mouse_target(target, config, pm);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let code = if mouse.kind == MouseEventKind::ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                };
                let over_list = self
                    .scroll_area
                    .get()
                    .is_some_and(|area| area.contains((mouse.column, mouse.row).into()))
                    || matches!(target, Some(MouseTarget::Completion(_)));
                if over_list {
                    return self.handle_key(KeyEvent::new(code, mouse.modifiers), config, pm);
                }
            }
            _ => {}
        }
        PanelAction::None
    }

    /// Whether pointer feedback still needs animation frames.
    pub fn interaction_animation_active(&self) -> bool {
        self.interaction_animation.active()
    }

    pub(crate) fn cancel_pointer_gesture(&mut self) {
        self.hovered.set(None);
        self.pressed.set(None);
        self.interaction_animation.cancel();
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

    fn select_mouse_target(&mut self, target: Option<MouseTarget>) {
        match target {
            Some(MouseTarget::Provider(index)) => self.selected = index,
            Some(MouseTarget::Model(index)) => {
                if let Mode::Models { selected, .. } = &mut self.mode {
                    *selected = index;
                }
            }
            Some(MouseTarget::Role(index)) => {
                if let Mode::RoleMenu { selected, .. } = &mut self.mode {
                    *selected = index;
                }
            }
            Some(MouseTarget::FormField(index)) => {
                if let Mode::Form(form) = &mut self.mode {
                    form.focus = index;
                    form.completion = None;
                }
            }
            Some(MouseTarget::GlobalField(index)) => {
                if let Mode::GlobalSettings(form) = &mut self.mode {
                    form.focus = index;
                }
            }
            Some(MouseTarget::Completion(index)) => {
                if let Mode::Form(form) = &mut self.mode
                    && let Some(completion) = &mut form.completion
                    && index < completion.candidates.len()
                {
                    completion.selected = index;
                    form.fields[3] = completion.candidates[index].clone();
                }
            }
            _ => {}
        }
    }

    fn activate_mouse_target(
        &mut self,
        target: MouseTarget,
        config: &mut ProgrammerConfig,
        pm: &ProviderManager,
    ) -> PanelAction {
        self.select_mouse_target(Some(target));
        if matches!(self.mode, Mode::List) {
            match target {
                MouseTarget::Search => {
                    self.search.focus();
                    return PanelAction::None;
                }
                MouseTarget::Close => return PanelAction::Close,
                _ => self.search.blur(),
            }
        }
        let code = match target {
            MouseTarget::Provider(_) | MouseTarget::Model(_) | MouseTarget::Role(_) => {
                KeyCode::Enter
            }
            MouseTarget::Add => KeyCode::Char('a'),
            MouseTarget::Edit => KeyCode::Char('e'),
            MouseTarget::Models => KeyCode::Char('m'),
            MouseTarget::Refresh => KeyCode::Char('r'),
            MouseTarget::GlobalSettings => KeyCode::Char('g'),
            MouseTarget::Search => KeyCode::Char('/'),
            MouseTarget::Delete => KeyCode::Char('d'),
            MouseTarget::Close | MouseTarget::FormCancel | MouseTarget::GlobalCancel => {
                KeyCode::Esc
            }
            MouseTarget::ConfirmDelete(true) => KeyCode::Char('y'),
            MouseTarget::ConfirmDelete(false) => KeyCode::Char('n'),
            MouseTarget::FormSave | MouseTarget::GlobalSave | MouseTarget::Completion(_) => {
                KeyCode::Enter
            }
            MouseTarget::FormField(_) | MouseTarget::GlobalField(_) => return PanelAction::None,
        };
        self.handle_key(KeyEvent::new(code, KeyModifiers::NONE), config, pm)
    }

    fn handle_list_key(
        &mut self,
        key: KeyEvent,
        config: &mut ProgrammerConfig,
        _pm: &ProviderManager,
    ) -> PanelAction {
        if let SearchKey::Consumed { changed } = self.search.handle_key(key) {
            if changed {
                self.selected = 0;
            }
            return PanelAction::None;
        }
        let names = self.filtered_names(config);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return PanelAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected + 1 < names.len() {
                    self.selected += 1;
                }
            }
            KeyCode::Char('a') => {
                self.mode = Mode::Form(Form::default());
            }
            KeyCode::Char('m') => {
                if let Some(name) = names.get(self.selected) {
                    self.mode = Mode::Models {
                        provider: name.clone(),
                        filter: String::new(),
                        selected: 0,
                    };
                }
            }
            KeyCode::Char('r') => return PanelAction::RefreshModels,
            KeyCode::Char('g') => {
                self.mode = Mode::GlobalSettings(GlobalForm {
                    fields: [
                        config.classifier_top_logprobs.to_string(),
                        config.auto_compact_tokens.to_string(),
                        config.compact_keep_recent_turns.to_string(),
                    ],
                    focus: 0,
                    error: None,
                });
            }
            KeyCode::Char('e') => {
                if let Some(name) = names.get(self.selected) {
                    let p = &config.providers[name];
                    self.mode = Mode::Form(Form {
                        original: Some(name.clone()),
                        fields: [
                            name.clone(),
                            p.base_url.clone(),
                            p.api_key.clone(),
                            p.default_model.clone().unwrap_or_default(),
                        ],
                        focus: 0,
                        error: None,
                        completion: None,
                    });
                }
            }
            KeyCode::Char('d') => {
                if let Some(name) = names.get(self.selected) {
                    self.mode = Mode::ConfirmDelete(name.clone());
                }
            }
            KeyCode::Enter => {
                if let Some(name) = names.get(self.selected)
                    && config.default_provider != *name
                {
                    config.default_provider = name.clone();
                    return PanelAction::Saved;
                }
            }
            _ => {}
        }
        PanelAction::None
    }

    fn handle_confirm_key(&mut self, key: KeyEvent, config: &mut ProgrammerConfig) -> PanelAction {
        let Mode::ConfirmDelete(name) = &self.mode else {
            unreachable!("handle_confirm_key called outside ConfirmDelete mode");
        };
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let name = name.clone();
                config.providers.remove(&name);
                if config
                    .classifier_model
                    .as_deref()
                    .is_some_and(|model| model.starts_with(&format!("{name}/")))
                {
                    config.classifier_model = None;
                }
                if config
                    .compact_model
                    .as_deref()
                    .is_some_and(|model| model.starts_with(&format!("{name}/")))
                {
                    config.compact_model = None;
                }
                if config
                    .memory_model
                    .as_deref()
                    .is_some_and(|model| model.starts_with(&format!("{name}/")))
                {
                    config.memory_model = None;
                }
                if config
                    .title_model
                    .as_deref()
                    .is_some_and(|model| model.starts_with(&format!("{name}/")))
                {
                    config.title_model = None;
                }
                if config
                    .suggestion_model
                    .as_deref()
                    .is_some_and(|model| model.starts_with(&format!("{name}/")))
                {
                    config.suggestion_model = None;
                }
                // Keep default_provider pointing at something that exists.
                if config.default_provider == name {
                    config.default_provider = Self::sorted_names(config)
                        .first()
                        .cloned()
                        .unwrap_or_default();
                }
                let count = config.providers.len();
                self.selected = self.selected.min(count.saturating_sub(1));
                self.mode = Mode::List;
                PanelAction::Saved
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('d') => {
                self.mode = Mode::List;
                PanelAction::None
            }
            _ => PanelAction::None,
        }
    }

    fn handle_form_key(
        &mut self,
        key: KeyEvent,
        config: &mut ProgrammerConfig,
        pm: &ProviderManager,
    ) -> PanelAction {
        let Mode::Form(form) = &mut self.mode else {
            unreachable!("handle_form_key called outside Form mode");
        };

        // --- When popup is visible (only for default_model field) ---
        if form.focus == 3
            && let Some(comp) = form.completion.as_mut()
        {
            match key.code {
                KeyCode::Esc => {
                    form.completion = None;
                    return PanelAction::None;
                }
                KeyCode::Tab => {
                    if comp.candidates.len() <= 1 {
                        form.completion = None;
                        return PanelAction::None;
                    }
                    comp.selected = (comp.selected + 1) % comp.candidates.len();
                    form.fields[3] = comp.candidates[comp.selected].clone();
                    let visible = 10usize;
                    if comp.selected < comp.scroll_offset {
                        comp.scroll_offset = comp.selected;
                    } else if comp.selected >= comp.scroll_offset + visible {
                        comp.scroll_offset = comp.selected - visible + 1;
                    }
                    return PanelAction::None;
                }
                KeyCode::Up => {
                    if comp.selected > 0 {
                        comp.selected -= 1;
                    } else {
                        comp.selected = comp.candidates.len().saturating_sub(1);
                    }
                    if comp.selected < comp.scroll_offset {
                        comp.scroll_offset = comp.selected;
                    }
                    form.fields[3] = comp.candidates[comp.selected].clone();
                    return PanelAction::None;
                }
                KeyCode::Down => {
                    comp.selected = (comp.selected + 1) % comp.candidates.len();
                    let visible = 10usize;
                    if comp.selected >= comp.scroll_offset + visible {
                        comp.scroll_offset = comp.selected - visible + 1;
                    }
                    form.fields[3] = comp.candidates[comp.selected].clone();
                    return PanelAction::None;
                }
                KeyCode::Enter => {
                    // Accept the highlighted candidate, close popup.
                    form.fields[3] = comp.candidates[comp.selected].clone();
                    form.completion = None;
                    return PanelAction::None;
                }
                KeyCode::Backspace => {
                    form.fields[3].pop();
                    form.completion = Self::build_completion(&form.fields[3], form, pm);
                    return PanelAction::None;
                }
                KeyCode::Char(c) => {
                    form.fields[3].push(c);
                    form.completion = Self::build_completion(&form.fields[3], form, pm);
                    return PanelAction::None;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Esc => {
                form.completion = None;
                self.mode = Mode::List;
                return PanelAction::None;
            }
            KeyCode::Tab => {
                if form.focus == 3 {
                    // On default_model: open popup on first Tab, cycle on subsequent.
                    if form.completion.is_none() {
                        form.completion = Self::build_completion(&form.fields[3], form, pm);
                    }
                    if let Some(comp) = form.completion.as_mut() {
                        if comp.candidates.len() <= 1 {
                            if comp.candidates.len() == 1 {
                                form.fields[3] = comp.candidates[0].clone();
                            }
                            form.completion = None;
                        } else {
                            comp.selected = (comp.selected + 1) % comp.candidates.len();
                            form.fields[3] = comp.candidates[comp.selected].clone();
                        }
                    }
                } else {
                    form.completion = None;
                    form.focus = (form.focus + 1) % FORM_LABELS.len();
                }
            }
            KeyCode::Down => {
                form.completion = None;
                form.focus = (form.focus + 1) % FORM_LABELS.len();
            }
            KeyCode::BackTab | KeyCode::Up => {
                form.completion = None;
                form.focus = (form.focus + FORM_LABELS.len() - 1) % FORM_LABELS.len();
            }
            KeyCode::Backspace => {
                form.fields[form.focus].pop();
                if form.focus == 3 {
                    form.completion = Self::build_completion(&form.fields[3], form, pm);
                }
            }
            KeyCode::Char(c) => {
                form.fields[form.focus].push(c);
                if form.focus == 3 {
                    form.completion = Self::build_completion(&form.fields[3], form, pm);
                }
            }
            KeyCode::Enter => {
                form.completion = None;
                let [name, base_url, api_key, default_model] =
                    form.fields.clone().map(|f| f.trim().to_string());
                if name.is_empty() || base_url.is_empty() || api_key.is_empty() {
                    form.error = Some("name, base_url and api_key are required".to_string());
                    return PanelAction::None;
                }
                // Renaming must not silently overwrite another provider.
                if form.original.as_deref() != Some(name.as_str())
                    && config.providers.contains_key(&name)
                {
                    form.error = Some(format!("provider '{name}' already exists"));
                    return PanelAction::None;
                }
                if let Some(original) = &form.original
                    && *original != name
                {
                    config.providers.remove(original);
                    if config.default_provider == *original {
                        config.default_provider = name.clone();
                    }
                    rename_global_model_provider(&mut config.classifier_model, original, &name);
                    rename_global_model_provider(&mut config.compact_model, original, &name);
                    rename_global_model_provider(&mut config.memory_model, original, &name);
                    rename_global_model_provider(&mut config.title_model, original, &name);
                    rename_global_model_provider(&mut config.suggestion_model, original, &name);
                }
                config.providers.insert(
                    name.clone(),
                    ProviderConfig {
                        base_url,
                        api_key,
                        models: None,
                        default_model: (!default_model.is_empty()).then_some(default_model),
                    },
                );
                // First provider ever: make it the default.
                if config.default_provider.is_empty() {
                    config.default_provider = name.clone();
                }
                self.selected = Self::sorted_names(config)
                    .iter()
                    .position(|n| *n == name)
                    .unwrap_or(0);
                self.mode = Mode::List;
                return PanelAction::Saved;
            }
            _ => {}
        }
        PanelAction::None
    }

    /// Build a ModelCompletion filtered by the current prefix for the
    /// default_model field.
    fn build_completion(
        prefix: &str,
        form: &Form,
        pm: &ProviderManager,
    ) -> Option<ModelCompletion> {
        let provider_name = form.original.as_deref().unwrap_or(&form.fields[0]);
        let models = pm.models_for(provider_name);
        if models.is_empty() {
            return None;
        }
        let lower = prefix.to_lowercase();
        let candidates: Vec<String> = models
            .iter()
            .filter(|m| m.to_lowercase().starts_with(&lower))
            .map(|s| s.to_string())
            .collect();
        if candidates.is_empty() {
            return None;
        }
        Some(ModelCompletion {
            candidates,
            selected: 0,
            scroll_offset: 0,
        })
    }

    fn handle_models_key(
        &mut self,
        key: KeyEvent,
        _config: &mut ProgrammerConfig,
        pm: &ProviderManager,
    ) -> PanelAction {
        let Mode::Models {
            provider,
            filter,
            selected,
        } = &mut self.mode
        else {
            unreachable!("handle_models_key called outside Models mode");
        };
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::List;
                return PanelAction::None;
            }
            KeyCode::Up => {
                *selected = selected.saturating_sub(1);
            }
            KeyCode::Down => {
                let needle = filter.to_lowercase();
                let match_count = pm
                    .models_for(provider)
                    .iter()
                    .filter(|model| model.to_lowercase().contains(&needle))
                    .count();
                *selected = selected
                    .saturating_add(1)
                    .min(match_count.saturating_sub(1));
            }
            KeyCode::Backspace => {
                filter.pop();
                *selected = 0;
            }
            KeyCode::Char(c) => {
                filter.push(c);
                *selected = 0;
            }
            KeyCode::Enter => {
                let model_names = pm.models_for(provider);
                let f = filter.to_lowercase();
                let filtered: Vec<&&str> = model_names
                    .iter()
                    .filter(|m| m.to_lowercase().contains(&f))
                    .collect();
                let sel = (*selected).min(filtered.len().saturating_sub(1));
                if let Some(model) = filtered.get(sel) {
                    self.mode = Mode::RoleMenu {
                        provider: provider.clone(),
                        model: model.to_string(),
                        selected: 0,
                    };
                }
            }
            _ => {}
        }
        PanelAction::None
    }

    fn handle_role_key(&mut self, key: KeyEvent, config: &mut ProgrammerConfig) -> PanelAction {
        let Mode::RoleMenu {
            provider,
            model,
            selected,
        } = &mut self.mode
        else {
            unreachable!("handle_role_key called outside RoleMenu mode");
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.mode = Mode::Models {
                    provider: provider.clone(),
                    filter: String::new(),
                    selected: 0,
                };
                PanelAction::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                *selected = selected.saturating_sub(1);
                PanelAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = (*selected + 1).min(10);
                PanelAction::None
            }
            KeyCode::Enter => {
                let qualified = format!("{provider}/{model}");
                match *selected {
                    0 => {
                        config.default_provider = provider.clone();
                        if let Some(provider_config) = config.providers.get_mut(provider) {
                            provider_config.default_model = Some(model.clone());
                        }
                    }
                    1 => config.classifier_model = Some(qualified),
                    2 => config.compact_model = Some(qualified),
                    3 => config.memory_model = Some(qualified),
                    4 => config.title_model = Some(qualified),
                    5 => config.suggestion_model = Some(qualified),
                    6 => config.classifier_model = None,
                    7 => config.compact_model = None,
                    8 => config.memory_model = None,
                    9 => config.title_model = None,
                    10 => config.suggestion_model = None,
                    _ => unreachable!(),
                }
                self.mode = Mode::List;
                PanelAction::Saved
            }
            _ => PanelAction::None,
        }
    }

    fn handle_global_settings_key(
        &mut self,
        key: KeyEvent,
        config: &mut ProgrammerConfig,
    ) -> PanelAction {
        let Mode::GlobalSettings(form) = &mut self.mode else {
            unreachable!("handle_global_settings_key called outside GlobalSettings mode");
        };
        match key.code {
            KeyCode::Esc => self.mode = Mode::List,
            KeyCode::Tab | KeyCode::Down => form.focus = (form.focus + 1) % form.fields.len(),
            KeyCode::BackTab | KeyCode::Up => {
                form.focus = (form.focus + form.fields.len() - 1) % form.fields.len();
            }
            KeyCode::Backspace => {
                form.fields[form.focus].pop();
            }
            KeyCode::Char(character) if character.is_ascii_digit() => {
                form.fields[form.focus].push(character);
            }
            KeyCode::Enter => {
                let parsed = (
                    form.fields[0].parse::<u8>(),
                    form.fields[1].parse::<u32>(),
                    form.fields[2].parse::<usize>(),
                );
                match parsed {
                    (Ok(top), Ok(tokens), Ok(keep))
                        if top <= crate::consts::MAX_CLASSIFIER_TOP_LOGPROBS =>
                    {
                        config.classifier_top_logprobs = top;
                        config.auto_compact_tokens = tokens;
                        config.compact_keep_recent_turns = keep;
                        self.mode = Mode::List;
                        return PanelAction::Saved;
                    }
                    _ => {
                        form.error = Some(
                            "logprobs must be 0-20; tokens and keep must be non-negative integers"
                                .to_string(),
                        );
                    }
                }
            }
            _ => {}
        }
        PanelAction::None
    }

    /// Render the panel over the full app area.
    fn modal(&self, config: &ProgrammerConfig, pm: &ProviderManager) -> (Modal, Vec<ModalHint>) {
        let (title, hints) = match &self.mode {
            Mode::List => (
                "Providers".to_string(),
                vec![
                    ("↑↓", "navigate", None),
                    ("Enter", "set default", None),
                    ("a", "add", Some(MouseTarget::Add)),
                    ("e", "edit", Some(MouseTarget::Edit)),
                    ("m", "models", Some(MouseTarget::Models)),
                    ("r", "refresh", Some(MouseTarget::Refresh)),
                    ("g", "global settings", Some(MouseTarget::GlobalSettings)),
                    ("/", "search", Some(MouseTarget::Search)),
                    ("d", "delete", Some(MouseTarget::Delete)),
                    ("q/Esc", "close", Some(MouseTarget::Close)),
                ],
            ),
            Mode::ConfirmDelete(_) => (
                "Providers".into(),
                vec![
                    ("y", "yes", Some(MouseTarget::ConfirmDelete(true))),
                    ("n/Esc", "cancel", Some(MouseTarget::ConfirmDelete(false))),
                ],
            ),
            Mode::Form(form) => {
                let hints = if form.completion.is_some() {
                    vec![
                        ("Tab", "next", None),
                        ("↑↓", "select", None),
                        ("Enter", "accept", Some(MouseTarget::FormSave)),
                        ("Esc", "close popup", Some(MouseTarget::FormCancel)),
                    ]
                } else if form.focus == 3 {
                    vec![
                        ("Tab", "complete model", None),
                        ("↑↓", "next field", None),
                        ("Enter", "save", Some(MouseTarget::FormSave)),
                        ("Esc", "cancel", Some(MouseTarget::FormCancel)),
                    ]
                } else {
                    vec![
                        ("Tab/↑↓", "next field", None),
                        ("Enter", "save", Some(MouseTarget::FormSave)),
                        ("Esc", "cancel", Some(MouseTarget::FormCancel)),
                    ]
                };
                (
                    (if form.original.is_some() {
                        "Edit provider"
                    } else {
                        "Add provider"
                    })
                    .into(),
                    hints,
                )
            }
            Mode::Models { provider, .. } => (
                format!("Providers › {provider}"),
                vec![
                    ("type", "to filter", None),
                    ("↑↓", "navigate", None),
                    ("Enter", "choose role", Some(MouseTarget::Model(usize::MAX))),
                    ("Esc", "back", Some(MouseTarget::FormCancel)),
                ],
            ),
            Mode::RoleMenu {
                provider,
                model,
                selected,
            } => (
                format!("Model role: {provider}/{model}"),
                vec![
                    ("↑↓", "navigate", None),
                    (
                        "Enter",
                        "apply globally",
                        Some(MouseTarget::Role(*selected)),
                    ),
                    ("Esc", "back", Some(MouseTarget::FormCancel)),
                ],
            ),
            Mode::GlobalSettings(_) => (
                "Global model-role settings".into(),
                vec![
                    ("Tab/arrows", "field", None),
                    ("Enter", "save globally", Some(MouseTarget::GlobalSave)),
                    ("Esc", "cancel", Some(MouseTarget::GlobalCancel)),
                ],
            ),
        };
        let mut modal =
            Modal::new(title).hints(hints.iter().map(|(key, action, _)| (*key, *action)));
        modal = match &self.mode {
            Mode::List => modal
                .subtitle(format!("{} configured", config.providers.len()))
                .close_hint("q/Esc close"),
            Mode::ConfirmDelete(name) => modal
                .notice(Line::styled(
                    format!("Delete provider '{name}'?"),
                    Style::default().fg(palette::YELLOW),
                ))
                .close_hint("Esc cancel"),
            Mode::Form(form) => {
                if let Some(error) = &form.error {
                    modal = modal.notice(Line::styled(
                        error.clone(),
                        Style::default().fg(palette::RED),
                    ));
                }
                modal.close_hint(if form.completion.is_some() {
                    "Esc close popup"
                } else {
                    "Esc cancel"
                })
            }
            Mode::Models { filter, .. } => modal
                .subtitle(if filter.is_empty() {
                    String::new()
                } else {
                    format!("filter: \"{filter}\"")
                })
                .close_hint("Esc back"),
            Mode::RoleMenu { .. } => modal.close_hint("Esc back"),
            Mode::GlobalSettings(form) => {
                if let Some(error) = &form.error {
                    modal = modal.notice(Line::styled(
                        error.clone(),
                        Style::default().fg(palette::RED),
                    ));
                }
                modal.close_hint("Esc cancel")
            }
        };
        if matches!(self.mode, Mode::List | Mode::Models { .. }) && !pm.startup_errors.is_empty() {
            modal = modal.notice(Line::styled(format!("! Model list refresh incomplete ({}) · providers remain usable · press r to retry", pm.startup_errors.len()), Style::default().fg(palette::YELLOW)));
        }
        (modal, hints)
    }

    pub fn render(
        &self,
        config: &ProgrammerConfig,
        pm: &ProviderManager,
        area: Rect,
        buf: &mut Buffer,
    ) {
        let (modal, hints) = self.modal(config, pm);
        let layout = modal.render(area, buf);
        let mut body = layout.body;
        let mut hits = footer_hits(&modal, area, &hints);
        self.scroll_area.set(None);
        match &self.mode {
            Mode::List | Mode::ConfirmDelete(_) => {
                let names = self.filtered_names(config);
                if let Some(search) = self.search.block_title(names.len(), config.providers.len()) {
                    Paragraph::new(search).render(
                        Rect {
                            height: body.height.min(1),
                            ..body
                        },
                        buf,
                    );
                    body.y = body.y.saturating_add(1);
                    body.height = body.height.saturating_sub(1);
                }
                // -- Provider list --
                let items: Vec<ListItem> = names
                    .iter()
                    .map(|name| {
                        let p = &config.providers[name];
                        let is_default = config.default_provider == *name;
                        let mut first = vec![Span::styled(
                            name.clone(),
                            Style::default().fg(palette::TEXT).bold(),
                        )];
                        if is_default {
                            first.push(Span::styled(
                                "  default",
                                Style::default().fg(palette::BLUE),
                            ));
                        }
                        let model_count = pm.models_for(name).len();
                        let second = Line::from(vec![
                            Span::styled(
                                format!("  {}", p.base_url),
                                Style::default().fg(palette::MUTED),
                            ),
                            Span::styled(
                                format!(
                                    " · default_model: {}",
                                    p.default_model.as_deref().unwrap_or("(first available)")
                                ),
                                Style::default().fg(palette::FAINT),
                            ),
                            Span::styled(
                                format!(" · {model_count} models"),
                                Style::default().fg(palette::FAINT),
                            ),
                        ]);
                        ListItem::new(vec![Line::from(first), second])
                    })
                    .collect();
                if names.is_empty() && self.search.is_filtering() {
                    Paragraph::new(vec![
                        Line::from(""),
                        Line::from(Span::styled(
                            "  No providers match the search.",
                            Style::default().fg(palette::MUTED),
                        )),
                    ])
                    .render(body, buf);
                } else {
                    let list = List::new(items)
                        .highlight_style(selected_style())
                        .highlight_symbol(LIST_MARKER);
                    let mut list_state = ListState::default();
                    if !names.is_empty() {
                        list_state.select(Some(self.selected.min(names.len() - 1)));
                    }
                    ratatui::widgets::StatefulWidget::render(list, body, buf, &mut list_state);
                    list_hits(
                        &mut hits,
                        body,
                        2,
                        list_state.offset(),
                        names.len(),
                        MouseTarget::Provider,
                    );
                }

                if matches!(self.mode, Mode::List) {
                    self.scroll_area.set(Some(body));
                } else {
                    hits.retain(|hit| !matches!(hit.target, MouseTarget::Provider(_)));
                }
            }
            Mode::Form(form) => {
                let lines = FORM_LABELS
                    .iter()
                    .enumerate()
                    .map(|(index, label)| {
                        form_row(label, &form.fields[index], index == form.focus, 14)
                    })
                    .collect::<Vec<_>>();
                Paragraph::new(lines).render(body, buf);
                list_hits(
                    &mut hits,
                    body,
                    1,
                    0,
                    FORM_LABELS.len(),
                    MouseTarget::FormField,
                );
                if let Some(completion) = &form.completion {
                    // Keep the popup inside the modal body; its hit boxes use exactly the rendered rectangle.
                    let popup_area = Rect::new(
                        body.x,
                        body.y.saturating_add(4),
                        body.width,
                        body.height.saturating_sub(4).min(10),
                    );
                    CompletionPopup {
                        candidates: &completion.candidates,
                        label: String::as_str,
                        selected: completion.selected,
                        scroll_offset: completion.scroll_offset,
                        hovered: None,
                        pressed: None,
                        hover_background: palette::SURFACE_HOVER,
                    }
                    .render(popup_area, buf);
                    list_hits(
                        &mut hits,
                        popup_area,
                        1,
                        completion.scroll_offset,
                        completion.candidates.len(),
                        MouseTarget::Completion,
                    );
                }
            }
            Mode::Models {
                provider,
                filter,
                selected,
            } => {
                let model_names: Vec<&str> = pm.models_for(provider);
                let f = filter.to_lowercase();
                let filtered: Vec<&&str> = model_names
                    .iter()
                    .filter(|m| m.to_lowercase().contains(&f))
                    .collect();
                let sel = (*selected).min(filtered.len().saturating_sub(1));
                let items: Vec<ListItem> = filtered
                    .iter()
                    .map(|m| {
                        let style = Style::default().fg(palette::TEXT);
                        let qualified = format!("{provider}/{m}");
                        let is_chat = config
                            .providers
                            .get(provider)
                            .and_then(|p| p.default_model.as_deref())
                            == Some(**m);
                        let is_classifier =
                            config.classifier_model.as_deref() == Some(qualified.as_str());
                        let is_compact =
                            config.compact_model.as_deref() == Some(qualified.as_str());
                        let is_memory = config.memory_model.as_deref() == Some(qualified.as_str());
                        let is_title = config.title_model.as_deref() == Some(qualified.as_str());
                        let is_suggestion =
                            config.suggestion_model.as_deref() == Some(qualified.as_str());
                        let mut spans = highlight_model_matches(m, &f, style);
                        if is_chat {
                            spans.push(Span::styled("  chat", Style::default().fg(palette::GREEN)));
                        }
                        if is_classifier {
                            spans.push(Span::styled(
                                "  classifier",
                                Style::default().fg(palette::PURPLE),
                            ));
                        }
                        if is_compact {
                            spans.push(Span::styled(
                                "  compact",
                                Style::default().fg(palette::CYAN),
                            ));
                        }
                        if is_memory {
                            spans.push(Span::styled(
                                "  memory",
                                Style::default().fg(palette::PURPLE),
                            ));
                        }
                        if is_title {
                            spans.push(Span::styled(
                                "  title",
                                Style::default().fg(palette::YELLOW),
                            ));
                        }
                        if is_suggestion {
                            spans.push(Span::styled(
                                "  suggestion",
                                Style::default().fg(palette::BLUE),
                            ));
                        }
                        ListItem::new(Line::from(spans))
                    })
                    .collect();

                let list = List::new(items)
                    .highlight_style(selected_style())
                    .highlight_symbol(LIST_MARKER);
                let mut state = ListState::default();
                if !filtered.is_empty() {
                    state.select(Some(sel));
                }
                ratatui::widgets::StatefulWidget::render(list, body, buf, &mut state);
                list_hits(
                    &mut hits,
                    body,
                    1,
                    state.offset(),
                    filtered.len(),
                    MouseTarget::Model,
                );
                for hit in &mut hits {
                    if hit.target == MouseTarget::Model(usize::MAX) {
                        hit.target = MouseTarget::Model(sel);
                    }
                }
                self.scroll_area.set(Some(body));
            }
            Mode::RoleMenu { selected, .. } => {
                let choices = [
                    "Set as global chat model",
                    "Set as global classifier model",
                    "Set as global compact model",
                    "Set as global memory model",
                    "Set as global title model",
                    "Set as global suggestion model",
                    "Clear global classifier model",
                    "Clear global compact model",
                    "Clear global memory model",
                    "Clear global title model",
                    "Clear global suggestion model",
                ];

                let list = List::new(choices)
                    .highlight_style(selected_style())
                    .highlight_symbol(LIST_MARKER);
                let mut state = ListState::default().with_selected(Some(*selected));
                ratatui::widgets::StatefulWidget::render(list, body, buf, &mut state);
                list_hits(
                    &mut hits,
                    body,
                    1,
                    state.offset(),
                    choices.len(),
                    MouseTarget::Role,
                );
                self.scroll_area.set(Some(body));
            }
            Mode::GlobalSettings(form) => {
                let labels = [
                    "classifier_top_logprobs",
                    "auto_compact_tokens (0=off)",
                    "compact_keep_recent_turns",
                ];
                let lines = labels
                    .iter()
                    .enumerate()
                    .map(|(index, label)| {
                        form_row(label, &form.fields[index], index == form.focus, 30)
                    })
                    .collect::<Vec<_>>();
                Paragraph::new(lines).render(body, buf);
                list_hits(
                    &mut hits,
                    body,
                    1,
                    0,
                    labels.len(),
                    MouseTarget::GlobalField,
                );
            }
        }
        paint_mouse_feedback(
            buf,
            &hits,
            self.hovered.get(),
            self.pressed.get(),
            self.interaction_animation.hover_background(),
        );
        *self.hit_regions.borrow_mut() = hits;
    }
}

fn list_hits(
    hits: &mut Vec<HitRegion>,
    area: Rect,
    item_height: u16,
    offset: usize,
    count: usize,
    target: impl Fn(usize) -> MouseTarget,
) {
    for (row, index) in (offset..count).enumerate() {
        let top = row as u16 * item_height;
        if top >= area.height {
            break;
        }
        hits.push(HitRegion {
            area: Rect::new(
                area.x,
                area.y + top,
                area.width,
                item_height.min(area.height - top),
            ),
            target: target(index),
        });
    }
}

fn footer_hits(
    modal: &Modal,
    area: Rect,
    hints: &[(&str, &str, Option<MouseTarget>)],
) -> Vec<HitRegion> {
    modal
        .hint_areas(area)
        .into_iter()
        .zip(hints)
        .filter_map(|(area, (_, _, target))| {
            target
                .filter(|_| area.width > 0 && area.height > 0)
                .map(|target| HitRegion { area, target })
        })
        .collect()
}

fn paint_mouse_feedback(
    buf: &mut Buffer,
    hits: &[HitRegion],
    hovered: Option<MouseTarget>,
    pressed: Option<MouseTarget>,
    hover_background: ratatui::style::Color,
) {
    let Some(target) = hovered else { return };
    let Some(hit) = hits.iter().find(|hit| hit.target == target) else {
        return;
    };
    for y in hit.area.y..hit.area.bottom() {
        for x in hit.area.x..hit.area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                if pressed == Some(target) {
                    cell.set_bg(role::INTERACTION_PRESSED_BG);
                    cell.set_fg(role::SELECTION_TEXT);
                } else {
                    cell.set_bg(hover_background);
                }
            }
        }
    }
}

fn highlight_model_matches(model: &str, folded_filter: &str, style: Style) -> Vec<Span<'static>> {
    // Lowercasing Unicode may change its byte length (for example, `İ` becomes
    // `i` plus a combining dot), so offsets from the folded string cannot
    // safely slice the original. Keep Unicode model names unhighlighted.
    if folded_filter.is_empty() || !model.is_ascii() || !folded_filter.is_ascii() {
        return vec![Span::styled(model.to_string(), style)];
    }

    let lower = model.to_ascii_lowercase();
    let mut spans = Vec::new();
    let mut position = 0;
    while let Some(index) = lower[position..].find(folded_filter) {
        let start = position + index;
        let end = start + folded_filter.len();
        if start > position {
            spans.push(Span::styled(model[position..start].to_string(), style));
        }
        spans.push(Span::styled(
            model[start..end].to_string(),
            Style::default()
                .fg(palette::BLUE)
                .add_modifier(Modifier::BOLD),
        ));
        position = end;
    }
    if position < model.len() {
        spans.push(Span::styled(model[position..].to_string(), style));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};
    use std::collections::HashMap;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn rendered_text(buffer: &Buffer) -> String {
        buffer.content.iter().map(|cell| cell.symbol()).collect()
    }

    #[test]
    fn every_provider_page_uses_modal_chrome_and_matching_hits() {
        let config = config_with(&["alpha"]);
        let manager =
            ProviderManager::stub(HashMap::from([("alpha".into(), vec!["model-one".into()])]));
        let pages = [
            (Mode::List, "Providers", "global settings"),
            (
                Mode::ConfirmDelete("alpha".into()),
                "Providers",
                "Delete provider 'alpha'?",
            ),
            (Mode::Form(Form::default()), "Add provider", "next field"),
            (
                Mode::Form(Form {
                    original: Some("alpha".into()),
                    error: Some("invalid provider".into()),
                    ..Form::default()
                }),
                "Edit provider",
                "invalid provider",
            ),
            (
                Mode::Form(Form {
                    focus: 3,
                    completion: Some(ModelCompletion {
                        candidates: vec!["model-one".into()],
                        selected: 0,
                        scroll_offset: 0,
                    }),
                    ..Form::default()
                }),
                "Add provider",
                "close popup",
            ),
            (
                Mode::Models {
                    provider: "alpha".into(),
                    filter: "one".into(),
                    selected: 0,
                },
                "Providers › alpha",
                "choose role",
            ),
            (
                Mode::RoleMenu {
                    provider: "alpha".into(),
                    model: "model-one".into(),
                    selected: 0,
                },
                "Model role: alpha/model-one",
                "apply globally",
            ),
            (
                Mode::GlobalSettings(GlobalForm {
                    fields: ["5".into(), "0".into(), "4".into()],
                    focus: 0,
                    error: Some("invalid setting".into()),
                }),
                "Global model-role settings",
                "invalid setting",
            ),
        ];
        for (mode, title, detail) in pages {
            let mut panel = ProviderPanel::new();
            panel.mode = mode;
            for area in [Rect::new(0, 0, 120, 32), Rect::new(3, 2, 65, 24)] {
                let mut buffer = Buffer::empty(area);
                panel.render(&config, &manager, area, &mut buffer);
                let text = rendered_text(&buffer);
                assert!(text.contains(title), "{title}: {text}");
                assert!(text.contains(detail), "{detail}: {text}");
                let (modal, hints) = panel.modal(&config, &manager);
                let layout = modal.layout(area);
                for (key, action, _) in hints {
                    assert!(
                        text.contains(&format!("{key} {action}")),
                        "missing {key} {action}: {text}"
                    );
                }
                for hit in panel.hit_regions.borrow().iter() {
                    assert_eq!(hit.area.intersection(layout.frame), hit.area);
                }
                if matches!(panel.mode, Mode::Form(_) | Mode::GlobalSettings(_)) {
                    assert!(text.contains(LIST_MARKER));
                    assert!(text.contains('▏'));
                    assert!(!text.contains("default_model:"));
                }
            }
        }
    }

    #[test]
    fn provider_footer_click_regions_follow_wrapped_hints() {
        let panel = ProviderPanel::new();
        let config = config_with(&["alpha"]);
        let manager = pm_stub();
        let area = Rect::new(2, 3, 55, 24);
        let mut buffer = Buffer::empty(area);
        panel.render(&config, &manager, area, &mut buffer);
        let (modal, hints) = panel.modal(&config, &manager);
        for (rectangle, (key, _, target)) in modal.hint_areas(area).into_iter().zip(hints) {
            if let Some(target) = target {
                let hit = panel
                    .hit_regions
                    .borrow()
                    .iter()
                    .find(|hit| hit.target == target)
                    .copied()
                    .unwrap();
                assert_eq!(hit.area, rectangle);
                assert_eq!(buffer[(rectangle.x, rectangle.y)].symbol(), &key[..1]);
            }
        }
    }

    #[test]
    fn model_filter_highlight_handles_unicode_case_expansion() {
        let model = "İMODEL";
        let spans = highlight_model_matches(model, &"İM".to_lowercase(), Style::default());
        let rendered = spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();

        assert_eq!(rendered, model);
        assert_eq!(spans.len(), 1);
    }

    fn pm_stub() -> ProviderManager {
        ProviderManager::stub(HashMap::new())
    }

    fn config_with(names: &[&str]) -> ProgrammerConfig {
        let mut providers = HashMap::new();
        for n in names {
            providers.insert(
                n.to_string(),
                ProviderConfig {
                    base_url: format!("https://{n}.example.com/v1"),
                    api_key: "k".into(),
                    models: None,
                    default_model: None,
                },
            );
        }
        ProgrammerConfig {
            soul: None,
            theme: Default::default(),
            default_provider: names.first().unwrap_or(&"").to_string(),
            providers,
            classifier_model: None,
            classifier_top_logprobs: crate::consts::DEFAULT_CLASSIFIER_TOP_LOGPROBS,
            compact_model: None,
            memory_model: None,
            title_model: None,
            suggestion_model: None,
            auto_compact_tokens: 100_000,
            mandatory_compact_tokens: 150_000,
            compact_keep_recent_turns: 2,
            auto_compact_cooldown_turns: 5,
            memory: Default::default(),
            allow_yolo: false,
            security: Default::default(),
            security_profiles: Default::default(),
            active_security_profile: crate::config::programmer_config::DEFAULT_SECURITY_PROFILE
                .to_string(),
            git_coauthor: None,
            vision_enabled: true,
            auto_update_check: true,
            mcp_servers: Vec::new(),
            model: None,
            base_url: None,
            api_key: None,
        }
    }

    #[test]
    fn add_provider_via_form() {
        let mut config = config_with(&[]);
        let pm = pm_stub();
        let mut panel = ProviderPanel::new();

        assert_eq!(
            panel.handle_key(key(KeyCode::Char('a')), &mut config, &pm),
            PanelAction::None
        );
        // Type into name field, then move through the fields.
        for c in "zai".chars() {
            panel.handle_key(key(KeyCode::Char(c)), &mut config, &pm);
        }
        panel.handle_key(key(KeyCode::Tab), &mut config, &pm);
        for c in "https://api.z.ai/v1".chars() {
            panel.handle_key(key(KeyCode::Char(c)), &mut config, &pm);
        }
        panel.handle_key(key(KeyCode::Tab), &mut config, &pm);
        panel.handle_paste("sk-secret");
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter), &mut config, &pm),
            PanelAction::Saved
        );

        let p = &config.providers["zai"];
        assert_eq!(p.base_url, "https://api.z.ai/v1");
        assert_eq!(p.api_key, "sk-secret");
        assert_eq!(p.default_model, None);
        assert_eq!(
            config.default_provider, "zai",
            "first provider becomes default"
        );
    }

    #[test]
    fn form_requires_mandatory_fields() {
        let mut config = config_with(&[]);
        let pm = pm_stub();
        let mut panel = ProviderPanel::new();
        panel.handle_key(key(KeyCode::Char('a')), &mut config, &pm);
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter), &mut config, &pm),
            PanelAction::None
        );
        assert!(matches!(&panel.mode, Mode::Form(f) if f.error.is_some()));
        assert!(config.providers.is_empty());
    }

    #[test]
    fn delete_provider_reassigns_default() {
        let mut config = config_with(&["alpha", "beta"]);
        let pm = pm_stub();
        config.default_provider = "alpha".into();
        let mut panel = ProviderPanel::new();

        // "alpha" sorts first and is selected; delete it and confirm.
        panel.handle_key(key(KeyCode::Char('d')), &mut config, &pm);
        assert_eq!(
            panel.handle_key(key(KeyCode::Char('y')), &mut config, &pm),
            PanelAction::Saved
        );
        assert!(!config.providers.contains_key("alpha"));
        assert_eq!(config.default_provider, "beta");
    }

    #[test]
    fn enter_sets_default_provider() {
        let mut config = config_with(&["alpha", "beta"]);
        let pm = pm_stub();
        config.default_provider = "alpha".into();
        let mut panel = ProviderPanel::new();
        panel.handle_key(key(KeyCode::Down), &mut config, &pm);
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter), &mut config, &pm),
            PanelAction::Saved
        );
        assert_eq!(config.default_provider, "beta");
    }

    #[test]
    fn refresh_requests_model_reload_without_changing_config() {
        let mut config = config_with(&["alpha"]);
        let pm = pm_stub();
        let mut panel = ProviderPanel::new();

        assert_eq!(
            panel.handle_key(key(KeyCode::Char('r')), &mut config, &pm),
            PanelAction::RefreshModels
        );
        assert_eq!(config.default_provider, "alpha");
        assert_eq!(config.providers.len(), 1);
    }

    #[test]
    fn model_filter_accepts_vim_letters_as_text() {
        let mut config = config_with(&["alpha"]);
        let mut models = HashMap::new();
        models.insert(
            "alpha".to_string(),
            vec!["deepseek-chat".to_string(), "qwen-coder".to_string()],
        );
        let pm = ProviderManager::stub(models);
        let mut panel = ProviderPanel::new();
        panel.mode = Mode::Models {
            provider: "alpha".to_string(),
            filter: String::new(),
            selected: 0,
        };

        for character in "deepseek".chars() {
            assert_eq!(
                panel.handle_key(key(KeyCode::Char(character)), &mut config, &pm),
                PanelAction::None
            );
        }

        assert!(matches!(
            &panel.mode,
            Mode::Models { filter, .. } if filter == "deepseek"
        ));
    }

    #[test]
    fn model_role_menu_sets_global_chat_and_memory_models() {
        let mut config = config_with(&["alpha", "beta"]);
        let pm = pm_stub();
        let mut panel = ProviderPanel::new();
        panel.mode = Mode::RoleMenu {
            provider: "beta".to_string(),
            model: "fast".to_string(),
            selected: 0,
        };
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter), &mut config, &pm),
            PanelAction::Saved
        );
        assert_eq!(config.default_provider, "beta");
        assert_eq!(
            config.providers["beta"].default_model.as_deref(),
            Some("fast")
        );

        panel.mode = Mode::RoleMenu {
            provider: "beta".to_string(),
            model: "fast".to_string(),
            selected: 3,
        };
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter), &mut config, &pm),
            PanelAction::Saved
        );
        assert_eq!(config.memory_model.as_deref(), Some("beta/fast"));
    }

    #[test]
    fn model_role_menu_sets_and_clears_suggestion_model() {
        let mut config = config_with(&["alpha"]);
        let pm = pm_stub();
        let mut panel = ProviderPanel::new();
        panel.mode = Mode::RoleMenu {
            provider: "alpha".to_string(),
            model: "fast".to_string(),
            selected: 5,
        };

        assert_eq!(
            panel.handle_key(key(KeyCode::Enter), &mut config, &pm),
            PanelAction::Saved
        );
        assert_eq!(config.suggestion_model.as_deref(), Some("alpha/fast"));

        panel.mode = Mode::RoleMenu {
            provider: "alpha".to_string(),
            model: "fast".to_string(),
            selected: 10,
        };
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter), &mut config, &pm),
            PanelAction::Saved
        );
        assert!(config.suggestion_model.is_none());
    }

    #[test]
    fn model_browser_clears_the_provider_list_before_rendering() {
        let config = config_with(&["llmhub"]);
        let mut models = HashMap::new();
        models.insert(
            "llmhub".to_string(),
            vec![
                "deepseek/deepseek-v4-flash".to_string(),
                "deepseek/deepseek-v4-pro".to_string(),
            ],
        );
        let pm = ProviderManager::stub(models);
        let mut panel = ProviderPanel::new();
        panel.mode = Mode::Models {
            provider: "llmhub".to_string(),
            filter: "deepseek".to_string(),
            selected: 0,
        };
        let area = Rect::new(0, 0, 120, 14);
        let mut buf = Buffer::empty(area);

        panel.render(&config, &pm, area, &mut buf);

        let rendered = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rendered.contains("default_model:"), "{rendered}");
        assert!(rendered.contains("deepseek-v4-flash"), "{rendered}");
        assert!(
            (0..area.height).all(|y| { (0..area.width).all(|x| buf[(x, y)].bg != palette::BLUE) })
        );
    }

    #[test]
    fn model_refresh_failures_render_as_a_compact_panel_notice() {
        let config = config_with(&["alpha"]);
        let mut pm = pm_stub();
        pm.startup_errors
            .push("raw transport error that should not be shown here".into());
        let panel = ProviderPanel::new();
        let area = Rect::new(0, 0, 100, 16);
        let mut buf = Buffer::empty(area);

        panel.render(&config, &pm, area, &mut buf);

        let rendered = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("Model list refresh incomplete (1)"),
            "{rendered}"
        );
        assert!(rendered.contains("providers remain usable"), "{rendered}");
        assert!(!rendered.contains("raw transport error"), "{rendered}");
    }

    #[test]
    fn model_mouse_matching_release_opens_role_menu_for_filtered_row() {
        let mut config = config_with(&["alpha"]);
        let pm = ProviderManager::stub(HashMap::from([(
            "alpha".to_string(),
            vec![
                "ignored".to_string(),
                "coder-small".to_string(),
                "coder-large".to_string(),
            ],
        )]));
        let mut panel = ProviderPanel::new();
        panel.mode = Mode::Models {
            provider: "alpha".to_string(),
            filter: "coder".to_string(),
            selected: 0,
        };
        let area = Rect::new(0, 0, 80, 12);
        panel.render(&config, &pm, area, &mut Buffer::empty(area));
        let second = panel
            .hit_regions
            .borrow()
            .iter()
            .find(|hit| hit.target == MouseTarget::Model(1))
            .unwrap()
            .area;

        assert_eq!(
            panel.handle_mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), second.x, second.y),
                &mut config,
                &pm,
            ),
            PanelAction::None
        );
        assert!(matches!(&panel.mode, Mode::Models { selected: 1, .. }));
        assert_eq!(
            panel.handle_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), second.x, second.y),
                &mut config,
                &pm,
            ),
            PanelAction::None
        );
        assert!(matches!(
            &panel.mode,
            Mode::RoleMenu { provider, model, selected: 0 }
                if provider == "alpha" && model == "coder-large"
        ));
    }

    #[test]
    fn model_mouse_mismatched_release_does_not_activate() {
        let mut config = config_with(&["alpha"]);
        let pm = ProviderManager::stub(HashMap::from([(
            "alpha".to_string(),
            vec!["first".to_string(), "second".to_string()],
        )]));
        let mut panel = ProviderPanel::new();
        panel.mode = Mode::Models {
            provider: "alpha".to_string(),
            filter: String::new(),
            selected: 0,
        };
        let area = Rect::new(0, 0, 80, 12);
        panel.render(&config, &pm, area, &mut Buffer::empty(area));
        let hits = panel.hit_regions.borrow();
        let first = hits
            .iter()
            .find(|hit| hit.target == MouseTarget::Model(0))
            .unwrap()
            .area;
        let second = hits
            .iter()
            .find(|hit| hit.target == MouseTarget::Model(1))
            .unwrap()
            .area;
        drop(hits);

        panel.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), first.x, first.y),
            &mut config,
            &pm,
        );
        assert_eq!(
            panel.handle_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), second.x, second.y),
                &mut config,
                &pm,
            ),
            PanelAction::None
        );
        assert!(matches!(&panel.mode, Mode::Models { selected: 0, .. }));
    }

    #[test]
    fn model_mouse_wheel_navigates_the_current_filtered_list() {
        let mut config = config_with(&["alpha"]);
        let pm = ProviderManager::stub(HashMap::from([(
            "alpha".to_string(),
            vec![
                "other".to_string(),
                "coder-small".to_string(),
                "coder-large".to_string(),
            ],
        )]));
        let mut panel = ProviderPanel::new();
        panel.mode = Mode::Models {
            provider: "alpha".to_string(),
            filter: "coder".to_string(),
            selected: 0,
        };

        let area = Rect::new(0, 0, 80, 12);
        panel.render(&config, &pm, area, &mut Buffer::empty(area));
        panel.handle_mouse(mouse(MouseEventKind::ScrollDown, 0, 0), &mut config, &pm);
        assert!(matches!(&panel.mode, Mode::Models { selected: 0, .. }));
        let list = panel.scroll_area.get().expect("models list area");
        panel.handle_mouse(
            mouse(MouseEventKind::ScrollDown, list.x, list.y),
            &mut config,
            &pm,
        );
        assert!(matches!(&panel.mode, Mode::Models { selected: 1, .. }));
        panel.handle_mouse(
            mouse(MouseEventKind::ScrollUp, list.x, list.y),
            &mut config,
            &pm,
        );
        assert!(matches!(&panel.mode, Mode::Models { selected: 0, .. }));
    }

    #[test]
    fn rename_does_not_clobber_existing_provider() {
        let mut config = config_with(&["alpha", "beta"]);
        let pm = pm_stub();
        let mut panel = ProviderPanel::new();
        // Edit "alpha", rename it to "beta" — must be rejected.
        panel.handle_key(key(KeyCode::Char('e')), &mut config, &pm);
        if let Mode::Form(form) = &mut panel.mode {
            form.fields[0] = "beta".into();
        }
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter), &mut config, &pm),
            PanelAction::None
        );
        assert!(config.providers.contains_key("alpha"));
        assert!(matches!(&panel.mode, Mode::Form(f) if f.error.is_some()));
    }
}
