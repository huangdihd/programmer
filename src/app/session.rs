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

//! Session persistence: save, delete, and config persistence.

use super::App;
use crate::response::message_item::MessageItem;
use crate::session::{SessionManager, SessionSnapshot};
use crate::ui::components::conversation_panel::conversation_panel::ActivePhase;

use super::helpers;

/// Already-loaded startup data. Construction never reads session storage;
/// callers must obtain resumed snapshots while holding the session lock.
pub(crate) enum SessionSeed {
    Fresh { uuid: String },
    Restored(Box<SessionSnapshot>),
}

impl SessionSeed {
    /// The caller owns the session lock; errors must abort startup, not fall
    /// back to an empty session that could overwrite an unreadable archive.
    pub(crate) fn load(
        manager: &SessionManager,
        uuid: String,
    ) -> Result<Self, crate::session::SessionLoadError> {
        match manager.load(&uuid)? {
            Some(snapshot) => Ok(Self::Restored(Box::new(snapshot))),
            None => Ok(Self::Fresh { uuid }),
        }
    }
}

/// Track unsaved changes separately from permission to attempt an idle save.
/// Failed writes wait for a new change or an explicit save, never a timer.
#[derive(Default)]
pub(crate) struct PersistenceState {
    pending_attempt: bool,
    reported_error: Option<String>,
    pub(crate) load_error: Option<String>,
    revision: u64,
    writer: Option<SaveWorker>,
    #[cfg(test)]
    waiting_for_writer: Option<std::sync::mpsc::Sender<()>>,
}

enum SaveOutcome {
    Saved,
    Empty,
    Changed,
}

struct PendingSnapshot {
    session: SessionSnapshot,
    conversation: std::sync::Arc<std::sync::Mutex<crate::conversation::Conversation>>,
    length: usize,
    version: u64,
}

enum MaterializedSnapshot {
    Ready(Box<SessionSnapshot>),
    Empty,
    Changed,
}

impl PendingSnapshot {
    // Append-only changes leave the captured prefix intact. Any edit of that
    // prefix invalidates the entire attempt, never yielding a mixed snapshot.
    // Each lock covers only one item clone, not serialization or archive IO.
    fn materialize(mut self) -> Result<MaterializedSnapshot, String> {
        let mut items = Vec::with_capacity(self.length);
        for index in 0..self.length {
            let item = {
                let conversation = self.conversation.lock().unwrap();
                if conversation.mutation_version != self.version {
                    return Ok(MaterializedSnapshot::Changed);
                }
                conversation.items[index].clone()
            };
            items.push(item);
        }
        remove_transient_items(&mut items);
        let Some(text) = helpers::first_user_text(&items) else {
            return Ok(MaterializedSnapshot::Empty);
        };
        self.session.first_message = crate::session::truncate_first_line(&text, 80);
        self.session.session_memory = items.iter().rev().find_map(|item| match item {
            MessageItem::Compacted { summary } => {
                crate::memory::SessionMemory::from_summary(summary)
            }
            _ => None,
        });
        SessionManager::set_items(&mut self.session, items);
        Ok(MaterializedSnapshot::Ready(Box::new(self.session)))
    }
}

struct SaveWorker {
    revision: u64,
    receiver: std::sync::mpsc::Receiver<Result<SaveOutcome, String>>,
    handle: std::thread::JoinHandle<()>,
}

impl Drop for PersistenceState {
    fn drop(&mut self) {
        if let Some(worker) = self.writer.take() {
            let _ = worker.handle.join();
        }
    }
}

impl PersistenceState {
    fn ready(&self) -> bool {
        self.pending_attempt
    }

    fn mark_dirty(&mut self, dirty: &mut bool) {
        *dirty = true;
        self.revision = self.revision.wrapping_add(1);
        self.pending_attempt = true;
    }

    fn failed(&mut self, error: &str) -> bool {
        self.pending_attempt = false;
        if self.reported_error.as_deref() == Some(error) {
            return false;
        }
        self.reported_error = Some(error.to_owned());
        true
    }

    fn committed(&mut self, dirty: &mut bool) {
        *dirty = false;
        self.pending_attempt = false;
        self.reported_error = None;
    }
}

/// Mark the session as needing a save. Cheap: the actual disk write is deferred
/// to the next idle tick (see [`flush_if_dirty`]), so many state changes across
/// a single turn collapse into one save when the turn finishes.
pub(crate) fn mark_dirty(app: &mut App<'_>) {
    app.agent_loop
        .session
        .persistence
        .mark_dirty(&mut app.agent_loop.session.dirty);
}

/// Attempt a pending save once when no turn is in flight. Only a successful
/// write clears dirty; failures wait for a new change or explicit save.
/// Called from the tick handler, this debounces saves to turn boundaries:
/// while a response is streaming or tools are running the app is never idle, so
/// nothing is written until everything settles.
pub(crate) fn flush_if_dirty(app: &mut App<'_>) {
    collect_save(app, false);
    if app.agent_loop.session.dirty
        && app.agent_loop.session.persistence.ready()
        && app.agent_loop.session.persistence.writer.is_none()
        && app.ui.conversation_panel.receiving_response.is_none()
        && app.agent_loop.phase == ActivePhase::None
    {
        save_session(app);
    }
}

/// Persist the current conversation to the session file.
pub(crate) fn save_session(app: &mut App<'_>) {
    mark_dirty(app);
    if app.agent_loop.session.persistence.writer.is_some() {
        return;
    }
    app.agent_loop.session.persistence.pending_attempt = false;
    app.sync_todos_from_store();
    let snapshot = match capture_pending_snapshot(app) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return,
        Err(error) => {
            report_save_error(app, &error);
            return;
        }
    };
    let manager = app.agent_loop.session.mgr.as_ref().unwrap().clone();
    let revision = app.agent_loop.session.persistence.revision;
    let (sender, receiver) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let result = snapshot.materialize().and_then(|snapshot| match snapshot {
            MaterializedSnapshot::Changed => Ok(SaveOutcome::Changed),
            MaterializedSnapshot::Empty => Ok(SaveOutcome::Empty),
            MaterializedSnapshot::Ready(snapshot) => {
                let mut snapshot = finish_snapshot(&manager, *snapshot)?;
                manager.save(&mut snapshot)?;
                Ok(SaveOutcome::Saved)
            }
        });
        let _ = sender.send(result);
    });
    app.agent_loop.session.persistence.writer = Some(SaveWorker {
        revision,
        receiver,
        handle,
    });
}

pub(super) fn collect_save(app: &mut App<'_>, wait: bool) {
    let Some(worker) = app.agent_loop.session.persistence.writer.as_ref() else {
        return;
    };
    let result = if wait {
        #[cfg(test)]
        if let Some(sender) = app.agent_loop.session.persistence.waiting_for_writer.take() {
            sender.send(()).unwrap();
        }
        worker.receiver.recv().map_err(|_| ())
    } else {
        match worker.receiver.try_recv() {
            Ok(result) => Ok(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(()),
        }
    }
    .unwrap_or_else(|()| Err("session save worker stopped unexpectedly".into()));
    let worker = app.agent_loop.session.persistence.writer.take().unwrap();
    let _ = worker.handle.join();
    let current = worker.revision == app.agent_loop.session.persistence.revision;
    match result {
        Ok(SaveOutcome::Saved) => {
            app.agent_loop.session.did_save = true;
            if current {
                app.agent_loop
                    .session
                    .persistence
                    .committed(&mut app.agent_loop.session.dirty);
            }
        }
        Ok(SaveOutcome::Empty) => {}
        Ok(SaveOutcome::Changed) => mark_dirty(app),
        Err(error) => {
            let pending = app.agent_loop.session.persistence.pending_attempt;
            report_save_error(app, &error);
            if !current {
                app.agent_loop.session.persistence.pending_attempt = pending;
            }
        }
    }
}

fn report_save_error(app: &mut App<'_>, error: &str) {
    if app.agent_loop.session.persistence.failed(error) {
        app.agent_loop
            .session
            .conversation
            .lock()
            .unwrap()
            .add_error_string(format!("session save: {error}"));
        app.ui.conversation_panel.scroll_to_bottom();
    }
}

/// Persist the current session and report failures to callers that must not
/// proceed without a durable source snapshot (notably conversation forks).
pub(crate) fn save_session_checked(app: &mut App<'_>) -> Result<(), String> {
    if persist_session(app).inspect_err(|error| {
        app.agent_loop.session.persistence.failed(error);
    })? {
        Ok(())
    } else {
        Err("the current session has no persistable user input".to_string())
    }
}

pub(crate) fn persist_session(app: &mut App<'_>) -> Result<bool, String> {
    collect_save(app, true);
    // Explicit saves may attempt unchanged failed state. Consume the pending
    // attempt even for errors or empty snapshots, but acknowledge only writes.
    app.agent_loop.session.dirty = true;
    app.agent_loop.session.persistence.pending_attempt = false;
    app.sync_todos_from_store();
    let Some(mut snapshot) = build_snapshot(app)? else {
        return Ok(false);
    };
    let manager = app
        .agent_loop
        .session
        .mgr
        .as_ref()
        .ok_or("session persistence unavailable")?;
    commit_snapshot(
        manager,
        &mut snapshot,
        &mut app.agent_loop.session.persistence,
        &mut app.agent_loop.session.dirty,
    )?;
    app.agent_loop.session.did_save = true;
    Ok(true)
}

fn commit_snapshot(
    manager: &SessionManager,
    snapshot: &mut SessionSnapshot,
    retry: &mut PersistenceState,
    dirty: &mut bool,
) -> Result<(), String> {
    manager.save(snapshot)?;
    retry.committed(dirty);
    Ok(())
}

/// Build owned persisted data without acknowledging any pending changes.
fn build_snapshot(app: &App<'_>) -> Result<Option<SessionSnapshot>, String> {
    capture_snapshot(app)?
        .map(|snapshot| finish_snapshot(app.agent_loop.session.mgr.as_ref().unwrap(), snapshot))
        .transpose()
}

// Only fields not owned by the live UI are inherited from the archive. Reading
// and dropping its potentially huge message history belongs on the writer.
fn finish_snapshot(
    manager: &SessionManager,
    mut snapshot: SessionSnapshot,
) -> Result<SessionSnapshot, String> {
    if let Some(previous) = manager
        .load_metadata(&snapshot.uuid)
        .map_err(|error| error.to_string())?
    {
        snapshot.created_at = previous.created_at;
        snapshot.updated_at = previous.updated_at;
        snapshot.working_dir = previous.working_dir;
        snapshot.headless_pending = previous.headless_pending;
        if !previous.first_message.is_empty() {
            snapshot.first_message = previous.first_message;
        }
    }
    Ok(snapshot)
}

fn capture_snapshot(app: &App<'_>) -> Result<Option<SessionSnapshot>, String> {
    let Some(pending) = capture_pending_snapshot(app)? else {
        return Ok(None);
    };
    match pending.materialize()? {
        MaterializedSnapshot::Ready(snapshot) => Ok(Some(*snapshot)),
        MaterializedSnapshot::Empty => Ok(None),
        MaterializedSnapshot::Changed => Err("conversation changed while capturing session".into()),
    }
}

fn capture_pending_snapshot(app: &App<'_>) -> Result<Option<PendingSnapshot>, String> {
    if let Some(error) = &app.agent_loop.session.persistence.load_error {
        return Err(format!(
            "session restore failed; saving is blocked: {error}"
        ));
    }
    let conversation = app.agent_loop.session.conversation.clone();
    let (length, version, last_request_input_tokens) = {
        let conversation = conversation.lock().unwrap();
        (
            conversation.items.len(),
            conversation.mutation_version,
            conversation.last_request_input_tokens,
        )
    };
    if length == 0 {
        return Ok(None);
    }
    let Some(mgr) = &app.agent_loop.session.mgr else {
        // Transient/test sessions still treat display-only history as empty.
        // This fallback is never used by a configured session writer.
        if helpers::first_user_text(&conversation.lock().unwrap().items).is_none() {
            return Ok(None);
        }
        return Err("session persistence unavailable".to_string());
    };
    let mut session = mgr.create();
    session.uuid = app.agent_loop.session.uuid.clone();
    session.title = app.agent_loop.session.title.clone();
    session.history = app.ui.input_panel.history.clone();
    session.input_suggestion = app.ui.input_panel.suggestion().map(str::to_owned);
    session.work_mode = Some(app.agent_loop.session.work_mode);
    session.current_model = Some(app.agent_loop.session.current_model.clone());
    session.last_request_input_tokens = last_request_input_tokens;
    session.vision_enabled = app.agent_loop.session.vision_enabled;
    session.thinking_level = app.agent_loop.session.thinking_level;
    session.classifier_model_override = app.agent_loop.session.classifier_model_override.clone();
    session.compact_model_override = app.agent_loop.session.compact_model_override.clone();
    session.auto_compact_override = app.agent_loop.session.auto_compact_override.clone();
    session.compact_keep_recent_turns_override =
        app.agent_loop.session.compact_keep_recent_turns_override;
    session.todos = app
        .agent_loop
        .session
        .todo_store
        .lock()
        .unwrap()
        .todos
        .clone();
    session.activated_skills = app.agent_loop.skill_registry.activated_names().to_vec();
    session.skill_selection_saved = true;
    session.tasks = app.agent_loop.session.tasks.persist_all();
    session.agents = app.agent_loop.session.agents.persist_all();
    session.file_snapshots = app.security.snapshot().persisted_snapshots();
    Ok(Some(PendingSnapshot {
        session,
        conversation,
        length,
        version,
    }))
}

fn remove_transient_items(items: &mut Vec<MessageItem>) {
    items.retain(|item| !super::events::is_quit_confirmation_warning(item));
}

/// Write the current config back to `config.toml` atomically.
pub(crate) fn persist_config(app: &mut App<'_>) {
    let Some(config_dir) = dirs::config_dir() else {
        app.agent_loop
            .session
            .conversation
            .lock()
            .unwrap()
            .add_error_string("cannot locate the config directory");
        app.ui.conversation_panel.scroll_to_bottom();
        return;
    };
    let dir = config_dir.join("programmer");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("config.toml");
    let result = toml::to_string(&app.config)
        .map_err(|e| format!("serialize config: {e}"))
        .and_then(|s| {
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, &s).map_err(|e| format!("write {}: {e}", tmp.display()))?;
            std::fs::rename(&tmp, &path).map_err(|e| format!("rename to {}: {e}", path.display()))
        });
    if let Err(e) = result {
        app.agent_loop
            .session
            .conversation
            .lock()
            .unwrap()
            .add_error_string(format!("failed to save config: {e}"));
        app.ui.conversation_panel.scroll_to_bottom();
    }
}

/// Delete the session file and start a fresh session with a new UUID.
pub(crate) fn delete_session(app: &mut App<'_>) {
    collect_save(app, true);
    app.ui.active_suggestion_operation_id = None;
    if let Some(cancel) = app.ui.input_suggestion_cancel.take() {
        cancel.cancel();
    }
    app.ui.input_panel.clear_suggestion();
    app.agent_loop.session.title.clear();
    app.agent_loop.session.title_generation_started = false;
    app.agent_loop.session.title_generation_id =
        app.agent_loop.session.title_generation_id.wrapping_add(1);
    if let Some(store) = &app.agent_loop.session.checkpoint_store {
        let _ = store.lock().unwrap().delete_all();
    }
    if let Some(mgr) = &app.agent_loop.session.mgr {
        let _ = mgr.delete(&app.agent_loop.session.uuid);
        let new_session = mgr.create();
        app.agent_loop.session.uuid = new_session.uuid;
        app.agent_loop.session.persistence = PersistenceState::default();
    }
    app.agent_loop.session.checkpoint_store =
        crate::checkpoint::CheckpointStore::for_session(&app.agent_loop.session.uuid)
            .map(|store| std::sync::Arc::new(std::sync::Mutex::new(store)));
    app.agent_loop.current_checkpoint_id = None;
}

#[cfg(test)]
mod tests {
    use super::remove_transient_items;
    use crate::app::events::QUIT_CONFIRM_WARNING;
    use crate::response::message_item::MessageItem;

    /// Run with PROGRAMMER_TEST_CONFIG_DIR pointing inside the repository.
    #[tokio::test]
    #[ignore]
    async fn benchmark_large_session_save() {
        use async_openai::types::responses::{
            InputMessage, InputRole, MessageItem as ApiMessageItem,
        };
        let mut configuration = crate::config::programmer_config::ProgrammerConfig::default();
        configuration.providers.clear();
        configuration.memory.dream_enabled = false;
        let mut app = crate::app::App::new(
            configuration,
            super::SessionSeed::Fresh {
                uuid: "large-save-benchmark".into(),
            },
            None,
            Vec::new(),
            false,
            "test".into(),
        )
        .await;
        let directory = std::path::PathBuf::from("target/session-save-benchmark");
        app.agent_loop.session.mgr = Some(crate::session::SessionManager::for_test(directory));
        {
            let mut conversation = app.agent_loop.session.conversation.lock().unwrap();
            conversation.add_input_message(ApiMessageItem::Input(InputMessage {
                content: vec![async_openai::types::responses::InputContent::InputText(
                    "benchmark".into(),
                )],
                role: InputRole::User,
                status: None,
            }));
            for index in 0..2874 {
                conversation.add_output(async_openai::types::responses::OutputItem::FunctionCall(
                    async_openai::types::responses::FunctionToolCall {
                        arguments: "{}".into(),
                        call_id: format!("benchmark-{index}"),
                        namespace: None,
                        name: "command".into(),
                        id: None,
                        status: None,
                    },
                ));
                conversation.items.push(MessageItem::ToolOutput {
                    output: async_openai::types::responses::FunctionCallOutputItemParam {
                        call_id: format!("benchmark-{index}"),
                        id: None,
                        status: None,
                        output: async_openai::types::responses::FunctionCallOutput::Text(
                            "x".repeat(if index == 0 { 450_000 } else { 5500 }),
                        ),
                    },
                    failed: false,
                    approval_label: None,
                });
            }
            for _ in 0..800 {
                conversation.add_info_string("x".repeat(5000));
            }
        }
        super::save_session_checked(&mut app).unwrap();
        let started = std::time::Instant::now();
        super::persist_session(&mut app).unwrap();
        eprintln!("20MB synchronous save baseline UI: {:?}", started.elapsed());
        super::mark_dirty(&mut app);
        let started = std::time::Instant::now();
        super::flush_if_dirty(&mut app);
        eprintln!("20MB idle save UI: {:?}", started.elapsed());
        super::collect_save(&mut app, true);
        let started = std::time::Instant::now();
        super::save_session(&mut app);
        eprintln!(
            "20MB send-path save UI (idle writer): {:?}",
            started.elapsed()
        );
        super::collect_save(&mut app, true);
        for count in [2000, 8000] {
            let mut conversation = crate::conversation::Conversation::new();
            conversation.add_input_message(ApiMessageItem::Input(InputMessage {
                content: vec![async_openai::types::responses::InputContent::InputText(
                    "benchmark".into(),
                )],
                role: InputRole::User,
                status: None,
            }));
            for _ in 1..count {
                conversation.add_info_string("x".repeat(2500));
            }
            let shared = std::sync::Arc::new(std::sync::Mutex::new(conversation));
            let original = std::mem::replace(&mut app.agent_loop.session.conversation, shared);
            let started = std::time::Instant::now();
            for _ in 0..100 {
                std::hint::black_box(super::capture_pending_snapshot(&app).unwrap());
            }
            eprintln!(
                "{count} items metadata capture average: {:?}",
                started.elapsed() / 100
            );
            super::mark_dirty(&mut app);
            let started = std::time::Instant::now();
            super::flush_if_dirty(&mut app);
            eprintln!(
                "{count} items tick save submission: {:?}",
                started.elapsed()
            );
            super::collect_save(&mut app, true);
            app.agent_loop.session.conversation = original;
        }
        let started = std::time::Instant::now();
        super::super::diagnostics::maybe_seed_diagnostics_baseline(&mut app);
        eprintln!("diagnostics baseline submission: {:?}", started.elapsed());
        if let Some(store) = &app.agent_loop.session.checkpoint_store {
            let started = std::time::Instant::now();
            store
                .lock()
                .unwrap()
                .begin("benchmark checkpoint".into(), 3675, Vec::new())
                .unwrap();
            eprintln!("checkpoint begin: {:?}", started.elapsed());
        }
        let started = std::time::Instant::now();
        let input = app
            .agent_loop
            .session
            .conversation
            .lock()
            .unwrap()
            .to_input_param("test/model", None, None, None);
        eprintln!(
            "request input construction (runner, not UI): {:?}",
            started.elapsed()
        );
        let started = std::time::Instant::now();
        std::hint::black_box(serde_json::to_vec(&input).unwrap());
        eprintln!(
            "request input serialization (runner, not UI): {:?}",
            started.elapsed()
        );
        app.ui.input_panel.set_content("benchmark follow-up");
        let started = std::time::Instant::now();
        super::super::commands::MEASURE_SEND.set(true);
        super::super::commands::send_message(&mut app).await;
        super::super::commands::MEASURE_SEND.set(false);
        eprintln!(
            "20MB send_message UI (no provider): {:?}",
            started.elapsed()
        );
        super::collect_save(&mut app, true);
    }

    #[test]
    fn captured_prefix_ignores_appends_and_rejects_in_place_changes() {
        let mut conversation = crate::conversation::Conversation::new();
        conversation.add_info_string("original");
        let length = conversation.items.len();
        let version = conversation.mutation_version;
        conversation.add_info_string("later");
        assert_eq!(conversation.mutation_version, version);
        assert!(
            matches!(&conversation.items[..length], [MessageItem::Info(text)] if text == "original")
        );
        conversation.insert_info_string(0, "inserted");
        assert_ne!(conversation.mutation_version, version);
        let version = conversation.mutation_version;
        conversation.truncate(0);
        assert_ne!(conversation.mutation_version, version);
    }

    #[tokio::test]
    async fn blocked_save_does_not_block_ticks_or_acknowledge_new_changes() {
        let mut configuration = crate::config::programmer_config::ProgrammerConfig::default();
        configuration.providers.clear();
        configuration.memory.dream_enabled = false;
        let mut app = crate::app::App::new(
            configuration,
            super::SessionSeed::Fresh {
                uuid: "blocked-save".into(),
            },
            None,
            Vec::new(),
            false,
            "test".into(),
        )
        .await;
        let (release, blocked) = std::sync::mpsc::channel();
        let (sender, receiver) = std::sync::mpsc::channel();
        super::mark_dirty(&mut app);
        let revision = app.agent_loop.session.persistence.revision;
        let handle = std::thread::spawn(move || {
            blocked.recv().unwrap();
            sender.send(Ok(super::SaveOutcome::Saved)).unwrap();
        });
        app.agent_loop.session.persistence.writer = Some(super::SaveWorker {
            revision,
            receiver,
            handle,
        });
        for _ in 0..10 {
            super::mark_dirty(&mut app);
            super::flush_if_dirty(&mut app);
        }
        assert!(app.agent_loop.session.persistence.writer.is_some());
        assert!(app.agent_loop.session.dirty);
        let pending_revision = app.agent_loop.session.persistence.revision;
        for _ in 0..10 {
            super::flush_if_dirty(&mut app);
        }
        assert_eq!(
            app.agent_loop.session.persistence.revision,
            pending_revision
        );
        release.send(()).unwrap();
        super::collect_save(&mut app, true);
        assert!(app.agent_loop.session.dirty);
        assert!(app.agent_loop.session.persistence.ready());
        assert!(app.agent_loop.session.did_save);
    }

    async fn persistence_test_app() -> crate::app::App<'static> {
        let mut app = super::super::commands::tests::command_test_app().await;
        let directory = std::path::PathBuf::from("target/session-writer-tests")
            .join(uuid::Uuid::new_v4().to_string());
        app.agent_loop.session.mgr = Some(crate::session::SessionManager::for_test(directory));
        app.agent_loop
            .session
            .conversation
            .lock()
            .unwrap()
            .add_input_message(async_openai::types::responses::MessageItem::Input(
                async_openai::types::responses::InputMessage {
                    content: vec![async_openai::types::responses::InputContent::InputText(
                        "original".into(),
                    )],
                    role: async_openai::types::responses::InputRole::User,
                    status: None,
                },
            ));
        app
    }

    fn install_blocked_writer(app: &mut crate::app::App<'_>) -> std::sync::mpsc::Sender<()> {
        super::mark_dirty(app);
        app.agent_loop.session.persistence.pending_attempt = false;
        let pending = super::capture_pending_snapshot(app).unwrap().unwrap();
        let manager = app.agent_loop.session.mgr.as_ref().unwrap().clone();
        let revision = app.agent_loop.session.persistence.revision;
        let (release, blocked) = std::sync::mpsc::channel();
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            blocked.recv().unwrap();
            let super::MaterializedSnapshot::Ready(snapshot) = pending.materialize().unwrap()
            else {
                panic!("captured prefix must remain valid");
            };
            let mut snapshot = super::finish_snapshot(&manager, *snapshot).unwrap();
            manager.save(&mut snapshot).unwrap();
            sender.send(Ok(super::SaveOutcome::Saved)).unwrap();
        });
        app.agent_loop.session.persistence.writer = Some(super::SaveWorker {
            revision,
            receiver,
            handle,
        });
        release
    }

    fn saved_text(app: &crate::app::App<'_>) -> String {
        let snapshot = app
            .agent_loop
            .session
            .mgr
            .as_ref()
            .unwrap()
            .load(&app.agent_loop.session.uuid)
            .unwrap()
            .unwrap();
        format!("{:?}", crate::session::SessionManager::into_items(snapshot))
    }

    #[tokio::test]
    async fn latest_wins_writes_only_original_and_latest_state() {
        let mut app = persistence_test_app().await;
        let release = install_blocked_writer(&mut app);
        let writer_id = app
            .agent_loop
            .session
            .persistence
            .writer
            .as_ref()
            .unwrap()
            .handle
            .thread()
            .id();
        for index in 0..10 {
            app.agent_loop.session.title = format!("revision {index}");
            app.agent_loop
                .session
                .conversation
                .lock()
                .unwrap()
                .add_info_string(format!("append {index}"));
            super::save_session(&mut app);
            assert_eq!(
                app.agent_loop
                    .session
                    .persistence
                    .writer
                    .as_ref()
                    .unwrap()
                    .handle
                    .thread()
                    .id(),
                writer_id
            );
        }
        release.send(()).unwrap();
        super::collect_save(&mut app, true);
        assert!(!saved_text(&app).contains("append"));
        assert!(app.agent_loop.session.dirty);
        super::flush_if_dirty(&mut app);
        super::collect_save(&mut app, true);
        assert!(saved_text(&app).contains("append 9"));
        let snapshot = app
            .agent_loop
            .session
            .mgr
            .as_ref()
            .unwrap()
            .load(&app.agent_loop.session.uuid)
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.title, "revision 9");
        assert!(!app.agent_loop.session.dirty);
        super::flush_if_dirty(&mut app);
        assert!(app.agent_loop.session.persistence.writer.is_none());
    }

    #[tokio::test]
    async fn final_save_drains_writer_before_writing_exit_state() {
        let mut app = persistence_test_app().await;
        let release = install_blocked_writer(&mut app);
        app.agent_loop
            .session
            .conversation
            .lock()
            .unwrap()
            .add_info_string("exit state");
        super::mark_dirty(&mut app);
        let (waiting, entered_wait) = std::sync::mpsc::channel();
        app.agent_loop.session.persistence.waiting_for_writer = Some(waiting);
        let releaser = std::thread::spawn(move || {
            entered_wait.recv().unwrap();
            release.send(()).unwrap();
        });
        assert!(super::persist_session(&mut app).unwrap());
        releaser.join().unwrap();
        assert!(app.agent_loop.session.persistence.writer.is_none());
        assert!(!app.agent_loop.session.dirty);
        assert!(saved_text(&app).contains("exit state"));
    }

    #[tokio::test]
    async fn pending_snapshot_rejects_modified_history_without_writing_mixed_data() {
        let app = persistence_test_app().await;
        let pending = super::capture_pending_snapshot(&app).unwrap().unwrap();
        app.agent_loop
            .session
            .conversation
            .lock()
            .unwrap()
            .insert_info_string(0, "changed");
        assert!(matches!(
            pending.materialize().unwrap(),
            super::MaterializedSnapshot::Changed
        ));
        assert!(
            app.agent_loop
                .session
                .mgr
                .as_ref()
                .unwrap()
                .load(&app.agent_loop.session.uuid)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn persistence_new_change_after_commit_can_be_saved_again() {
        let mut persistence = super::PersistenceState::default();
        let mut dirty = false;
        persistence.mark_dirty(&mut dirty);
        persistence.committed(&mut dirty);
        persistence.mark_dirty(&mut dirty);
        assert!(dirty);
        assert!(persistence.ready());
    }

    #[tokio::test]
    async fn hydration_restores_one_loaded_snapshot_without_reading_disk_again() {
        use crate::session::{AutoCompactOverride, ModelOverride, SessionManager};
        let directory =
            std::env::temp_dir().join(format!("programmer-hydration-{}", uuid::Uuid::new_v4()));
        let manager = SessionManager::for_test(directory.clone());
        let mut snapshot = manager.create();
        snapshot.title = "loaded title".into();
        snapshot.history = vec!["previous input".into()];
        snapshot.work_mode = Some(crate::classifier::WorkMode::Plan);
        snapshot.vision_enabled = true;
        snapshot.thinking_level = crate::thinking::ThinkingLevel::High;
        snapshot.classifier_model_override = ModelOverride::Current;
        snapshot.compact_model_override = ModelOverride::Model("offline/compact".into());
        snapshot.auto_compact_override = AutoCompactOverride::Tokens(3210);
        snapshot.compact_keep_recent_turns_override = Some(7);
        snapshot.last_request_input_tokens = Some(456);
        snapshot.skill_selection_saved = true;
        snapshot.activated_skills.clear();
        let mut todos = crate::todos::TodoList::default();
        todos.add("restored todo".into(), None);
        snapshot.todos = todos.todos;
        snapshot.tasks.push(crate::tasks::PersistedTask {
            id: 17,
            name: "restored task".into(),
            command: "echo example".into(),
            status: "running".into(),
            termination_reason: None,
            exit_code: None,
            elapsed_secs: 5,
            output: "old output".into(),
        });
        manager.save(&mut snapshot).unwrap();
        let lock = manager.try_lock(&snapshot.uuid).unwrap();
        let seed = super::SessionSeed::load(&manager, snapshot.uuid.clone()).unwrap();
        // A constructor re-read would fail or lose every restored setting.
        std::fs::write(manager.session_path(&snapshot.uuid), b"not JSON").unwrap();
        let mut configuration = crate::config::programmer_config::ProgrammerConfig::default();
        configuration.providers.clear();
        configuration.vision_enabled = false;
        configuration.memory.dream_enabled = false;
        let mut app = crate::app::App::new(
            configuration,
            seed,
            Some(manager),
            Vec::new(),
            false,
            "test".into(),
        )
        .await;
        let session = &app.agent_loop.session;
        assert_eq!(session.uuid, snapshot.uuid);
        assert_eq!(session.title, "loaded title");
        assert_eq!(session.work_mode, crate::classifier::WorkMode::Plan);
        assert!(session.vision_enabled);
        assert_eq!(session.thinking_level, crate::thinking::ThinkingLevel::High);
        assert_eq!(session.classifier_model_override, ModelOverride::Current);
        assert_eq!(
            session.compact_model_override,
            ModelOverride::Model("offline/compact".into())
        );
        assert_eq!(
            session.auto_compact_override,
            AutoCompactOverride::Tokens(3210)
        );
        assert_eq!(session.compact_keep_recent_turns_override, Some(7));
        assert_eq!(
            session
                .conversation
                .lock()
                .unwrap()
                .last_request_input_tokens,
            Some(456)
        );
        assert_eq!(
            session.todo_store.lock().unwrap().todos[0].title,
            "restored todo"
        );
        let tasks = session.tasks.persist_all();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, 17);
        assert_eq!(tasks[0].status, "killed");
        assert_eq!(tasks[0].output, "old output");
        assert_eq!(app.ui.input_panel.history, ["previous input"]);
        assert!(app.agent_loop.skill_registry.activated_names().is_empty());
        app.agent_loop
            .session
            .conversation
            .lock()
            .unwrap()
            .add_input_message(async_openai::types::responses::MessageItem::Input(
                async_openai::types::responses::InputMessage {
                    content: vec![async_openai::types::responses::InputContent::InputText(
                        "new input".into(),
                    )],
                    role: async_openai::types::responses::InputRole::User,
                    status: None,
                },
            ));
        app.ui.conversation_panel.scroll_to_bottom();
        assert!(super::save_session_checked(&mut app).is_err());
        let manager = app.agent_loop.session.mgr.as_ref().unwrap();
        assert_eq!(
            std::fs::read(manager.session_path(&snapshot.uuid)).unwrap(),
            b"not JSON"
        );
        drop(app);
        drop(lock);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn hydration_preserves_legacy_skill_defaults_and_explicit_selection() {
        let directory = std::env::temp_dir().join(format!(
            "programmer-hydration-skills-{}",
            uuid::Uuid::new_v4()
        ));
        let manager = crate::session::SessionManager::for_test(directory);
        let selected = crate::skills::INITIALIZE_PROJECT_SKILL.to_string();
        for selection in [None, Some(vec![selected.clone()])] {
            let mut snapshot = manager.create();
            snapshot.activated_skills = selection.clone().unwrap_or_default();
            // Legacy files with nonempty activation also restore that selection.
            snapshot.skill_selection_saved = false;
            let mut configuration = crate::config::programmer_config::ProgrammerConfig::default();
            configuration.providers.clear();
            configuration.memory.dream_enabled = false;
            let app = crate::app::App::new(
                configuration,
                super::SessionSeed::Restored(Box::new(snapshot)),
                None,
                Vec::new(),
                false,
                "test".into(),
            )
            .await;
            let skills = &app.agent_loop.skill_registry;
            match selection {
                Some(expected) => assert_eq!(skills.activated_names(), expected),
                None => assert_eq!(skills.activated_names().len(), skills.names().len()),
            }
        }
    }

    #[test]
    fn hydration_load_error_preserves_archive_and_missing_session_is_fresh() {
        let directory = std::env::temp_dir().join(format!(
            "programmer-hydration-error-{}",
            uuid::Uuid::new_v4()
        ));
        let manager = crate::session::SessionManager::for_test(directory.clone());
        let uuid = uuid::Uuid::new_v4().to_string();
        assert!(matches!(
            super::SessionSeed::load(&manager, uuid.clone()).unwrap(),
            super::SessionSeed::Fresh { .. }
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = manager.session_path(&uuid);
        std::fs::write(&path, b"broken archive").unwrap();
        let lock = manager.try_lock(&uuid).unwrap();
        assert!(super::SessionSeed::load(&manager, uuid).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"broken archive");
        drop(lock);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn persistence_empty_session_without_manager_is_a_silent_noop() {
        let mut configuration = crate::config::programmer_config::ProgrammerConfig::default();
        configuration.providers.clear();
        let mut app = crate::app::App::new(
            configuration,
            crate::app::session::SessionSeed::Fresh {
                uuid: "empty-save-test".to_string(),
            },
            None,
            Vec::new(),
            false,
            "test".to_string(),
        )
        .await;
        assert!(app.agent_loop.session.mgr.is_none());
        app.agent_loop.session.conversation.lock().unwrap().clear();
        app.ui.conversation_panel.clear_view();
        super::mark_dirty(&mut app);
        super::save_session(&mut app);
        assert!(app.ui.conversation_panel.items_snapshot().is_empty());
        assert!(app.agent_loop.session.persistence.reported_error.is_none());
        assert!(app.agent_loop.session.dirty);
        assert!(!app.agent_loop.session.did_save);
        assert!(!app.agent_loop.session.persistence.ready());
        assert_eq!(
            super::save_session_checked(&mut app).unwrap_err(),
            "the current session has no persistable user input"
        );
        assert!(app.agent_loop.session.dirty);
        assert!(!app.agent_loop.session.persistence.ready());
    }

    #[test]
    fn persistence_commit_failure_keeps_dirty_until_real_write_succeeds() {
        let directory = std::env::temp_dir().join(format!(
            "programmer-commit-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manager = crate::session::SessionManager::for_test(directory.clone());
        let mut snapshot = manager.create();
        let mut retry = super::PersistenceState::default();
        let mut dirty = true;
        std::fs::write(&directory, b"not a directory").unwrap();
        assert!(super::commit_snapshot(&manager, &mut snapshot, &mut retry, &mut dirty).is_err());
        assert!(dirty);
        std::fs::remove_file(&directory).unwrap();
        super::commit_snapshot(&manager, &mut snapshot, &mut retry, &mut dirty).unwrap();
        assert!(!dirty);
        assert!(manager.load(&snapshot.uuid).unwrap().is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn persistence_failed_save_stays_dirty_and_waits_for_new_change() {
        let mut retry = super::PersistenceState::default();
        let mut dirty = false;
        assert!(!retry.ready());
        retry.mark_dirty(&mut dirty);
        assert!(retry.ready());
        assert!(retry.failed("disk full"));
        assert!(dirty);
        assert!(!retry.ready());
        assert!(!retry.failed("disk full"));
        assert!(retry.failed("permission denied"));
        retry.mark_dirty(&mut dirty);
        assert!(retry.ready());
        assert_eq!(retry.reported_error.as_deref(), Some("permission denied"));
        retry.committed(&mut dirty);
        assert!(!dirty);
        assert!(!retry.ready());
        assert!(retry.reported_error.is_none());
        assert!(retry.failed("disk full"));
    }

    #[tokio::test]
    async fn persistence_idle_ticks_do_not_retry_but_new_changes_and_explicit_saves_do() {
        use async_openai::types::responses::{
            InputMessage, InputRole, MessageItem as ApiMessageItem,
        };

        let mut configuration = crate::config::programmer_config::ProgrammerConfig::default();
        configuration.providers.clear();
        let mut app = crate::app::App::new(
            configuration,
            crate::app::session::SessionSeed::Fresh {
                uuid: "save-attempt-test".to_string(),
            },
            None,
            Vec::new(),
            false,
            "test".to_string(),
        )
        .await;
        let directory =
            std::env::temp_dir().join(format!("programmer-save-attempt-{}", uuid::Uuid::new_v4()));
        app.agent_loop.session.mgr =
            Some(crate::session::SessionManager::for_test(directory.clone()));
        app.agent_loop.session.persistence = super::PersistenceState::default();
        app.agent_loop
            .session
            .conversation
            .lock()
            .unwrap()
            .add_input_message(ApiMessageItem::Input(InputMessage {
                content: vec![async_openai::types::responses::InputContent::InputText(
                    async_openai::types::responses::InputTextContent {
                        text: "persist me".to_string(),
                    },
                )],
                role: InputRole::User,
                status: None,
            }));
        app.ui.conversation_panel.scroll_to_bottom();
        std::fs::write(&directory, b"not a directory").unwrap();
        super::mark_dirty(&mut app);
        super::flush_if_dirty(&mut app);
        super::collect_save(&mut app, true);
        assert!(app.agent_loop.session.dirty);
        assert!(app.agent_loop.session.persistence.reported_error.is_some());
        let item_count = app.ui.conversation_panel.items_snapshot().len();
        std::fs::remove_file(&directory).unwrap();

        for _ in 0..10 {
            super::flush_if_dirty(&mut app);
        }
        assert!(
            !directory.exists(),
            "idle ticks must not attempt another write"
        );
        assert!(app.agent_loop.session.dirty);
        assert!(app.agent_loop.session.persistence.reported_error.is_some());
        assert_eq!(app.ui.conversation_panel.items_snapshot().len(), item_count);

        super::mark_dirty(&mut app);
        super::flush_if_dirty(&mut app);
        super::collect_save(&mut app, true);
        assert!(!app.agent_loop.session.dirty);
        assert!(app.agent_loop.session.persistence.reported_error.is_none());
        assert!(app.agent_loop.session.did_save);

        // A checked save must also consume the pending attempt on failure.
        app.agent_loop.session.persistence.load_error = Some("restore failed".to_string());
        super::mark_dirty(&mut app);
        assert!(super::save_session_checked(&mut app).is_err());
        assert!(app.agent_loop.session.dirty);
        assert!(!app.agent_loop.session.persistence.ready());
        assert!(app.agent_loop.session.persistence.reported_error.is_some());
        app.agent_loop.session.persistence.load_error = None;
        super::save_session_checked(&mut app).unwrap();
        assert!(!app.agent_loop.session.dirty);
        assert!(app.agent_loop.session.persistence.reported_error.is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn quit_confirmation_warning_is_not_persisted() {
        let mut items = vec![
            MessageItem::Warning(QUIT_CONFIRM_WARNING.to_string()),
            MessageItem::Warning("keep this warning".to_string()),
        ];

        remove_transient_items(&mut items);

        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            MessageItem::Warning(text) if text == "keep this warning"
        ));
    }
}
