//! Operational diagnostics are an extension, not assistant conversation content.
//!
//! ACP 5.6.1's unstable `session/status` queries lifecycle state (active/saved);
//! it does not transport diagnostic messages. Keep that capability unadvertised.

use agent_client_protocol::v1::schema::SessionId;
use agent_client_protocol::{Client, Error, UntypedMessage};
use serde::Serialize;

pub(super) const METHOD: &str = "_programmer/status";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StatusNotification {
    session_id: Option<SessionId>,
    source: String,
    level: String,
    message: String,
}

impl StatusNotification {
    pub(super) fn new(
        session_id: Option<SessionId>,
        source: &str,
        level: &str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            session_id,
            source: source.into(),
            level: level.into(),
            message: message.into(),
        }
    }

    pub(super) fn send(
        self,
        connection: &agent_client_protocol::v1::ConnectionTo<Client>,
    ) -> Result<(), Error> {
        self.log();
        connection.send_notification(UntypedMessage::new(METHOD, self)?)
    }

    pub(super) fn log(&self) {
        // Explicit status sources, not global fd redirection: stderr remains usable
        // before initialize, after disconnect, and by clients without this extension.
        eprintln!(
            "[Programmer][{}][{}] {}",
            self.source, self.level, self.message
        );
    }
}

pub(super) fn advertisement() -> serde_json::Map<String, serde_json::Value> {
    serde_json::from_value(serde_json::json!({
        "programmer": {
            "status": {
                "method": METHOD,
                "version": 1,
                "sessionId": "string or null (process-level)",
                "fields": ["sessionId", "source", "level", "message"]
            }
        }
    }))
    .expect("static status metadata is an object")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_and_session_status_have_dedicated_wire_payloads() {
        for session_id in [None, Some(SessionId::new("session-1"))] {
            let status = StatusNotification::new(session_id.clone(), "mcp", "warning", "offline");
            let notification = UntypedMessage::new(METHOD, status).unwrap();
            assert_eq!(notification.method(), "_programmer/status");
            assert_eq!(
                notification.params()["sessionId"],
                serde_json::to_value(session_id).unwrap()
            );
            assert_eq!(notification.params()["source"], "mcp");
            assert_eq!(notification.params()["level"], "warning");
            assert_eq!(notification.params()["message"], "offline");
            assert!(notification.params().get("update").is_none());
        }
    }

    #[test]
    fn initialize_advertises_extension_not_unstable_lifecycle_status() {
        let metadata = advertisement();
        assert_eq!(metadata["programmer"]["status"]["method"], METHOD);
        assert_eq!(metadata["programmer"]["status"]["version"], 1);
    }
}
