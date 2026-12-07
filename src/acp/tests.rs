//! ACP wire-level tests using local mock model responses.
use agent_client_protocol::{Channel, TransportFrame};
use clap::Parser;
use futures::StreamExt;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Harness {
    channel: Channel,
    server: tokio::task::JoinHandle<Result<(), agent_client_protocol::Error>>,
    provider: tokio::task::JoinHandle<()>,
    workspace: PathBuf,
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
        self.provider.abort();
        std::fs::remove_dir_all(&self.workspace).expect("remove ACP test workspace");
    }
}

impl Harness {
    async fn new(bodies: Vec<String>) -> Self {
        let workspace = std::env::current_dir()
            .unwrap()
            .join(".programmer")
            .join(format!("acp-wire-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let provider = tokio::spawn(async move {
            for body in bodies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    let length = socket.read(&mut chunk).await.unwrap();
                    if length == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..length]);
                    let Some(header_end) = buffer.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&buffer[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    if buffer.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let arguments = crate::cli::Args::parse_from([
            "programmer",
            "acp",
            "--model",
            "mock/test",
            "--work-mode",
            "manual",
            "--no-memory",
            "--no-mcp",
            "--no-diagnostics",
        ]);
        let Some(crate::cli::Command::Acp(arguments)) = arguments.command else {
            panic!()
        };
        let mut configuration = crate::config::programmer_config::ProgrammerConfig::default();
        configuration.providers.clear();
        configuration.providers.insert(
            "mock".into(),
            crate::config::programmer_config::ProviderConfig {
                base_url: format!("http://{address}"),
                api_key: "synthetic-test-key".into(),
                models: Some(vec!["test".into()]),
                default_model: Some("test".into()),
            },
        );
        configuration.default_provider = "mock".into();
        let (transport, channel) = Channel::duplex();
        let server = tokio::spawn(super::serve(arguments, configuration, transport));
        Self {
            channel,
            server,
            provider,
            workspace,
        }
    }
    fn send(&self, message: Value) {
        self.channel
            .tx
            .unbounded_send(TransportFrame::parse_json(&message.to_string()))
            .unwrap();
    }
    async fn receive(&mut self) -> Value {
        let frame = tokio::time::timeout(Duration::from_secs(15), self.channel.rx.next())
            .await
            .expect("ACP response timed out")
            .expect("ACP disconnected");
        serde_json::from_str(&frame.to_json().unwrap()).unwrap()
    }
    async fn session(&mut self) -> Value {
        self.send(json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"protocolVersion":1,"clientCapabilities":{}}}));
        let initialized = self.receive().await;
        assert_eq!(initialized["id"], 1);
        assert_eq!(initialized["result"]["protocolVersion"], 1);
        self.send(json!({"jsonrpc":"2.0", "id":2, "method":"session/new", "params":{"cwd":self.workspace,"mcpServers":[]}}));
        let created = self.receive().await;
        assert!(created.get("error").is_none(), "{created}");
        created["result"]["sessionId"].clone()
    }
    fn prompt(&self, session: &Value) {
        self.send(json!({"jsonrpc":"2.0", "id":3, "method":"session/prompt", "params":{"sessionId":session,"prompt":[{"type":"text","text":"Run the test"}]}}));
    }
}

fn frame(value: Value) -> String {
    format!("data: {value}\n\n")
}
fn complete(sequence: u64) -> String {
    frame(
        json!({"type":"response.completed","sequence_number":sequence,"response":{"created_at":0,"id":"response-test","model":"test","object":"response","output":[],"status":"completed"}}),
    )
}
fn final_text() -> String {
    [
        frame(json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"message-test","role":"assistant","status":"in_progress","content":[]}})),
        frame(json!({"type":"response.content_part.added","sequence_number":2,"output_index":0,"item_id":"message-test","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}})),
        frame(json!({"type":"response.reasoning_summary_text.delta","sequence_number":3,"output_index":0,"item_id":"reasoning-test","summary_index":0,"delta":"Thinking"})),
        frame(json!({"type":"response.output_text.delta","sequence_number":4,"output_index":0,"item_id":"message-test","content_index":0,"delta":"Hello","logprobs":[]})),
        complete(5),
    ].concat()
}
#[tokio::test]
async fn initialize_new_prompt_streams_text_and_thought_once() {
    let mut harness = Harness::new(vec![final_text()]).await;
    let session = harness.session().await;
    harness.prompt(&session);
    let mut text = String::new();
    let mut thought = String::new();
    loop {
        let message = harness.receive().await;
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
            break;
        }
        let update = &message["params"]["update"];
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                text.push_str(update["content"]["text"].as_str().unwrap())
            }
            Some("agent_thought_chunk") => {
                thought.push_str(update["content"]["text"].as_str().unwrap())
            }
            _ => {}
        }
    }
    assert_eq!(text, "Hello");
    assert_eq!(thought, "Thinking");
}
async fn permission_case(allow: bool, cancel: bool) {
    let mut harness = Harness::new(vec![write_call(), final_text()]).await;
    let session = harness.session().await;
    harness.prompt(&session);
    let mut permission_seen = false;
    loop {
        let message = harness.receive().await;
        if message["method"] == "session/request_permission" {
            permission_seen = true;
            assert_eq!(message["params"]["toolCall"]["toolCallId"], "write-test");
            if cancel {
                harness.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}));
            } else {
                harness.send(json!({"jsonrpc":"2.0","id":message["id"],"result":{"outcome":{"outcome":"selected","optionId":if allow {"allow_once"} else {"reject_once"}}}}));
            }
        }
        if message["id"] == 3 && message.get("method").is_none() {
            assert_eq!(
                message["result"]["stopReason"],
                if cancel { "cancelled" } else { "end_turn" },
                "{message}"
            );
            break;
        }
    }
    assert!(permission_seen);
    let file = harness.workspace.join("created.txt");
    assert_eq!(file.exists(), allow && !cancel);
    if allow && !cancel {
        assert_eq!(std::fs::read_to_string(file).unwrap(), "approved");
    }
}
#[tokio::test]
async fn permission_allow_executes_the_tool() {
    permission_case(true, false).await;
}
#[tokio::test]
async fn permission_deny_does_not_execute_the_tool() {
    permission_case(false, false).await;
}
#[tokio::test]
async fn cancel_interrupts_pending_permission_without_client_reply() {
    permission_case(false, true).await;
}

fn write_call() -> String {
    [frame(json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"function-test","call_id":"write-test","name":"write_file","arguments":json!({"path":"created.txt","content":"approved"}).to_string(),"status":"completed"}})), complete(2)].concat()
}
