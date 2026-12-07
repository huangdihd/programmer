// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! Adapts durable domain observations into a presentation-only activity view.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;
use ratatui::style::{Color, Style};
use ratatui::text::Line;

use super::App;

mod dream;
mod dream_loader;
use crate::memory::dream::{DreamHistory, DreamRunStatus};
use crate::peers::graph::{GraphRecord, ObservedState};
use crate::response::message_item::PeerDelegationState;
use crate::session::SessionManager;
use crate::ui::components::activity_panel::{
    ActivityAction, ActivityEntry, ActivityEntryKind, ActivityMode, ActivityPanel,
    DreamPresentation, DreamStatusTone, GraphEventStatus, GraphStatusTone,
};
use crate::ui::markdown_theme::palette;

pub(crate) struct ActivityPage {
    browser_state: ActivityBrowserState,
    dream_loader: dream_loader::DreamLoader,
    graph_receiver: Option<std::sync::mpsc::Receiver<GraphCompletion>>,
    graph_generation: u64,
    graph_requested: bool,
    pub(crate) panel: ActivityPanel,
}

impl ActivityPage {
    pub(crate) fn new(
        mode: ActivityMode,
        session_only: bool,
        center: String,
        mut panel: ActivityPanel,
    ) -> Self {
        panel.set_dream_loading(mode == ActivityMode::Dream);
        Self {
            dream_loader: dream_loader::DreamLoader::default(),
            graph_receiver: None,
            graph_generation: 0,
            graph_requested: false,
            browser_state: ActivityBrowserState {
                mode,
                session_only,
                center,
                last_refresh: Instant::now(),
                session_labels: BTreeMap::new(),
                session_details: BTreeMap::new(),
            },
            panel,
        }
    }
}

type GraphCompletion = (
    u64,
    ActivityBrowserState,
    Result<Vec<ActivityEntry>, String>,
    BTreeMap<String, ActivityEntryKind>,
    BTreeMap<String, String>,
    BTreeMap<String, GraphEventStatus>,
);

#[derive(Clone)]
pub(crate) struct ActivityBrowserState {
    mode: ActivityMode,
    session_only: bool,
    center: String,
    last_refresh: Instant,
    session_labels: BTreeMap<String, String>,
    session_details: BTreeMap<String, String>,
}

pub(crate) fn open_dream(app: &mut App<'_>, session_only: bool) {
    open(app, ActivityMode::Dream, session_only);
}

pub(crate) fn open_graph(app: &mut App<'_>) {
    open(app, ActivityMode::SessionGraph, false);
}

fn open(app: &mut App<'_>, mode: ActivityMode, session_only: bool) {
    let title = match mode {
        ActivityMode::Dream if session_only => "Dream history · current session",
        ActivityMode::Dream => "Dream history",
        ActivityMode::SessionGraph => "Session graph · direct relationships",
    };
    app.ui.activity_page = Some(ActivityPage::new(
        mode,
        session_only,
        app.agent_loop.session.uuid.clone(),
        ActivityPanel::new(
            title.into(),
            mode,
            app.agent_loop.session.uuid.clone(),
            Vec::new(),
        ),
    ));
    refresh(app);
}

pub(crate) fn tick(app: &mut App<'_>) {
    if let Some(page) = app.ui.activity_page.as_mut()
        && page.browser_state.mode == ActivityMode::Dream
    {
        page.dream_loader.tick(
            &mut page.panel,
            page.browser_state.session_only,
            &app.agent_loop.session.uuid,
        );
        return;
    }
    poll_graph(app);
    if app.ui.activity_page.as_ref().is_some_and(|page| {
        !page.panel.is_confirming()
            && page.graph_receiver.is_none()
            && (page.graph_requested
                || page.browser_state.last_refresh.elapsed() >= Duration::from_secs(2))
    }) {
        refresh(app);
    }
}

fn refresh(app: &mut App<'_>) {
    let Some(page) = app.ui.activity_page.as_mut() else {
        return;
    };
    if page.browser_state.mode == ActivityMode::Dream {
        page.dream_loader.refresh(
            &mut page.panel,
            page.browser_state.session_only,
            &app.agent_loop.session.uuid,
        );
        return;
    }
    page.graph_generation += 1;
    page.graph_requested = true;
    if page.graph_receiver.is_some() || page.panel.is_confirming() {
        return;
    }
    page.graph_requested = false;
    let generation = page.graph_generation;
    let mut view = page.browser_state.clone();
    let current_session = app.agent_loop.session.uuid.clone();
    let conversation = app.agent_loop.session.conversation.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    page.graph_receiver = Some(receiver);
    std::thread::spawn(move || {
        let mut kinds = BTreeMap::new();
        let mut metadata = BTreeMap::new();
        let mut statuses = BTreeMap::new();
        let result = load_graph_entries(
            &mut view,
            &current_session,
            &conversation,
            &mut kinds,
            &mut metadata,
            &mut statuses,
        );
        let _ = sender.send((generation, view, result, kinds, metadata, statuses));
    });
}

fn poll_graph(app: &mut App<'_>) {
    let Some(page) = app.ui.activity_page.as_mut() else {
        return;
    };
    if page.panel.is_confirming() {
        return;
    }
    let Some(receiver) = &page.graph_receiver else {
        return;
    };
    let completion = match receiver.try_recv() {
        Ok(completion) => completion,
        Err(std::sync::mpsc::TryRecvError::Empty) => return,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            page.graph_receiver = None;
            page.browser_state.last_refresh = Instant::now();
            page.panel.show_notice(
                "Unable to refresh activity: Session graph loader disconnected".into(),
            );
            return;
        }
    };
    page.graph_receiver = None;
    page.browser_state.last_refresh = Instant::now();
    let (generation, view, result, kinds, metadata, statuses) = completion;
    if generation != page.graph_generation {
        return;
    }
    page.browser_state.session_labels = view.session_labels;
    page.browser_state.session_details = view.session_details;
    match result {
        Ok(entries) => {
            page.panel.replace_entries(entries);
            page.panel.set_entry_kinds(kinds);
            page.panel
                .set_session_labels(page.browser_state.session_labels.clone());
            page.panel.set_graph_record_metadata(metadata);
            page.panel.set_graph_statuses(statuses);
            page.panel.set_dream_presentations(BTreeMap::new());
        }
        Err(error) => page
            .panel
            .show_notice(format!("Unable to refresh activity: {error}")),
    }
}

fn load_graph_entries(
    view: &mut ActivityBrowserState,
    current_session_id: &str,
    conversation: &std::sync::Mutex<crate::conversation::Conversation>,
    kinds: &mut BTreeMap<String, ActivityEntryKind>,
    record_metadata: &mut BTreeMap<String, String>,
    statuses: &mut BTreeMap<String, GraphEventStatus>,
) -> Result<Vec<ActivityEntry>, String> {
    let items = if view.center == current_session_id {
        crate::conversation::Conversation::request_snapshot(conversation).items
    } else {
        let manager =
            SessionManager::new().ok_or_else(|| "Session store unavailable".to_string())?;
        manager
            .load(&view.center)
            .map_err(|error| error.to_string())?
            .map(SessionManager::into_items)
            .unwrap_or_default()
    };
    let records = crate::peers::graph::query(&view.center, &items)?;
    let mut entries = Vec::with_capacity(records.len());
    for record in records {
        let kind = if record.kind == crate::peers::PeerKind::Delegation {
            ActivityEntryKind::Delegation
        } else {
            ActivityEntryKind::Question
        };
        kinds.insert(record.id.clone(), kind);
        statuses.insert(record.id.clone(), graph_status(&record));
        cache_session_metadata(view, &record.from);
        cache_session_metadata(view, &record.to);
        let from_details = view
            .session_details
            .get(&record.from)
            .cloned()
            .unwrap_or_default();
        let to_details = view
            .session_details
            .get(&record.to)
            .cloned()
            .unwrap_or_default();
        record_metadata.insert(
            record.id.clone(),
            format!(
                "{}\nSource session:\n{from_details}\n\nTarget session:\n{to_details}\n\nPresence is not inferred from activity history. Viewing does not activate either session.\n",
                graph_metadata(&record),
            ),
        );
        entries.push(graph_entry(record));
    }
    Ok(entries)
}

fn cache_session_metadata(view: &mut ActivityBrowserState, id: &str) {
    if view.session_labels.contains_key(id) {
        return;
    }
    let short: String = id.chars().take(8).collect();
    let metadata = SessionManager::new()
        .ok_or_else(|| "Session store unavailable".to_string())
        .and_then(|manager| manager.load(id).map_err(|error| error.to_string()));
    let (label, details) = match metadata {
        Ok(Some(session)) => {
            let title = if session.title.is_empty() {
                "Untitled"
            } else {
                &session.title
            };
            (
                format!(
                    "{} · {short}",
                    crate::session::truncate_first_line(title, 20)
                ),
                format!("{title}\nSession: {id}\nWorkspace: {}", session.working_dir),
            )
        }
        Ok(None) => (short, format!("Session {id}: saved metadata unavailable")),
        Err(error) => (
            short,
            format!("Session {id}: metadata unavailable: {error}"),
        ),
    };
    view.session_labels.insert(id.to_string(), label);
    view.session_details.insert(id.to_string(), details);
}

pub(crate) fn handle_key(app: &mut App<'_>, key: KeyEvent) {
    let Some(panel) = app.ui.activity_page.as_mut().map(|page| &mut page.panel) else {
        return;
    };
    let action = panel.handle_key(key);
    handle_action(app, action);
}

pub(crate) fn handle_mouse(app: &mut App<'_>, mouse: crossterm::event::MouseEvent) {
    let Some(panel) = app.ui.activity_page.as_mut().map(|page| &mut page.panel) else {
        return;
    };
    let action = panel.handle_mouse(mouse);
    handle_action(app, action);
}

fn handle_action(app: &mut App<'_>, action: ActivityAction) {
    match action {
        ActivityAction::None => {}
        ActivityAction::Close => {
            app.ui.activity_page = None;
        }
        ActivityAction::Refresh => refresh(app),
        ActivityAction::FocusSession(center) => {
            if let Err(error) = crate::peers::store::validate_uuid(&center) {
                show_error(app, error);
                return;
            }
            app.ui.activity_page = Some(ActivityPage::new(
                ActivityMode::SessionGraph,
                false,
                center.clone(),
                ActivityPanel::new(
                    "Session graph · re-centered (does not activate session)".into(),
                    ActivityMode::SessionGraph,
                    center,
                    Vec::new(),
                ),
            ));
            refresh(app);
        }
        ActivityAction::RequestRollback(id) => {
            let result = crate::memory::MemoryManager::for_current_dir().and_then(|manager| {
                let preview = manager.dream_rollback_preview(&id)?;
                if preview.run_id != id {
                    return Err("Undo preview does not match the selected run.".into());
                }
                let record = manager.dream_history_detail(&id)?;
                let details = dream::rollback_details(
                    &record,
                    &preview.run_id,
                    &preview.affected_ids,
                    &preview.conflicts,
                )?;
                Ok((details, memory_changes(&record, true)))
            });
            match result {
                Ok((details, raw_diff)) => {
                    if let Some(panel) = app.ui.activity_page.as_mut().map(|page| &mut page.panel)
                        && panel.show_rollback_confirmation(id, details)
                    {
                        panel.set_dream_rollback_diff(raw_diff);
                    }
                }
                Err(error) => show_error(app, error),
            }
        }
        ActivityAction::ConfirmRollback(id) => {
            let result = crate::memory::MemoryManager::for_current_dir()
                .and_then(|manager| manager.dream_rollback(&id));
            match result {
                Ok(result) => {
                    app.agent_loop
                        .session
                        .conversation
                        .lock()
                        .unwrap()
                        .add_info_string(format!(
                            "Dream run {id} rolled back; source transcripts were not requeued."
                        ));
                    app.ui.conversation_panel.scroll_to_bottom();
                    refresh(app);
                    if let Some(page) = app.ui.activity_page.as_mut() {
                        page.panel.show_notice(format!(
                            "Undid {} memories; skipped 0.",
                            result.affected_ids.len()
                        ));
                    }
                }
                Err(error) => show_error(app, error),
            }
        }
    }
}

fn show_error(app: &mut App<'_>, error: String) {
    app.agent_loop
        .session
        .conversation
        .lock()
        .unwrap()
        .add_warning_string(error.clone());
    app.ui.conversation_panel.scroll_to_bottom();
    if let Some(panel) = app.ui.activity_page.as_mut().map(|page| &mut page.panel) {
        panel.show_notice(error);
    }
}

fn time_label(seconds: u64) -> String {
    format!("{} (Unix {seconds})", relative_time_label(seconds))
}

fn relative_time_label(seconds: u64) -> String {
    let age = crate::memory::now_secs().saturating_sub(seconds);
    match age {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", age / 60),
        3600..86400 => format!("{}h ago", age / 3600),
        _ => format!("{}d ago", age / 86400),
    }
}

fn dream_entry(record: DreamHistory) -> ActivityEntry {
    let status = dream::status(&record).0;
    let policy = record
        .plan
        .as_ref()
        .map(|plan| format!("{:?}", plan.policy))
        .unwrap_or_else(|| "Unknown".into());
    let mut details = format!(
        "Run: {}\nTime: {}\nStatus: {status}\nPolicy: {policy}\n",
        record.run_id,
        time_label(record.created_at)
    );
    if record.status == DreamRunStatus::Generating {
        details.push_str("Generation was started; no final result is recorded yet. It may still be running or have been interrupted. This is not a liveness indicator.\n");
    }
    if let Some(id) = &record.rollback_run_id {
        details.push_str(&format!("Rollback audit: {id}\n"));
    }
    if let Some(id) = &record.original_run_id {
        details.push_str(&format!("Reverts original run: {id}\n"));
    }
    if let Some(error) = &record.error {
        details.push_str(&format!("\nError: {error}\n"));
    }
    details.push_str("\nOperation results:\n");
    for outcome in &record.outcomes {
        details.push_str(&format!("• {outcome}\n"));
    }
    details.push_str(&format!(
        "\nMemory changes:\n{}",
        memory_changes(&record, false)
    ));
    if let Some(plan) = &record.plan {
        details.push_str("\nRecorded plan:\n");
        match serde_json::to_string_pretty(&plan.operations) {
            Ok(plan) => details.push_str(&plan),
            Err(error) => details.push_str(&format!("Cannot render plan: {error}")),
        }
    }
    details.push_str("\n\nSource excerpts (not complete conversations):\n");
    for source in &record.sources {
        details.push_str(&format!(
            "\nSession {} · {}\n{}\n",
            source.session_id, source.id, source.transcript
        ));
    }
    let summary = dream_summary(&record);
    ActivityEntry {
        id: record.run_id,
        title: format!("{status} · {}", relative_time_label(record.created_at)),
        summary,
        details,
        from: None,
        to: None,
        rollback_allowed: record.status == DreamRunStatus::Applied
            && record.rollback_run_id.is_none(),
    }
}

fn dream_summary(record: &DreamHistory) -> String {
    if dream::failure_key(record).is_some() {
        return format!(
            "{} · {} sessions",
            dream::failure_reason(record.status, record.error.as_deref(), None).short,
            record
                .sources
                .iter()
                .map(|source| &source.session_id)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        );
    }
    let summary = dream::changes(record).0;
    match record.status {
        DreamRunStatus::Preview => format!("Not applied · {summary}"),
        DreamRunStatus::Applied if record.rollback_run_id.is_some() => {
            format!("Undone · was {summary}")
        }
        DreamRunStatus::RolledBack => "Undid an earlier Dream run".into(),
        DreamRunStatus::Generating => format!(
            "Writing plan · {} sessions",
            record
                .sources
                .iter()
                .map(|source| &source.session_id)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        ),
        _ => summary,
    }
}

fn dream_presentation(record: &DreamHistory) -> DreamPresentation {
    let (status, tone) = dream::status(record);
    let status = status.to_string();
    let status_color = match &tone {
        DreamStatusTone::Running => palette::BLUE,
        DreamStatusTone::Preview => palette::PURPLE,
        DreamStatusTone::Warning => palette::YELLOW,
        DreamStatusTone::Applied => palette::GREEN,
        DreamStatusTone::Failed => palette::RED,
        DreamStatusTone::Neutral => palette::MUTED,
    };
    let mut detail_lines = Vec::new();
    if matches!(
        record.status,
        DreamRunStatus::GenerationFailed
            | DreamRunStatus::ApplyFailed
            | DreamRunStatus::Interrupted
            | DreamRunStatus::Incomplete
    ) {
        let reason = dream::failure_reason(record.status, record.error.as_deref(), None);
        append_dream_lines(&mut detail_lines, &reason.explanation, status_color);
        if let Some(upstream) = reason.upstream {
            append_dream_lines(&mut detail_lines, &format!("“{upstream}”"), palette::TEXT);
        }
    }
    if record.status == DreamRunStatus::Generating {
        append_dream_lines(
            &mut detail_lines,
            "Generation started; no final result has been recorded. This is not a liveness indicator.",
            palette::TEXT,
        );
    }
    if record.status == DreamRunStatus::Preview {
        append_dream_lines(
            &mut detail_lines,
            "Not applied. Review the proposed changes, then use /memory dream apply to apply the preview.",
            palette::TEXT,
        );
    }
    if record.rollback_run_id.is_some() {
        append_dream_lines(
            &mut detail_lines,
            "This run was undone. The changes below describe its original result, not current memory state.",
            palette::TEXT,
        );
    }
    let (summary, changes) = dream::changes(record);
    if !changes.is_empty() {
        detail_lines.push(Line::default());
        detail_lines.push(
            Line::from(if record.status == DreamRunStatus::Preview {
                "Would change"
            } else {
                "Changes"
            })
            .style(
                Style::default()
                    .fg(palette::TEXT)
                    .add_modifier(ratatui::style::Modifier::BOLD),
            ),
        );
        detail_lines.extend(changes);
    } else if matches!(
        record.status,
        DreamRunStatus::Applied | DreamRunStatus::Preview
    ) {
        append_dream_lines(&mut detail_lines, &format!("\n{summary}."), palette::MUTED);
    }

    let policy = record
        .plan
        .as_ref()
        .map(|plan| format!("{:?}", plan.policy))
        .unwrap_or_else(|| "Unknown".into());
    let mut metadata = format!(
        "Run: {}\nTime: {}\nPolicy: {policy}\n",
        record.run_id,
        time_label(record.created_at),
    );
    if let Some(id) = &record.rollback_run_id {
        metadata.push_str(&format!("Rollback audit: {id}\n"));
    }
    if let Some(id) = &record.original_run_id {
        metadata.push_str(&format!("Linked original run: {id}\n"));
    }
    for source in &record.sources {
        metadata.push_str(&format!(
            "Source: {} · session {}\n",
            source.id, source.session_id
        ));
    }
    metadata.push_str(&format!(
        "\nRaw memory diff:\n{}\nOperation results:\n{}\n",
        memory_changes(record, false),
        record.outcomes.join("\n")
    ));
    if let Some(plan) = &record.plan {
        metadata.push_str("\nRecorded plan:\n");
        match serde_json::to_string_pretty(plan) {
            Ok(plan) => metadata.push_str(&plan),
            Err(error) => metadata.push_str(&format!("Cannot render plan: {error}")),
        }
    }
    let mut sources = String::new();
    if record.sources.is_empty() {
        sources.push_str("No recorded source excerpts.\n");
    }
    for source in &record.sources {
        let first_input = source
            .transcript
            .lines()
            .find_map(|line| {
                line.strip_prefix("User: ")
                    .or_else(|| line.strip_prefix("user: "))
            })
            .or_else(|| {
                source
                    .transcript
                    .lines()
                    .find(|line| !line.trim().is_empty())
            })
            .unwrap_or("Recorded excerpt");
        sources.push_str(&format!(
            "\n{} · {}\n{}\n",
            relative_time_label(source.created_at),
            crate::session::truncate_first_line(first_input, 100),
            source.transcript
        ));
    }
    DreamPresentation {
        status,
        tone,
        searchable_text: dream::search_text(record),
        detail_lines,
        raw_error: record.error.clone(),
        session_count: record
            .sources
            .iter()
            .map(|source| &source.session_id)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        relative_time: relative_time_label(record.created_at),
        undo_unavailable: if record.rollback_run_id.is_some() {
            Some("Already undone.".into())
        } else if record.status == DreamRunStatus::Preview {
            Some("Nothing to undo: this preview was never applied.".into())
        } else if record.status == DreamRunStatus::Incomplete {
            Some("Undo is unavailable for a partly applied run.".into())
        } else if record.status == DreamRunStatus::RolledBack {
            Some("This is an undo audit, not an applied run.".into())
        } else if record.status != DreamRunStatus::Applied {
            Some("Nothing to undo: this run changed no memories.".into())
        } else {
            None
        },
        metadata,
        sources,
    }
}

fn append_dream_lines(lines: &mut Vec<Line<'static>>, text: &str, color: Color) {
    lines.extend(
        text.lines()
            .map(|line| Line::styled(line.to_string(), Style::default().fg(color))),
    );
}

#[cfg(test)]
fn append_dream_changes(lines: &mut Vec<Line<'static>>, record: &DreamHistory) {
    let mut identifiers: Vec<_> = record
        .before
        .iter()
        .chain(&record.after)
        .map(|entry| entry.id.as_str())
        .collect();
    identifiers.sort_unstable();
    identifiers.dedup();
    let mut changed = false;
    for id in identifiers {
        let before = record.before.iter().find(|entry| entry.id == id);
        let after = record.after.iter().find(|entry| entry.id == id);
        if serde_json::to_value(before).expect("serializable memory")
            == serde_json::to_value(after).expect("serializable memory")
        {
            continue;
        }
        changed = true;
        append_dream_lines(lines, &format!("\n{id}"), palette::TEXT);
        // Snapshot provenance, never text prefixes, determines diff colors.
        for (label, entry, color) in [
            ("- before", before, palette::RED),
            ("+ after", after, palette::GREEN),
        ] {
            let Some(entry) = entry else {
                append_dream_lines(lines, &format!("{label}: (absent)"), color);
                continue;
            };
            append_dream_lines(
                lines,
                &format!(
                    "{label}: [{:?}/{:?}] {}\n{}\nkind={:?} confidence={:?} description={}\ntags={:?} related={:?} supersedes={:?}",
                    entry.scope,
                    entry.status,
                    entry.name,
                    entry.content,
                    entry.kind,
                    entry.confidence,
                    entry.description,
                    entry.tags,
                    entry.related_memories,
                    entry.supersedes,
                ),
                color,
            );
        }
    }
    if !changed {
        append_dream_lines(lines, "No recorded memory changes.", palette::TEXT);
    }
}

fn memory_changes(record: &DreamHistory, reverse: bool) -> String {
    let (before, after) = if reverse {
        (&record.after, &record.before)
    } else {
        (&record.before, &record.after)
    };
    let mut identifiers: Vec<_> = before
        .iter()
        .chain(after)
        .map(|entry| entry.id.as_str())
        .collect();
    identifiers.sort_unstable();
    identifiers.dedup();
    let mut output = String::new();
    for id in identifiers {
        let old = before.iter().find(|entry| entry.id == id);
        let new = after.iter().find(|entry| entry.id == id);
        if serde_json::to_value(old).expect("serializable memory")
            == serde_json::to_value(new).expect("serializable memory")
        {
            continue;
        }
        output.push_str(&format!("\n{id}\n"));
        for (prefix, entry) in [("-", old), ("+", new)] {
            match entry {
                Some(entry) => {
                    output.push_str(&format!(
                        "{prefix} [{:?}/{:?}] {}\n{prefix} {}\n",
                        entry.scope, entry.status, entry.name, entry.content
                    ));
                    output.push_str(&format!("{prefix} kind={:?} confidence={:?} description={}\n{prefix} tags={:?} related={:?} supersedes={:?}\n",
                        entry.kind, entry.confidence, entry.description, entry.tags, entry.related_memories, entry.supersedes));
                }
                None => output.push_str(&format!("{prefix} (absent)\n")),
            }
        }
    }
    if output.is_empty() {
        output.push_str("No recorded memory changes.\n");
    }
    output
}

fn state_label(state: ObservedState) -> &'static str {
    match state {
        ObservedState::QuestionSubmitted => "Question submitted",
        ObservedState::Answered => "Answered (not task completion)",
        ObservedState::AnswerFailed => "Answer failed",
        ObservedState::Delegation(state) => match state {
            PeerDelegationState::Pending => "Awaiting acceptance",
            PeerDelegationState::AcceptedQueued => "Accepted · queued",
            PeerDelegationState::Started => "Started · completion unknown",
            PeerDelegationState::Rejected => "Rejected",
            PeerDelegationState::Cancelled => "Cancelled before start",
        },
    }
}

fn graph_status(record: &GraphRecord) -> GraphEventStatus {
    let state = record.observations.last().map(|event| event.state);
    let tone = match state {
        Some(ObservedState::Answered) => GraphStatusTone::Answered,
        Some(
            ObservedState::AnswerFailed | ObservedState::Delegation(PeerDelegationState::Rejected),
        ) => GraphStatusTone::Failed,
        Some(
            ObservedState::QuestionSubmitted
            | ObservedState::Delegation(
                PeerDelegationState::Pending
                | PeerDelegationState::AcceptedQueued
                | PeerDelegationState::Started,
            ),
        ) => GraphStatusTone::Pending,
        Some(ObservedState::Delegation(PeerDelegationState::Cancelled)) | None => {
            GraphStatusTone::Unknown
        }
    };
    GraphEventStatus {
        label: state.map(state_label).unwrap_or("Unknown").into(),
        tone,
    }
}

fn graph_entry(record: GraphRecord) -> ActivityEntry {
    let status = record
        .observations
        .last()
        .map(|event| state_label(event.state))
        .unwrap_or("Unknown");
    let kind = format!("{:?}", record.kind);
    let title = record
        .body
        .as_deref()
        .and_then(|body| body.lines().find(|line| !line.trim().is_empty()))
        .map(|line| crate::session::truncate_first_line(line.trim(), 100))
        .unwrap_or_else(|| "Original text unavailable".into());
    let mut details = String::new();
    if record.incomplete {
        details.push_str("Historical information is incomplete; missing transitions and times are not inferred.\n");
    }
    details.push_str(&format!(
        "\nQuestion / task:\n{}\n",
        record
            .body
            .as_deref()
            .unwrap_or("Original text unavailable")
    ));
    if let Some(answer) = &record.answer {
        details.push_str(&format!("\nAnswer:\n{answer}\n"));
    }
    details.push_str("\nObserved timeline:\n");
    for event in record.observations {
        let time = event
            .observed_at
            .map(|milliseconds| time_label(milliseconds / 1000))
            .unwrap_or_else(|| "Time unavailable".into());
        details.push_str(&format!("{time} · {}\n", state_label(event.state)));
    }
    ActivityEntry {
        id: record.id,
        title,
        summary: format!(
            "{kind} · {status} · {}",
            record
                .created_at
                .map(relative_time_label)
                .unwrap_or_else(|| "Time unavailable".into())
        ),
        details,
        from: Some(record.from),
        to: Some(record.to),
        rollback_allowed: false,
    }
}

fn graph_metadata(record: &GraphRecord) -> String {
    let created = record
        .created_at
        .map(time_label)
        .unwrap_or_else(|| "Time unavailable".into());
    let mut metadata = format!(
        "Event ID: {}\nType: {:?}\nCreated: {created}\n",
        record.id, record.kind
    );
    if let Some(related) = &record.related_delegation_id {
        metadata.push_str(&format!("Explicitly related delegation: {related}\n"));
    }
    metadata
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{
        MemoryConfidence, MemoryEntry, MemoryKind, MemoryScope, MemorySource, MemoryStatus,
    };
    use crate::peers::PeerKind;
    use crate::peers::graph::Observation;

    #[tokio::test]
    async fn graph_tick_does_not_wait_and_discards_superseded_results() {
        let mut app = crate::app::commands::tests::command_test_app().await;
        let mut page = ActivityPage::new(
            ActivityMode::SessionGraph,
            false,
            "center".into(),
            ActivityPanel::new(
                "Graph".into(),
                ActivityMode::SessionGraph,
                "center".into(),
                Vec::new(),
            ),
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        page.graph_receiver = Some(receiver);
        let view = page.browser_state.clone();
        app.ui.activity_page = Some(page);
        // The sender deliberately cannot complete until tick has returned.
        tick(&mut app);
        assert!(
            app.ui
                .activity_page
                .as_ref()
                .unwrap()
                .graph_receiver
                .is_some()
        );
        refresh(&mut app);
        sender
            .send((
                0,
                view,
                Ok(Vec::new()),
                BTreeMap::new(),
                BTreeMap::new(),
                BTreeMap::new(),
            ))
            .unwrap();
        poll_graph(&mut app);
        let page = app.ui.activity_page.as_ref().unwrap();
        assert!(page.graph_receiver.is_none());
        assert!(page.graph_requested);
        assert_eq!(page.graph_generation, 1);
    }

    #[tokio::test]
    async fn graph_confirmation_defers_completion_and_new_loads() {
        let mut app = crate::app::commands::tests::command_test_app().await;
        // Graph currently exposes no confirmation action. Use the real panel's
        // rollback confirmation to exercise the loader's shared modal gate.
        let mut panel = ActivityPanel::new(
            "confirmation".into(),
            ActivityMode::Dream,
            "center".into(),
            vec![ActivityEntry {
                id: "entry".into(),
                title: "entry".into(),
                summary: String::new(),
                details: String::new(),
                from: None,
                to: None,
                rollback_allowed: true,
            }],
        );
        panel.handle_key(KeyEvent::new(
            crossterm::event::KeyCode::Char('r'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(panel.show_rollback_confirmation("entry".into(), "preview".into()));
        let mut page = ActivityPage::new(ActivityMode::SessionGraph, false, "center".into(), panel);
        let (sender, receiver) = std::sync::mpsc::channel();
        page.graph_receiver = Some(receiver);
        let mut view = page.browser_state.clone();
        view.session_labels.insert("new".into(), "loaded".into());
        sender
            .send((
                0,
                view,
                Ok(Vec::new()),
                BTreeMap::new(),
                BTreeMap::new(),
                BTreeMap::new(),
            ))
            .unwrap();
        app.ui.activity_page = Some(page);
        tick(&mut app);
        let page = app.ui.activity_page.as_mut().unwrap();
        assert!(page.graph_receiver.is_some());
        assert!(page.browser_state.session_labels.is_empty());
        page.panel.handle_key(KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ));
        poll_graph(&mut app);
        let page = app.ui.activity_page.as_mut().unwrap();
        assert_eq!(
            page.browser_state.session_labels.get("new").unwrap(),
            "loaded"
        );
        // Re-enter confirmation, this time with no worker and refresh overdue.
        page.panel.replace_entries(vec![ActivityEntry {
            id: "entry".into(),
            title: "entry".into(),
            summary: String::new(),
            details: String::new(),
            from: None,
            to: None,
            rollback_allowed: true,
        }]);
        page.panel.handle_key(KeyEvent::new(
            crossterm::event::KeyCode::Char('r'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(page.panel.is_confirming());
        page.graph_requested = true;
        tick(&mut app);
        refresh(&mut app);
        assert!(
            app.ui
                .activity_page
                .as_ref()
                .unwrap()
                .graph_receiver
                .is_none()
        );
    }

    fn dream_record() -> DreamHistory {
        DreamHistory {
            schema_version: 1,
            run_id: "dream-run".into(),
            created_at: 123456,
            status: DreamRunStatus::Applied,
            sources: Vec::new(),
            plan: None,
            outcomes: Vec::new(),
            before: Vec::new(),
            after: Vec::new(),
            error: None,
            rollback_run_id: None,
            original_run_id: None,
        }
    }

    #[test]
    fn dream_adapter_preserves_audit_identity_and_rollback_gate() {
        for status in [
            DreamRunStatus::Generating,
            DreamRunStatus::Interrupted,
            DreamRunStatus::Preview,
            DreamRunStatus::ApplyFailed,
            DreamRunStatus::Incomplete,
            DreamRunStatus::GenerationFailed,
            DreamRunStatus::Applied,
            DreamRunStatus::RolledBack,
        ] {
            for rollback in [None, Some("rollback-audit".to_string())] {
                let mut record = dream_record();
                record.status = status;
                record.rollback_run_id = rollback;
                record.error = Some("unchanged audit error".into());
                let original = serde_json::to_value(&record).unwrap();
                let presentation = dream_presentation(&record);
                assert!(presentation.metadata.contains(&record.run_id));
                assert_eq!(serde_json::to_value(&record).unwrap(), original);
                let entry = dream_entry(record.clone());
                assert_eq!(entry.id, record.run_id);
                assert_eq!(
                    entry.rollback_allowed,
                    status == DreamRunStatus::Applied && record.rollback_run_id.is_none()
                );
            }
        }
    }

    #[test]
    fn dream_grouping_is_adjacent_category_and_reason_sensitive() {
        let mut failure = dream_record();
        failure.status = DreamRunStatus::GenerationFailed;
        failure.error = Some("HTTP 429 rate limit".into());
        let mut apply_failure = failure.clone();
        apply_failure.status = DreamRunStatus::ApplyFailed;
        let mut interruption = failure.clone();
        interruption.status = DreamRunStatus::Interrupted;
        let records = vec![
            failure.clone(),
            apply_failure,
            dream_record(),
            failure.clone(),
            interruption,
            failure,
        ];
        assert_eq!(
            dream::groups(&records)
                .iter()
                .map(Vec::len)
                .collect::<Vec<_>>(),
            vec![2, 1, 1, 1, 1]
        );
        assert_eq!(records.len(), 6);
    }

    #[test]
    fn dream_notices_only_count_consecutive_failures_and_actual_queue_sources() {
        use crate::memory::dream::PendingDream;
        let mut failure = dream_record();
        failure.status = DreamRunStatus::GenerationFailed;
        failure.error = Some("HTTP 429".into());
        let mut interrupted = failure.clone();
        interrupted.status = DreamRunStatus::Interrupted;
        let records = vec![
            failure.clone(),
            interrupted,
            dream_record(),
            failure.clone(),
        ];
        assert_eq!(
            dream::recent_failures(&records, Some(2)).as_deref(),
            Some(
                "Last 2 runs failed (Rate limited (429), App closed before the plan finished). 2 sessions are still queued."
            )
        );
        assert!(dream::recent_failures(&records[1..], Some(2)).is_none());
        assert!(
            dream::recent_failures(&records, None)
                .unwrap()
                .ends_with("Queue status unavailable.")
        );
        let source = PendingDream {
            schema_version: 1,
            id: "source-a".into(),
            session_id: "session-a".into(),
            created_at: 1,
            transcript: "excerpt".into(),
        };
        failure.sources = vec![source.clone()];
        let mut other = source.clone();
        other.id = "source-b".into();
        other.session_id = "session-b".into();
        assert_eq!(
            dream::queued_source_sessions(&[&failure], &[other.clone()]),
            0
        );
        assert_eq!(
            dream::queued_source_sessions(&[&failure, &failure], &[source, other]),
            1
        );
    }

    #[test]
    fn dream_preview_uses_proposed_operations_without_claiming_application() {
        use crate::memory::dream::{DreamAction, DreamOperation, DreamPlan, DreamPolicy};
        let mut record = dream_record();
        record.status = DreamRunStatus::Preview;
        record.plan = Some(DreamPlan {
            schema_version: 1,
            run_id: record.run_id.clone(),
            generated_at: 1,
            policy: DreamPolicy::Preview,
            source_pending_ids: Vec::new(),
            manifest_ids: Vec::new(),
            operations: vec![DreamOperation {
                action: DreamAction::Create,
                id: None,
                scope: None,
                kind: None,
                name: Some("Readable title".into()),
                description: None,
                content: Some("Proposed content".into()),
                tags: None,
                related_memories: None,
                confidence: None,
                supersedes: None,
            }],
        });
        assert_eq!(dream_summary(&record), "Not applied · +1 new");
        let details = dream_details(&dream_presentation(&record));
        assert!(details.contains("Would change\n"));
        assert!(details.contains("New                   Readable title"));
        assert!(!dream_entry(record).rollback_allowed);
    }

    fn graph_record(observations: Vec<Observation>) -> GraphRecord {
        GraphRecord {
            id: "delegation".into(),
            from: "source".into(),
            to: "target".into(),
            kind: PeerKind::Delegation,
            created_at: Some(123456),
            body: Some("Review the change".into()),
            answer: None,
            observations,
            incomplete: false,
            related_delegation_id: None,
        }
    }

    #[test]
    fn graph_state_labels_describe_observations_not_completion() {
        for (state, expected) in [
            (ObservedState::QuestionSubmitted, "Question submitted"),
            (ObservedState::Answered, "Answered (not task completion)"),
            (ObservedState::AnswerFailed, "Answer failed"),
            (
                ObservedState::Delegation(PeerDelegationState::Pending),
                "Awaiting acceptance",
            ),
            (
                ObservedState::Delegation(PeerDelegationState::AcceptedQueued),
                "Accepted · queued",
            ),
            (
                ObservedState::Delegation(PeerDelegationState::Started),
                "Started · completion unknown",
            ),
            (
                ObservedState::Delegation(PeerDelegationState::Rejected),
                "Rejected",
            ),
            (
                ObservedState::Delegation(PeerDelegationState::Cancelled),
                "Cancelled before start",
            ),
        ] {
            assert_eq!(state_label(state), expected);
            let entry = graph_entry(graph_record(vec![Observation {
                state,
                observed_at: Some(123456000),
            }]));
            assert!(
                entry
                    .summary
                    .starts_with(&format!("Delegation · {expected} · "))
            );
            assert!(entry.details.contains(expected));
        }
    }

    #[test]
    fn graph_status_color_uses_observations_not_answer_prose() {
        let mut record = graph_record(Vec::new());
        record.answer = Some("Everything completed successfully".into());
        assert!(matches!(
            graph_status(&record).tone,
            GraphStatusTone::Unknown
        ));
        for (state, expected_color) in [
            (ObservedState::Answered, "answered"),
            (ObservedState::AnswerFailed, "failed"),
            (
                ObservedState::Delegation(PeerDelegationState::Pending),
                "pending",
            ),
            (
                ObservedState::Delegation(PeerDelegationState::AcceptedQueued),
                "pending",
            ),
            (
                ObservedState::Delegation(PeerDelegationState::Started),
                "pending",
            ),
            (
                ObservedState::Delegation(PeerDelegationState::Rejected),
                "failed",
            ),
            (
                ObservedState::Delegation(PeerDelegationState::Cancelled),
                "unknown",
            ),
        ] {
            record.observations = vec![Observation {
                state,
                observed_at: None,
            }];
            let status = graph_status(&record);
            let color = match status.tone {
                GraphStatusTone::Pending => "pending",
                GraphStatusTone::Answered => "answered",
                GraphStatusTone::Failed => "failed",
                GraphStatusTone::Unknown => "unknown",
            };
            assert_eq!(color, expected_color);
            assert_eq!(status.label, state_label(state));
        }
    }

    #[test]
    fn graph_answer_without_observation_keeps_state_unknown() {
        let mut record = graph_record(Vec::new());
        record.answer = Some("Acknowledged".into());
        record.incomplete = true;
        let entry = graph_entry(record);
        assert!(entry.summary.starts_with("Delegation · Unknown · "));
        assert!(
            entry
                .details
                .contains("missing transitions and times are not inferred")
        );
        assert!(entry.details.contains("Answer:\nAcknowledged"));
        assert!(!entry.rollback_allowed);
    }

    #[test]
    fn graph_task_preview_is_bounded_without_losing_body_or_provenance() {
        let mut record = graph_record(Vec::new());
        let body = format!("\n  {}\nsecond line", "审查".repeat(100));
        record.body = Some(body.clone());
        record.related_delegation_id = Some("related-task".into());
        let metadata = graph_metadata(&record);
        let entry = graph_entry(record);
        assert!(entry.title.chars().count() <= 101);
        assert!(!entry.title.contains('\n'));
        assert!(entry.details.contains(&body));
        assert!(!entry.details.contains("Event ID:"));
        assert!(metadata.contains("Event ID: delegation"));
        assert!(metadata.contains("Explicitly related delegation: related-task"));
        assert!(metadata.contains("(Unix 123456)"));
    }

    #[test]
    fn graph_missing_body_and_time_are_explicit_without_inventing_state() {
        let mut record = graph_record(Vec::new());
        record.body = None;
        record.created_at = None;
        assert!(graph_metadata(&record).contains("Time unavailable"));
        let entry = graph_entry(record);
        assert_eq!(entry.title, "Original text unavailable");
        assert!(entry.summary.contains("Unknown · Time unavailable"));
        assert!(entry.details.contains("Original text unavailable"));
    }

    fn dream_details(presentation: &DreamPresentation) -> String {
        presentation
            .detail_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn dream_status_tones_follow_records_not_outcome_prose() {
        let mut record = dream_record();
        record.outcomes = vec!["Applied successfully Error: failed".into()];
        for (status, label) in [
            (DreamRunStatus::Generating, "Running"),
            (DreamRunStatus::Preview, "Preview"),
            (DreamRunStatus::Applied, "Applied"),
            (DreamRunStatus::ApplyFailed, "Failed"),
            (DreamRunStatus::Interrupted, "Interrupted"),
            (DreamRunStatus::GenerationFailed, "Failed"),
            (DreamRunStatus::Incomplete, "Partly applied"),
            (DreamRunStatus::RolledBack, "Undo"),
        ] {
            record.status = status;
            assert_eq!(dream_presentation(&record).status, label);
            assert!(!dream_details(&dream_presentation(&record)).contains("Status:"));
        }
        record.status = DreamRunStatus::Applied;
        record.rollback_run_id = Some("rollback".into());
        assert_eq!(dream_presentation(&record).status, "Undone");
    }

    #[test]
    fn dream_disclosures_separate_metadata_sources_and_visible_results() {
        use crate::memory::dream::{DreamPlan, DreamPolicy, PendingDream};

        let mut record = dream_record();
        record.plan = Some(DreamPlan {
            schema_version: 1,
            run_id: "original-plan".into(),
            generated_at: 123400,
            policy: DreamPolicy::Preview,
            source_pending_ids: vec!["pending-source".into()],
            manifest_ids: Vec::new(),
            operations: Vec::new(),
        });
        record.sources = vec![PendingDream {
            schema_version: 1,
            id: "pending-source".into(),
            session_id: "source-session".into(),
            created_at: 123000,
            transcript: "private source excerpt\n+ not a diff".into(),
        }];
        record.original_run_id = Some("linked-original".into());
        record.rollback_run_id = Some("linked-rollback".into());
        record.error = Some("failure detail\n+ still an error".into());
        record.outcomes = vec!["operation outcome".into()];
        let presentation = dream_presentation(&record);
        assert!(
            !presentation
                .searchable_text
                .contains("private source excerpt")
        );
        assert!(!presentation.searchable_text.contains("still an error"));
        assert!(presentation.searchable_text.contains("dream-run"));
        assert!(!presentation.sources.contains("source-session"));
        assert!(presentation.metadata.contains("source-session"));
        let details = dream_details(&presentation);
        assert!(!details.contains("operation outcome"));
        assert!(!details.contains("failure detail"));
        assert_eq!(
            presentation.raw_error.as_deref(),
            Some("failure detail\n+ still an error")
        );
        for text in [
            "Run: dream-run",
            "Unix 123456",
            "Policy: Preview",
            "linked-original",
            "linked-rollback",
            "original-plan",
        ] {
            assert!(presentation.metadata.contains(text), "{text}");
            assert!(!details.contains(text), "{text}");
            assert!(!presentation.sources.contains(text), "{text}");
        }
        let serialized_plan = presentation
            .metadata
            .split_once("Recorded plan:\n")
            .unwrap()
            .1;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(serialized_plan).unwrap(),
            serde_json::to_value(record.plan.as_ref().unwrap()).unwrap()
        );
        for text in ["private source excerpt", "+ not a diff"] {
            assert!(presentation.sources.contains(text), "{text}");
            assert!(!presentation.metadata.contains(text), "{text}");
            assert!(!details.contains(text), "{text}");
        }
    }

    #[test]
    fn dream_pending_warnings_do_not_claim_liveness_or_application() {
        let mut record = dream_record();
        record.status = DreamRunStatus::Generating;
        assert_eq!(dream_presentation(&record).status, "Running");
        assert!(dream_details(&dream_presentation(&record)).contains("not a liveness indicator"));
        record.status = DreamRunStatus::Preview;
        let details = dream_details(&dream_presentation(&record));
        assert!(details.contains("Not applied"));
        assert!(details.contains("/memory dream apply"));
        assert_eq!(
            dream_presentation(&record).undo_unavailable.as_deref(),
            Some("Nothing to undo: this preview was never applied.")
        );
    }

    #[test]
    fn rollback_is_disabled_after_original_run_was_rolled_back() {
        let mut record = dream_record();
        assert!(dream_entry(record.clone()).rollback_allowed);
        record.rollback_run_id = Some("rollback-audit".into());
        let entry = dream_entry(record);
        assert!(!entry.rollback_allowed);
        assert!(entry.title.starts_with("Undone"));
        assert!(entry.details.contains("Rollback audit: rollback-audit"));
    }

    #[test]
    fn rollback_is_disabled_for_non_applied_runs() {
        for status in [
            DreamRunStatus::Generating,
            DreamRunStatus::Preview,
            DreamRunStatus::ApplyFailed,
            DreamRunStatus::Incomplete,
            DreamRunStatus::GenerationFailed,
            DreamRunStatus::RolledBack,
        ] {
            let mut record = dream_record();
            record.status = status;
            assert!(!dream_entry(record).rollback_allowed, "{status:?}");
        }
    }

    #[test]
    fn graph_titles_prioritize_task_while_summaries_keep_observed_status() {
        let dream = dream_entry(dream_record());
        let graph = graph_entry(graph_record(vec![Observation {
            state: ObservedState::Delegation(PeerDelegationState::Started),
            observed_at: Some(123456000),
        }]));
        assert!(dream.title.starts_with("Applied · "));
        assert_eq!(graph.title, "Review the change");
        assert!(graph.summary.starts_with("Delegation · Started"));
        for entry in [dream, graph] {
            assert!(!entry.title.contains("Unix"));
            assert!(!entry.title.contains("123456"));
            assert!(entry.details.contains("(Unix 123456)"));
        }
        let now = crate::memory::now_secs();
        assert_eq!(relative_time_label(now + 60), "just now");
        assert_eq!(relative_time_label(now - 120), "2m ago");
        assert_eq!(relative_time_label(now - 7200), "2h ago");
        assert_eq!(relative_time_label(now - 172800), "2d ago");
    }

    #[test]
    fn change_preview_includes_semantic_metadata_and_reverses_it_for_rollback() {
        let before = MemoryEntry {
            id: "memory".into(),
            scope: MemoryScope::Project,
            kind: MemoryKind::ProjectFact,
            name: "Original name".into(),
            description: "Original description".into(),
            content: "Unchanged content".into(),
            tags: vec!["old-tag".into()],
            related_memories: vec!["old-related".into()],
            created_at: 1,
            updated_at: 1,
            last_used_at: None,
            use_count: 0,
            source: MemorySource::Dream,
            confidence: MemoryConfidence::Inferred,
            status: MemoryStatus::Active,
            supersedes: None,
        };
        let mut after = before.clone();
        after.scope = MemoryScope::Global;
        after.kind = MemoryKind::Decision;
        after.name = "Updated name".into();
        after.description = "Updated description".into();
        after.tags = vec!["new-tag".into()];
        after.related_memories = vec!["new-related".into()];
        after.confidence = MemoryConfidence::Confirmed;
        after.status = MemoryStatus::Archived;
        after.supersedes = Some("older-memory".into());
        let mut record = dream_record();
        record.before = vec![before];
        record.after = vec![after];
        assert_eq!(dream::changes(&record).0, "1 archived");
        let mut updated = record.clone();
        updated.after[0].status = MemoryStatus::Active;
        assert_eq!(dream::changes(&updated).0, "1 updated");
        let mut created = updated.clone();
        created.before.clear();
        assert_eq!(dream::changes(&created).0, "+1 new");
        let affected = vec!["memory".into()];
        assert!(
            dream::rollback_details(&created, &created.run_id, &affected, &[])
                .unwrap()
                .contains("Remove · Updated name")
        );
        assert!(
            dream::rollback_details(&updated, &updated.run_id, &affected, &[])
                .unwrap()
                .contains("Revert · Original name")
        );
        assert!(
            dream::rollback_details(&record, &record.run_id, &affected, &[])
                .unwrap()
                .contains("Restore · Original name")
        );
        let conflict =
            dream::rollback_details(&record, &record.run_id, &affected, &affected).unwrap_err();
        assert!(conflict.contains("Not touched (changed since): Updated name"));
        assert!(conflict.contains("no memories will be changed"));
        assert!(dream::rollback_details(&record, "different-run", &affected, &[]).is_err());

        let mut merged = record.clone();
        merged.before = (0..3)
            .map(|index| {
                let mut entry = record.before[0].clone();
                entry.id = format!("old-{index}");
                entry.name = format!("Source {index}");
                entry
            })
            .collect();
        merged.after = merged
            .before
            .iter()
            .cloned()
            .map(|mut entry| {
                entry.status = MemoryStatus::Superseded;
                entry
            })
            .collect();
        let mut replacement = record.before[0].clone();
        replacement.id = "replacement".into();
        replacement.name = "Merged title".into();
        replacement.supersedes = Some("old-0".into());
        merged.after.push(replacement);
        merged.plan = Some(
            serde_json::from_value(serde_json::json!({
                "schema_version": 1, "run_id": "merge", "generated_at": 1,
                "policy": "preview", "operations": [{
                    "action": "create", "name": "Merged title", "supersedes": "old-0",
                    "related_memories": ["old-1", "old-2"]
                }]
            }))
            .unwrap(),
        );
        let (summary, changes) = dream::changes(&merged);
        assert_eq!(summary, "3 merged into 1");
        let text = changes
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Merged    3 → 1       Merged title"));
        for title in ["Source 0", "Source 1", "Source 2"] {
            assert!(text.contains(title));
        }
        let mut presentation = dream_presentation(&record);
        presentation.detail_lines.clear();
        append_dream_changes(&mut presentation.detail_lines, &record);
        let details = dream_details(&presentation);
        for (text, color) in [
            ("- before: [Project/Active] Original name", palette::RED),
            (
                "kind=ProjectFact confidence=Inferred description=Original description",
                palette::RED,
            ),
            (
                "tags=[\"old-tag\"] related=[\"old-related\"] supersedes=None",
                palette::RED,
            ),
            ("+ after: [Global/Archived] Updated name", palette::GREEN),
            (
                "kind=Decision confidence=Confirmed description=Updated description",
                palette::GREEN,
            ),
            (
                "tags=[\"new-tag\"] related=[\"new-related\"] supersedes=Some(\"older-memory\")",
                palette::GREEN,
            ),
        ] {
            let line = presentation
                .detail_lines
                .iter()
                .find(|line| line.to_string() == text)
                .unwrap();
            assert_eq!(line.style.fg, Some(color), "{text}");
        }
        assert!(details.find("- before:").unwrap() < details.find("+ after:").unwrap());

        let mut multiline_record = record.clone();
        multiline_record.before[0].content =
            "+ old text is still before\nApplied successfully".into();
        multiline_record.after[0].content =
            "- new text is still after\nError: quoted content".into();
        let mut presentation = dream_presentation(&multiline_record);
        presentation.detail_lines.clear();
        append_dream_changes(&mut presentation.detail_lines, &multiline_record);
        for (text, color) in [
            ("+ old text is still before", palette::RED),
            ("Applied successfully", palette::RED),
            ("- new text is still after", palette::GREEN),
            ("Error: quoted content", palette::GREEN),
        ] {
            let line = presentation
                .detail_lines
                .iter()
                .find(|line| line.to_string() == text)
                .unwrap();
            assert_eq!(line.style.fg, Some(color), "{text}");
        }
        multiline_record.before.clear();
        assert!(memory_changes(&multiline_record, false).contains("- (absent)"));
        multiline_record.before = multiline_record.after.clone();
        assert!(memory_changes(&multiline_record, false).contains("No recorded memory changes."));
        multiline_record.after.clear();
        assert!(memory_changes(&multiline_record, false).contains("+ (absent)"));
        for (reverse, old_prefix, new_prefix) in [(false, "-", "+"), (true, "+", "-")] {
            let preview = memory_changes(&record, reverse);
            for (prefix, lines) in [
                (
                    old_prefix,
                    [
                        "[Project/Active] Original name",
                        "kind=ProjectFact confidence=Inferred description=Original description",
                        "tags=[\"old-tag\"] related=[\"old-related\"] supersedes=None",
                    ],
                ),
                (
                    new_prefix,
                    [
                        "[Global/Archived] Updated name",
                        "kind=Decision confidence=Confirmed description=Updated description",
                        "tags=[\"new-tag\"] related=[\"new-related\"] supersedes=Some(\"older-memory\")",
                    ],
                ),
            ] {
                for line in lines {
                    assert!(preview.contains(&format!("{prefix} {line}\n")), "{preview}");
                }
            }
        }
    }
}
