//! Incremental appends; replacement histories are projected off the frame thread.
// SPDX-License-Identifier: GPL-3.0-or-later
use super::turns::TurnAccumulator;
use crate::conversation::Conversation;
use std::sync::{Arc, Mutex, mpsc};

#[derive(Debug, Default)]
pub(crate) struct TurnLoader {
    key: Option<(usize, u64, usize)>,
    accumulator: TurnAccumulator,
    receiver: Option<mpsc::Receiver<(usize, u64, usize, TurnAccumulator)>>,
}

impl TurnLoader {
    pub(crate) fn update(
        &mut self,
        shared: &Arc<Mutex<Conversation>>,
        turns: &mut Vec<super::turns::TurnSummary>,
    ) {
        let identity = Arc::as_ptr(shared) as usize;
        let (version, length) = {
            let conversation = shared.lock().unwrap();
            (conversation.mutation_version, conversation.items.len())
        };
        if let Some(receiver) = &self.receiver {
            match receiver.try_recv() {
                Ok((source, version_loaded, length_loaded, mut accumulator)) => {
                    self.receiver = None;
                    if source == identity && version_loaded == version {
                        std::mem::swap(turns, &mut accumulator.turns);
                        // Old presentation data is dropped off the UI thread.
                        let old_turns = std::mem::take(&mut accumulator.turns);
                        let old = std::mem::replace(&mut self.accumulator, accumulator);
                        std::thread::spawn(move || drop((old, old_turns)));
                        self.key = Some((source, version_loaded, length_loaded));
                    } else {
                        std::thread::spawn(move || drop(accumulator));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => self.receiver = None,
            }
        }
        if self.key == Some((identity, version, length)) {
            return;
        }
        if let Some((source, previous_version, start)) = self.key
            && source == identity
            && previous_version == version
            && start <= length
        {
            let mut added = Vec::with_capacity(length - start);
            for index in start..length {
                let conversation = shared.lock().unwrap();
                if conversation.mutation_version != version {
                    return;
                }
                added.push(conversation.items[index].clone());
            }
            if shared.lock().unwrap().mutation_version != version {
                return;
            }
            std::mem::swap(turns, &mut self.accumulator.turns);
            self.accumulator.append(&added);
            std::mem::swap(turns, &mut self.accumulator.turns);
            self.key = Some((identity, version, length));
            return;
        }
        let shared = shared.clone();
        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        std::thread::spawn(move || {
            let snapshot = Conversation::request_snapshot(&shared);
            let mut accumulator = TurnAccumulator::default();
            accumulator.append(&snapshot.items);
            let _ = sender.send((
                identity,
                snapshot.mutation_version,
                snapshot.items.len(),
                accumulator,
            ));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loader_rejects_stale_completion_and_applies_incremental_tail() {
        let mut conversation = Conversation::new();
        conversation.add_info_string("preamble");
        let shared = Arc::new(Mutex::new(conversation));
        let identity = Arc::as_ptr(&shared) as usize;
        let mut loader = TurnLoader::default();
        let mut turns = Vec::new();
        let (sender, receiver) = mpsc::channel();
        loader.receiver = Some(receiver);
        let mut accumulator = TurnAccumulator::default();
        accumulator.append(&shared.lock().unwrap().items);
        sender.send((identity, 0, 1, accumulator)).unwrap();
        shared.lock().unwrap().add_info_string("tail");
        loader.update(&shared, &mut turns);
        assert_eq!(loader.key, Some((identity, 0, 2)));
        assert_eq!(
            turns,
            super::super::turns::summarize_turns(&shared.lock().unwrap().items)
        );
        let (sender, receiver) = mpsc::channel();
        loader.receiver = Some(receiver);
        sender
            .send((identity, 0, 2, TurnAccumulator::default()))
            .unwrap();
        shared.lock().unwrap().clear();
        loader.update(&shared, &mut turns);
        assert_ne!(
            loader.key,
            Some((identity, shared.lock().unwrap().mutation_version, 0))
        );
        assert!(loader.receiver.is_some());
    }
}
