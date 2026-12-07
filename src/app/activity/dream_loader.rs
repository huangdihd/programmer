//! One in-flight load per panel; explicit refresh supersedes rather than overlaps work.
use super::*;
use crate::memory::dream::DreamHistoryCache;
use std::sync::mpsc::{self, Receiver};

type LoadResult = Result<DreamSnapshot, String>;
type Completion = (u64, DreamHistoryCache, LoadResult);

struct DreamSnapshot {
    entries: Vec<ActivityEntry>,
    presentations: BTreeMap<String, DreamPresentation>,
    subtitle: String,
    warning: Option<String>,
}

#[derive(Default)]
pub(super) struct DreamLoader {
    generation: u64,
    receiver: Option<Receiver<Completion>>,
    cache: DreamHistoryCache,
    requested: bool,
    completed: Option<Instant>,
}

impl DreamLoader {
    pub(super) fn refresh(
        &mut self,
        panel: &mut ActivityPanel,
        session_only: bool,
        session_id: &str,
    ) {
        self.generation += 1;
        self.requested = true;
        self.tick(panel, session_only, session_id);
    }

    pub(super) fn tick(&mut self, panel: &mut ActivityPanel, session_only: bool, session_id: &str) {
        self.poll(panel);
        if panel.is_confirming() || self.receiver.is_some() {
            return;
        }
        if !self.requested
            && self
                .completed
                .is_some_and(|time| time.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        let session_id = session_id.to_owned();
        self.start(move |cache| load(session_only, &session_id, cache));
    }

    fn poll(&mut self, panel: &mut ActivityPanel) {
        if panel.is_confirming() {
            return;
        }
        let Some(receiver) = &self.receiver else {
            return;
        };
        let completion = match receiver.try_recv() {
            Ok(completion) => completion,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.receiver = None;
                self.completed = Some(Instant::now());
                panel.set_dream_loading(false);
                panel.show_notice("Unable to refresh activity: Dream loader disconnected".into());
                return;
            }
        };
        self.receiver = None;
        self.completed = Some(Instant::now());
        let (generation, cache, result) = completion;
        self.cache = cache;
        if generation != self.generation {
            return;
        }
        panel.set_dream_loading(false);
        match result {
            Ok(snapshot) => {
                panel.replace_entries(snapshot.entries);
                panel.set_dream_context(snapshot.subtitle, snapshot.warning);
                panel.set_dream_presentations(snapshot.presentations);
            }
            Err(error) => panel.show_notice(format!("Unable to refresh activity: {error}")),
        }
    }

    fn start(
        &mut self,
        loader: impl FnOnce(&mut DreamHistoryCache) -> LoadResult + Send + 'static,
    ) {
        let (sender, receiver) = mpsc::channel();
        let mut cache = std::mem::take(&mut self.cache);
        let generation = self.generation;
        self.requested = false;
        self.receiver = Some(receiver);
        std::thread::spawn(move || {
            let result = loader(&mut cache);
            // Closing the panel drops its receiver; completion is intentionally disposable.
            let _ = sender.send((generation, cache, result));
        });
    }
}

fn load(session_only: bool, session_id: &str, cache: &mut DreamHistoryCache) -> LoadResult {
    let manager = crate::memory::MemoryManager::for_current_dir()?;
    let mut dream_presentations = BTreeMap::new();
    let mut records = manager.dream_history_list_cached(cache)?;
    let timestamps: BTreeMap<_, _> = records
        .iter()
        .map(|record| (record.run_id.clone(), record.created_at))
        .collect();
    records.retain(|record| {
        !session_only
            || record
                .sources
                .iter()
                .any(|source| source.session_id == session_id)
    });
    records.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.run_id.cmp(&left.run_id))
    });
    let queue = manager.dream_queue_snapshot();
    let queued_sessions = queue.as_ref().ok().map(|sources| {
        sources
            .iter()
            .filter(|source| !session_only || source.session_id == session_id)
            .map(|source| &source.session_id)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    });
    let queue_label = queued_sessions
        .map(|count| format!("{count} sessions queued"))
        .unwrap_or_else(|| "queue unavailable".into());
    let warning = dream::recent_failures(&records, queued_sessions);
    let subtitle = format!(
        "{} · {} runs · {queue_label}",
        manager.dream_workspace_label(),
        records.len()
    );
    let mut entries = Vec::new();
    for group in dream::groups(&records) {
        let record = group[0];
        let mut presentation = dream_presentation(record);
        let mut entry = dream_entry(record.clone());
        if let Some(time) = record
            .original_run_id
            .as_ref()
            .and_then(|id| timestamps.get(id))
            && record.status == DreamRunStatus::RolledBack
        {
            entry.summary = format!("Undid the run from {}", relative_time_label(*time));
        }
        if let Some(time) = record
            .rollback_run_id
            .as_ref()
            .and_then(|id| timestamps.get(id))
        {
            entry.summary = format!(
                "Undone {} · was {}",
                relative_time_label(*time),
                dream::changes(record).0
            );
            append_dream_lines(
                &mut presentation.detail_lines,
                &format!("Undone {}.", relative_time_label(*time)),
                palette::MUTED,
            );
        }
        if group.len() > 1 {
            presentation.status.push_str(&format!(" ×{}", group.len()));
            entry.title = format!("{} · {}", presentation.status, presentation.relative_time);
            append_dream_lines(&mut presentation.detail_lines, "\nAttempts", palette::TEXT);
            for attempt in &group {
                append_dream_lines(
                    &mut presentation.detail_lines,
                    &format!(
                        "  {:<9}{}",
                        relative_time_label(attempt.created_at),
                        dream::failure_reason(attempt.status, attempt.error.as_deref(), None).short
                    ),
                    palette::TEXT,
                );
            }
            presentation.session_count = group
                .iter()
                .flat_map(|attempt| &attempt.sources)
                .map(|source| &source.session_id)
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            entry.summary = format!(
                "{} · {} sessions",
                dream::failure_reason(record.status, record.error.as_deref(), None).short,
                presentation.session_count
            );
            presentation.sources = group
                .iter()
                .map(|attempt| dream_presentation(attempt).sources)
                .collect::<Vec<_>>()
                .join("\n");
            presentation.metadata = group
                .iter()
                .map(|attempt| dream_presentation(attempt).metadata)
                .collect::<Vec<_>>()
                .join("\n\n");
            let raw_errors = group
                .iter()
                .filter_map(|attempt| {
                    attempt
                        .error
                        .as_ref()
                        .map(|error| format!("{}\n{error}", time_label(attempt.created_at)))
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            presentation.raw_error = (!raw_errors.is_empty()).then_some(raw_errors);
        }
        if dream::failure_key(record).is_some() || record.status == DreamRunStatus::Preview {
            let message = match &queue {
                Ok(pending) => {
                    let count = dream::queued_source_sessions(&group, pending);
                    if count == 0 {
                        "No source sessions from this run are currently queued.".into()
                    } else if group
                        .iter()
                        .all(|attempt| attempt.before.is_empty() && attempt.after.is_empty())
                        && record.status != DreamRunStatus::Preview
                    {
                        format!(
                            "Nothing was changed. The {count} sessions stay queued and are retried on the next run."
                        )
                    } else {
                        format!("{count} source sessions are still queued.")
                    }
                }
                Err(_) => {
                    "Queue status unavailable; source sessions may or may not still be queued."
                        .into()
                }
            };
            append_dream_lines(
                &mut presentation.detail_lines,
                &format!("\n{message}"),
                palette::MUTED,
            );
        }
        presentation.searchable_text = group
            .iter()
            .map(|attempt| dream::search_text(attempt))
            .collect::<Vec<_>>()
            .join("\n");
        dream_presentations.insert(record.run_id.clone(), presentation);
        entries.push(entry);
    }
    Ok(DreamSnapshot {
        entries,
        presentations: dream_presentations,
        subtitle,
        warning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn entry(id: &str) -> ActivityEntry {
        ActivityEntry {
            id: id.into(),
            title: id.into(),
            summary: String::new(),
            details: String::new(),
            from: None,
            to: None,
            rollback_allowed: true,
        }
    }
    fn snapshot(id: &str) -> LoadResult {
        Ok(DreamSnapshot {
            entries: vec![entry(id)],
            presentations: BTreeMap::new(),
            subtitle: id.into(),
            warning: None,
        })
    }
    fn panel() -> ActivityPanel {
        ActivityPanel::new(
            "Dream".into(),
            ActivityMode::Dream,
            "session".into(),
            vec![entry("before")],
        )
    }
    fn await_completion(loader: &mut DreamLoader) {
        let completion = loader
            .receiver
            .as_ref()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let (sender, receiver) = mpsc::channel();
        sender.send(completion).unwrap();
        loader.receiver = Some(receiver);
    }
    #[test]
    fn tick_does_not_wait_for_loader_and_applies_only_on_next_tick() {
        let mut loader = DreamLoader::default();
        let mut panel = panel();
        let (release, wait) = mpsc::channel();
        loader.start(move |_| {
            wait.recv().unwrap();
            snapshot("after")
        });
        let started = Instant::now();
        loader.tick(&mut panel, false, "session");
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(panel.selected_entry().unwrap().id, "before");
        release.send(()).unwrap();
        await_completion(&mut loader);
        assert_eq!(panel.selected_entry().unwrap().id, "before");
        loader.tick(&mut panel, false, "session");
        assert_eq!(panel.selected_entry().unwrap().id, "after");
        assert!(loader.receiver.is_none());
    }
    #[test]
    fn explicit_refresh_discards_older_generation() {
        let mut loader = DreamLoader::default();
        let mut panel = panel();
        let (release, wait) = mpsc::channel();
        loader.start(move |_| {
            wait.recv().unwrap();
            snapshot("stale")
        });
        loader.refresh(&mut panel, false, "session");
        assert!(loader.requested);
        release.send(()).unwrap();
        await_completion(&mut loader);
        loader.poll(&mut panel);
        assert_eq!(panel.selected_entry().unwrap().id, "before");
        assert!(loader.requested);
        loader.start(|_| snapshot("fresh"));
        await_completion(&mut loader);
        loader.tick(&mut panel, false, "session");
        assert_eq!(panel.selected_entry().unwrap().id, "fresh");
    }
    #[test]
    fn failure_keeps_previous_entries_and_starts_cooldown() {
        let mut loader = DreamLoader::default();
        let mut panel = panel();
        loader.start(|_| Err("unreadable history".into()));
        await_completion(&mut loader);
        loader.tick(&mut panel, false, "session");
        assert_eq!(panel.selected_entry().unwrap().id, "before");
        assert!(loader.receiver.is_none());
        assert!(loader.completed.is_some());
    }

    #[test]
    fn confirmation_prevents_starting_an_explicit_refresh() {
        let mut loader = DreamLoader::default();
        let mut panel = panel();
        panel.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert!(panel.is_confirming());
        loader.refresh(&mut panel, false, "session");
        assert!(loader.receiver.is_none());
        assert!(loader.requested);
    }

    #[test]
    fn confirmation_defers_completion_and_new_loads() {
        let mut loader = DreamLoader::default();
        let mut panel = panel();
        loader.start(|_| snapshot("after"));
        await_completion(&mut loader);
        panel.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert!(panel.show_rollback_confirmation("before".into(), "Undo?".into()));
        loader.tick(&mut panel, false, "session");
        assert_eq!(panel.selected_entry().unwrap().id, "before");
        assert!(loader.receiver.is_some());
        panel.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        loader.tick(&mut panel, false, "session");
        assert_eq!(panel.selected_entry().unwrap().id, "after");
    }
}
