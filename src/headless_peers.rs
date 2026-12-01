// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! Writable headless sessions answer peers without borrowing the main runner.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_openai::{Client, config::OpenAIConfig};
use tokio::sync::{mpsc, oneshot};

use crate::conversation::Conversation;
use crate::peers::{PeerEnvelope, PeerKind, inbox, online::Presence, store::Store};
use crate::response::message_item::MessageItem;

pub(super) struct PeerRuntime {
    state: Arc<State>,
    presence: Mutex<Option<Presence>>,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    flush: mpsc::UnboundedSender<oneshot::Sender<()>>,
}

struct State {
    session: String,
    conversation: Arc<Mutex<Conversation>>,
    client: Client<OpenAIConfig>,
    model: String,
    inbox: Store,
    replies: Store,
    presence_root: Option<std::path::PathBuf>,
}

impl PeerRuntime {
    pub(super) fn start(
        session: String,
        conversation: Arc<Mutex<Conversation>>,
        client: Client<OpenAIConfig>,
        model: String,
    ) -> Result<Self, String> {
        let presence = Presence::register(&session)?;
        let state = Arc::new(State {
            session,
            conversation,
            client,
            model,
            inbox: Store::default_location()?,
            replies: crate::peers::reply_store()?,
            presence_root: None,
        });
        let (flush, mut receiver) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        let background = state.clone();
        let worker = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(200));
            let mut answers = tokio::task::JoinSet::new();
            loop {
                let acknowledge = tokio::select! {
                    _ = interval.tick() => None,
                    request = receiver.recv() => match request {
                        Some(request) => Some(request),
                        None => break,
                    },
                };
                match background.inbox.pending(&background.session) {
                    Ok(messages) => {
                        for question in messages
                            .into_iter()
                            .filter(|message| message.kind == PeerKind::Question)
                        {
                            let state = background.clone();
                            answers.spawn(async move { state.answer(&question, true).await });
                        }
                    }
                    Err(error) => eprintln!("warning: peer inbox: {error}"),
                }
                if let Some(acknowledge) = acknowledge {
                    while let Some(result) = answers.join_next().await {
                        if let Ok(Err(error)) = result {
                            eprintln!("warning: peer answer: {error}");
                        }
                    }
                    let _ = acknowledge.send(());
                } else {
                    while let Some(result) = answers.try_join_next() {
                        if let Ok(Err(error)) = result {
                            eprintln!("warning: peer answer: {error}");
                        }
                    }
                }
            }
        });
        Ok(Self {
            state,
            presence: Mutex::new(Some(presence)),
            worker: Mutex::new(Some(worker)),
            flush,
        })
    }

    pub(super) async fn ready(&self) -> Result<Vec<PeerEnvelope>, String> {
        let (sender, receiver) = oneshot::channel();
        self.flush
            .send(sender)
            .map_err(|_| "peer inbox worker stopped")?;
        receiver.await.map_err(|_| "peer inbox worker stopped")?;
        let exchanges = inbox::ready_exchanges(&self.state.inbox.pending(&self.state.session)?);
        for exchange in &exchanges {
            self.state.record(exchange);
        }
        Ok(exchanges)
    }

    /// Acknowledge only after the follow-up and its history have been saved.
    pub(super) fn acknowledge(&self, exchanges: &[PeerEnvelope]) -> Result<(), String> {
        for exchange in exchanges {
            self.state.inbox.remove(&self.state.session, &exchange.id)?;
        }
        Ok(())
    }

    pub(super) async fn close(&self) {
        let worker = self.worker.lock().unwrap().take();
        if let Some(worker) = worker {
            worker.abort();
            let _ = worker.await;
        }
        // New askers now use the saved-context path. Already queued questions
        // are drained without promising another tool-capable turn.
        self.presence.lock().unwrap().take();
        match tokio::time::timeout(Duration::from_secs(90), self.state.drain(false)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("warning: final peer drain: {error}"),
            Err(_) => {
                eprintln!("warning: final peer drain exceeded 90 seconds; unanswered mail retained")
            }
        }
        match self.state.inbox.pending(&self.state.session) {
            Ok(messages) => {
                for exchange in messages
                    .iter()
                    .filter(|message| message.kind == PeerKind::Exchange)
                {
                    self.state.record(exchange);
                }
            }
            Err(error) => eprintln!("warning: peer history: {error}"),
        }
    }
}

impl Drop for PeerRuntime {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.lock().unwrap().take() {
            worker.abort();
        }
    }
}

impl State {
    async fn drain(&self, target_online: bool) -> Result<(), String> {
        let messages = self.inbox.pending(&self.session)?;
        let results = futures::future::join_all(
            messages
                .iter()
                .filter(|message| message.kind == PeerKind::Question)
                .map(|question| self.answer(question, target_online)),
        )
        .await;
        for result in results {
            result?;
        }
        Ok(())
    }

    async fn answer(&self, question: &PeerEnvelope, target_online: bool) -> Result<(), String> {
        let Some(_guard) = self.inbox.question_guard(&question.id)? else {
            return Ok(());
        };
        let messages = self.inbox.pending(&self.session)?;
        if !messages.contains(question) {
            return Ok(());
        }
        let exchange = if let Some(exchange) = inbox::matching_exchange(question, &messages) {
            exchange.clone()
        } else {
            let items = self
                .conversation
                .lock()
                .unwrap()
                .items()
                .cloned()
                .collect::<Vec<_>>();
            let source_online = match &self.presence_root {
                Some(root) => crate::peers::online::is_online_at(root, &question.from),
                None => crate::peers::online::is_online(&question.from),
            };
            let exchange = match crate::peers::answer_question_with_presence(
                question,
                &items,
                &self.client,
                &self.model,
                target_online,
                source_online,
            )
            .await
            {
                Ok(exchange) => exchange,
                Err(error) => {
                    let mut exchange = question.clone();
                    exchange.kind = PeerKind::Exchange;
                    exchange.target_online = Some(target_online);
                    exchange.answer = Some(format!("Lightweight answer failed: {error}"));
                    let exchange = inbox::persist_answer(&self.inbox, exchange, &question.id)?;
                    let mut status = question.clone();
                    status.kind = PeerKind::Status;
                    status.body = error;
                    if let Some(warning) =
                        inbox::deliver_answer(&self.replies, &self.inbox, &status, &question.id)?
                    {
                        eprintln!("warning: peer reply audit: {warning}");
                    }
                    self.inbox.remove(&self.session, &question.id)?;
                    if !target_online {
                        self.record(&exchange);
                        self.inbox.remove(&self.session, &exchange.id)?;
                    }
                    return Ok(());
                }
            };
            inbox::persist_answer(&self.inbox, exchange, &question.id)?
        };
        match inbox::deliver_answer(&self.replies, &self.inbox, &exchange, &question.id) {
            Ok(Some(warning)) => eprintln!("warning: peer reply audit: {warning}"),
            Ok(None) => {}
            Err(error) => return Err(error),
        }
        self.inbox.remove(&self.session, &question.id)?;
        if !target_online && exchange.target_online == Some(false) {
            self.record(&exchange);
            self.inbox.remove(&self.session, &exchange.id)?;
        }
        Ok(())
    }

    fn record(&self, exchange: &PeerEnvelope) {
        let mut conversation = self.conversation.lock().unwrap();
        let item = crate::peers::exchange_item(exchange);
        if let MessageItem::Input(input) = item {
            let serialized = serde_json::to_value(&input).expect("serializable peer input");
            if !conversation.items().any(|item| {
                matches!(item, MessageItem::Input(saved)
                if serde_json::to_value(saved).ok().as_ref() == Some(&serialized))
            }) {
                conversation.add_input_message(
                    serde_json::from_value(serialized).expect("valid peer input"),
                );
            }
        }
        conversation.upsert_peer_exchange(
            exchange.id.clone(),
            exchange.from.clone(),
            exchange.body.clone(),
            exchange.answer.clone(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempRoot(std::path::PathBuf);
    impl TempRoot {
        fn new() -> Self {
            Self(
                std::env::temp_dir()
                    .canonicalize()
                    .unwrap()
                    .join(format!("headless-peers-{}", uuid::Uuid::new_v4())),
            )
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn lightweight_answers_record_history_and_only_online_answers_queue_work() {
        let root = TempRoot::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let application = axum::Router::new().route(
            "/responses",
            axum::routing::post(|| async {
                axum::Json(
                    serde_json::json!({"id":"response","object":"response","created_at":1,
                "status":"completed","model":"test","output":[{"type":"message",
                "id":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"peer answer","annotations":[]}]}]}),
                )
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, application).await.unwrap();
        });
        let session = uuid::Uuid::new_v4().to_string();
        let source = uuid::Uuid::new_v4().to_string();
        let state = State {
            session: session.clone(),
            conversation: Arc::new(Mutex::new(Conversation::new())),
            client: Client::with_config(
                OpenAIConfig::new()
                    .with_api_base(format!("http://{address}"))
                    .with_api_key("test"),
            ),
            model: "test".into(),
            inbox: Store::new(root.0.join("inbox")),
            replies: Store::new(root.0.join("replies")),
            presence_root: Some(root.0.join("presence")),
        };
        let presence =
            Presence::register_at(state.presence_root.as_ref().unwrap(), &session).unwrap();
        assert!(
            crate::peers::online::is_online_at(state.presence_root.as_ref().unwrap(), &session)
                .unwrap()
        );
        for online in [true, false] {
            let question = PeerEnvelope::new(
                source.clone(),
                session.clone(),
                PeerKind::Question,
                "question".into(),
                None,
            )
            .unwrap();
            state.inbox.enqueue(&question).unwrap();
            state.drain(online).await.unwrap();
            let reply = state
                .replies
                .pending(&source)
                .unwrap()
                .into_iter()
                .find(|reply| reply.id == question.id)
                .unwrap();
            assert_eq!(reply.answer.as_deref(), Some("peer answer"));
            assert_eq!(reply.target_online, Some(online));
            let messages = state.inbox.pending(&session).unwrap();
            let exchange_id = crate::peers::exchange_id(&question.id).unwrap();
            assert!(!messages.iter().any(|message| message.id == question.id));
            assert_eq!(
                messages.iter().any(|message| message.id == exchange_id),
                online
            );
            for exchange in inbox::ready_exchanges(&messages) {
                state.record(&exchange);
            }
            let conversation = state.conversation.lock().unwrap();
            assert!(conversation.items().any(
                |item| matches!(item, MessageItem::PeerExchange { id, .. } if id == &exchange_id)
            ));
            assert!(conversation.items().any(|item| matches!(item, MessageItem::Input(input) if serde_json::to_string(input).unwrap().contains(&exchange_id))));
        }
        drop(presence);
        assert!(
            !crate::peers::online::is_online_at(state.presence_root.as_ref().unwrap(), &session)
                .unwrap()
        );
        server.abort();
    }

    #[tokio::test]
    async fn drain_leaves_delegations_and_status_untouched() {
        let root = TempRoot::new();
        let session = uuid::Uuid::new_v4().to_string();
        let state = State {
            session: session.clone(),
            conversation: Arc::new(Mutex::new(Conversation::new())),
            client: Client::with_config(OpenAIConfig::new().with_api_key("test")),
            model: "test".into(),
            inbox: Store::new(root.0.join("inbox")),
            replies: Store::new(root.0.join("replies")),
            presence_root: Some(root.0.join("presence")),
        };
        for kind in [PeerKind::Delegation, PeerKind::Status] {
            let envelope = PeerEnvelope::new(
                uuid::Uuid::new_v4().to_string(),
                session.clone(),
                kind,
                "untouched".into(),
                None,
            )
            .unwrap();
            state.inbox.enqueue(&envelope).unwrap();
        }
        let before = state.inbox.pending(&session).unwrap();
        state.drain(true).await.unwrap();
        state.drain(false).await.unwrap();
        assert_eq!(state.inbox.pending(&session).unwrap(), before);
    }
}
