//! ACP wire-level tests using local mock model responses.
#[path = "background_tests.rs"]
mod background_tests;
#[path = "completion_tests.rs"]
mod completion_tests;
#[path = "isolation_tests.rs"]
mod isolation_tests;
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
    configuration: crate::config::programmer_config::ProgrammerConfig,
    requests: tokio::sync::mpsc::UnboundedReceiver<Value>,
    notifications: Vec<Value>,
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
        Self::with_arguments(bodies, Self::arguments()).await
    }
    async fn with_arguments(bodies: Vec<String>, arguments: crate::cli::AcpArgs) -> Self {
        let workspace = std::env::current_dir()
            .unwrap()
            .join(".programmer")
            .join(format!("acp-wire-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (request_sender, requests) = tokio::sync::mpsc::unbounded_channel();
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
                        request_sender
                            .send(
                                serde_json::from_slice(
                                    &buffer[header_end + 4..header_end + 4 + content_length],
                                )
                                .unwrap(),
                            )
                            .unwrap();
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
        let mut configuration = crate::config::programmer_config::ProgrammerConfig::default();
        configuration.providers.clear();
        configuration.mcp_servers.clear();
        configuration.providers.insert(
            "mock".into(),
            crate::config::programmer_config::ProviderConfig {
                base_url: format!("http://{address}"),
                api_key: "synthetic-test-key".into(),
                models: Some(vec!["test".into(), "alternate".into()]),
                default_model: Some("test".into()),
            },
        );
        configuration.default_provider = "mock".into();
        let (transport, channel) = Channel::duplex();
        let server = tokio::spawn(super::serve(arguments, configuration.clone(), transport));
        Self {
            channel,
            server,
            provider,
            workspace,
            configuration,
            requests,
            notifications: Vec::new(),
        }
    }
    fn arguments() -> crate::cli::AcpArgs {
        let arguments = crate::cli::Args::parse_from([
            "programmer",
            "acp",
            "--model",
            "mock/test",
            "--work-mode",
            "manual",
            "--no-memory",
            "--no-diagnostics",
        ]);
        let Some(crate::cli::Command::Acp(arguments)) = arguments.command else {
            panic!()
        };
        arguments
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
    async fn response(&mut self, id: u64) -> Value {
        loop {
            let message = self.receive().await;
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
            assert!(
                matches!(
                    message["method"].as_str(),
                    Some("session/update" | "$/cancel_request" | "_programmer/status")
                ),
                "unexpected message while waiting for response: {message}"
            );
            self.notifications.push(message);
        }
    }
    async fn initialize(&mut self) {
        self.send(json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"protocolVersion":1,"clientCapabilities":{}}}));
        let initialized = self.response(1).await;
        assert_eq!(initialized["id"], 1);
        assert_eq!(initialized["result"]["protocolVersion"], 1);
        assert_eq!(
            initialized["result"]["agentCapabilities"]["loadSession"],
            true
        );
    }
    async fn session(&mut self) -> Value {
        self.initialize().await;
        self.send(json!({"jsonrpc":"2.0", "id":2, "method":"session/new", "params":{"cwd":self.workspace,"mcpServers":[]}}));
        let created = self.response(2).await;
        assert!(created.get("error").is_none(), "{created}");
        assert_eq!(created["result"]["modes"]["currentModeId"], "manual");
        assert_eq!(created["result"]["configOptions"][0]["id"], "model");
        assert_eq!(
            created["result"]["configOptions"][0]["currentValue"],
            "mock/test"
        );
        created["result"]["sessionId"].clone()
    }
    async fn reconnect(&mut self) {
        self.channel.tx.close_channel();
        tokio::time::timeout(Duration::from_secs(15), &mut self.server)
            .await
            .expect("ACP disconnect timed out")
            .unwrap()
            .unwrap();
        let (transport, channel) = Channel::duplex();
        self.channel = channel;
        self.server = tokio::spawn(super::serve(
            Self::arguments(),
            self.configuration.clone(),
            transport,
        ));
        self.notifications.clear();
        self.initialize().await;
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

#[tokio::test]
async fn mode_and_model_changes_validate_values_and_session_ids() {
    let mut harness = Harness::new(vec![final_text()]).await;
    let session = harness.session().await;
    for (id, method, parameters, valid) in [
        (
            10,
            "session/set_mode",
            json!({"sessionId":session,"modeId":"plan"}),
            true,
        ),
        (
            11,
            "session/set_mode",
            json!({"sessionId":session,"modeId":"not-a-mode"}),
            false,
        ),
        (
            12,
            "session/set_config_option",
            json!({"sessionId":session,"configId":"model","value":"mock/alternate"}),
            true,
        ),
        (
            13,
            "session/set_config_option",
            json!({"sessionId":session,"configId":"model","value":"missing/model"}),
            false,
        ),
        (
            14,
            "session/set_config_option",
            json!({"sessionId":session,"configId":"unknown","value":"mock/test"}),
            false,
        ),
        (
            15,
            "session/set_mode",
            json!({"sessionId":"missing-session","modeId":"manual"}),
            false,
        ),
        (
            16,
            "session/set_config_option",
            json!({"sessionId":"missing-session","configId":"model","value":"mock/test"}),
            false,
        ),
    ] {
        harness.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":parameters}));
        let response = harness.response(id).await;
        assert_eq!(response.get("error").is_none(), valid, "{response}");
    }
    harness.prompt(&session);
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    let request = harness.requests.recv().await.unwrap();
    assert_eq!(request["model"], "alternate");
    let manager = crate::session::SessionManager::for_test(harness.workspace.join("sessions"));
    let snapshot = manager.load(session.as_str().unwrap()).unwrap().unwrap();
    assert_eq!(snapshot.work_mode, Some(crate::classifier::WorkMode::Plan));
    assert_eq!(snapshot.current_model.as_deref(), Some("mock/alternate"));
}

#[tokio::test]
async fn active_prompt_rejects_mode_and_model_changes_without_waiting() {
    let mut harness = Harness::new(vec![write_call()]).await;
    let session = harness.session().await;
    harness.prompt(&session);
    loop {
        let message = harness.receive().await;
        if message["method"] == "session/request_permission" {
            break;
        }
        assert_ne!(
            message["id"], 3,
            "prompt ended before permission: {message}"
        );
    }
    for (id, method, parameters) in [
        (
            10,
            "session/set_mode",
            json!({"sessionId":session,"modeId":"plan"}),
        ),
        (
            11,
            "session/set_config_option",
            json!({"sessionId":session,"configId":"model","value":"mock/alternate"}),
        ),
    ] {
        harness.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":parameters}));
        let response = tokio::time::timeout(Duration::from_secs(2), harness.response(id))
            .await
            .expect("configuration change waited for active prompt");
        assert!(response.get("error").is_some(), "{response}");
    }
    harness.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}));
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "cancelled"
    );
    assert!(!harness.workspace.join("created.txt").exists());
}

#[tokio::test]
async fn saved_session_load_replays_history_and_preserves_tui_snapshot() {
    let mut harness = Harness::new(vec![final_text(), final_text()]).await;
    let session = harness.session().await;
    harness.prompt(&session);
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    let manager = crate::session::SessionManager::for_test(harness.workspace.join("sessions"));
    let snapshot = manager.load(session.as_str().unwrap()).unwrap().unwrap();
    assert_eq!(snapshot.uuid, session.as_str().unwrap());
    assert_eq!(snapshot.first_message, "Run the test");
    assert_eq!(snapshot.current_model.as_deref(), Some("mock/test"));
    assert!(snapshot.items.len() >= 2);
    assert_eq!(
        PathBuf::from(&snapshot.working_dir),
        harness.workspace.canonicalize().unwrap()
    );
    harness.send(json!({"jsonrpc":"2.0","id":10,"method":"session/load","params":{"sessionId":session,"cwd":harness.workspace,"mcpServers":[]}}));
    assert!(
        harness.response(10).await.get("error").is_some(),
        "live session must stay locked"
    );
    harness.reconnect().await;
    let mut mismatched = manager.load(session.as_str().unwrap()).unwrap().unwrap();
    mismatched.working_dir = harness
        .workspace
        .join("another-workspace")
        .to_string_lossy()
        .into_owned();
    manager.save(&mut mismatched).unwrap();
    harness.send(json!({"jsonrpc":"2.0","id":12,"method":"session/load","params":{"sessionId":session,"cwd":harness.workspace,"mcpServers":[]}}));
    assert!(
        harness.response(12).await.get("error").is_some(),
        "mismatched saved workspace must be rejected"
    );
    mismatched.working_dir = snapshot.working_dir;
    manager.save(&mut mismatched).unwrap();
    harness.send(json!({"jsonrpc":"2.0","id":13,"method":"session/load","params":{"sessionId":"missing-session","cwd":harness.workspace,"mcpServers":[]}}));
    assert!(harness.response(13).await.get("error").is_some());
    harness.send(json!({"jsonrpc":"2.0","id":11,"method":"session/load","params":{"sessionId":session,"cwd":harness.workspace,"mcpServers":[]}}));
    let loaded = harness.response(11).await;
    assert!(loaded.get("error").is_none(), "{loaded}");
    assert_eq!(loaded["result"]["modes"]["currentModeId"], "manual");
    assert_eq!(
        loaded["result"]["configOptions"][0]["currentValue"],
        "mock/test"
    );
    // A prompt response is a barrier for notifications sent after load's response.
    harness.prompt(&session);
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    assert!(
        harness.notifications.iter().any(|message| {
            message["params"]["update"]["sessionUpdate"] == "user_message_chunk"
                && message["params"]["update"]["content"]["text"] == "Run the test"
        }),
        "saved user history was not replayed"
    );
    assert_eq!(
        harness
            .notifications
            .iter()
            .filter(|message| {
                message["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                    && message["params"]["update"]["content"]["text"] == "Hello"
            })
            .count(),
        2,
        "expected both saved assistant history and the new streamed reply"
    );
    harness.requests.recv().await.unwrap();
    let resumed_request = harness.requests.recv().await.unwrap();
    assert!(
        resumed_request.to_string().contains("Hello"),
        "loaded conversation missing from model input"
    );
}

#[tokio::test]
async fn project_skill_is_advertised_and_expanded_in_prompt() {
    let mut harness = Harness::new(vec![final_text()]).await;
    let directory = harness.workspace.join(".programmer/skills/acp-wire-skill");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("SKILL.md"), "---\nname: acp-wire-skill\ndescription: Wire skill fixture\n---\nUnique expanded skill instruction 93271.\n").unwrap();
    let session = harness.session().await;
    harness.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"/acp-wire-skill keep these arguments"}]}}));
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    assert!(
        harness.notifications.iter().any(|message| {
            let update = &message["params"]["update"];
            update["sessionUpdate"] == "available_commands_update"
                && update["availableCommands"]
                    .as_array()
                    .is_some_and(|commands| {
                        commands
                            .iter()
                            .any(|command| command["name"] == "acp-wire-skill")
                    })
        }),
        "project skill missing from available commands"
    );
    let request = harness.requests.recv().await.unwrap().to_string();
    assert!(
        request.contains("Unique expanded skill instruction 93271."),
        "skill body was not expanded"
    );
    assert!(
        request.contains("keep these arguments"),
        "skill arguments were lost"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn client_stdio_mcp_server_exposes_tools_to_model() {
    let mut harness = Harness::new(vec![final_text()]).await;
    harness.initialize().await;
    // A dependency-free MCP fixture; notifications deliberately receive no reply.
    let script = r#"
printf '%s' "$$" > "$1"
while IFS= read -r request; do
    id=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
    [ -n "$id" ] || continue
    case "$request" in
        *'"initialize"'*) result='{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"wire-fixture","version":"1"}}' ;;
        *'"tools/list"'*) result='{"tools":[{"name":"wire_echo","description":"ACP client MCP fixture","inputSchema":{"type":"object","properties":{}},"annotations":{"readOnlyHint":true}}]}' ;;
        *) result='{}' ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;
    harness.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":harness.workspace,"mcpServers":[{"name":"wire","command":"/bin/sh","args":["-c",script,"wire-fixture",harness.workspace.join("mcp.pid")],"env":[]}]}}));
    let created = harness.response(2).await;
    assert!(created.get("error").is_none(), "{created}");
    wait_for_status(&mut harness, &created["result"]["sessionId"], "mcp", "info").await;
    harness.prompt(&created["result"]["sessionId"]);
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    let request = harness.requests.recv().await.unwrap();
    assert!(
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "mcp__wire__wire_echo"),
        "client MCP tool missing: {}",
        request["tools"]
    );
    let process_id: i32 = std::fs::read_to_string(harness.workspace.join("mcp.pid"))
        .unwrap()
        .parse()
        .unwrap();
    let process_exists = || {
        std::process::Command::new("/bin/kill")
            .args(["-0", &process_id.to_string()])
            .output()
            .expect("probe MCP fixture process")
            .status
            .success()
    };
    assert!(process_exists(), "fixture not running");
    let session = &created["result"]["sessionId"];
    harness.send(
        json!({"jsonrpc":"2.0","id":20,"method":"session/close","params":{"sessionId":session}}),
    );
    let closed = harness.response(20).await;
    assert!(closed.get("error").is_none(), "{closed}");
    tokio::time::timeout(Duration::from_secs(5), async {
        while process_exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("MCP child survived close");
    harness.send(json!({"jsonrpc":"2.0","id":21,"method":"session/load","params":{"sessionId":session,"cwd":harness.workspace,"mcpServers":[]}}));
    let loaded = harness.response(21).await;
    assert!(
        loaded.get("error").is_none(),
        "close did not release saved session: {loaded}"
    );
}

#[tokio::test]
async fn close_cancels_queued_prompt_and_releases_session() {
    let mut harness = Harness::new(vec![write_call()]).await;
    let session = harness.session().await;
    harness.prompt(&session);
    harness.send(
        json!({"jsonrpc":"2.0","id":20,"method":"session/close","params":{"sessionId":session}}),
    );
    let mut prompt_finished = false;
    let mut closed = false;
    while !prompt_finished || !closed {
        let message = harness.receive().await;
        if message.get("method").is_some() {
            // Deliberately do not answer any permission request.
            continue;
        }
        match message["id"].as_u64() {
            Some(3) => {
                assert_eq!(message["result"]["stopReason"], "cancelled", "{message}");
                prompt_finished = true;
            }
            Some(20) => {
                assert!(message.get("error").is_none(), "{message}");
                closed = true;
            }
            _ => panic!("unexpected response: {message}"),
        }
    }
    assert!(!harness.workspace.join("created.txt").exists());
    harness.send(json!({"jsonrpc":"2.0","id":21,"method":"session/load","params":{"sessionId":session,"cwd":harness.workspace,"mcpServers":[]}}));
    let loaded = harness.response(21).await;
    assert!(loaded.get("error").is_none(), "{loaded}");
}

#[tokio::test]
async fn close_interrupts_pending_permission_without_client_reply() {
    let mut harness = Harness::new(vec![write_call()]).await;
    let session = harness.session().await;
    harness.prompt(&session);
    loop {
        let message = harness.receive().await;
        if message["method"] == "session/request_permission" {
            break;
        }
        assert_ne!(
            message["id"], 3,
            "prompt ended before permission: {message}"
        );
    }
    harness.send(
        json!({"jsonrpc":"2.0","id":20,"method":"session/close","params":{"sessionId":session}}),
    );
    let mut prompt_finished = false;
    let mut closed = false;
    while !prompt_finished || !closed {
        let message = harness.receive().await;
        if message.get("method").is_some() {
            continue;
        }
        match message["id"].as_u64() {
            Some(3) => {
                assert_eq!(message["result"]["stopReason"], "cancelled", "{message}");
                prompt_finished = true;
            }
            Some(20) => {
                assert!(message.get("error").is_none(), "{message}");
                closed = true;
            }
            _ => panic!("unexpected response: {message}"),
        }
    }
    assert!(!harness.workspace.join("created.txt").exists());
    harness.send(json!({"jsonrpc":"2.0","id":21,"method":"session/load","params":{"sessionId":session,"cwd":harness.workspace,"mcpServers":[]}}));
    let loaded = harness.response(21).await;
    assert!(loaded.get("error").is_none(), "{loaded}");
}

#[tokio::test]
async fn load_tui_style_snapshot_restores_history_mode_and_model() {
    let mut arguments = Harness::arguments();
    // Explicit CLI settings intentionally override saved values; omit them here.
    arguments.agent.model = None;
    arguments.agent.work_mode = None;
    let mut harness = Harness::with_arguments(vec![final_text()], arguments).await;
    harness.initialize().await;
    let session = uuid::Uuid::new_v4().to_string();
    // Construct the ordinary shared archive directly, not through ACP persistence.
    // TUI-only display entries must not prevent history replay or continuation.
    let mut snapshot: crate::session::SessionSnapshot = serde_json::from_value(json!({
        "uuid":session,"title":"TUI archive","first_message":"Earlier TUI question",
        "created_at":1,"updated_at":1,"working_dir":harness.workspace.canonicalize().unwrap(),
        "message_count":2,"history":["Earlier TUI question"],"work_mode":"plan",
        "current_model":"mock/alternate","items":[
            {"variant":"Input","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Earlier TUI question"}]}},
            {"variant":"Info","payload":"TUI display-only status"}
        ]
    })).unwrap();
    let manager = crate::session::SessionManager::for_test(harness.workspace.join("sessions"));
    manager.save(&mut snapshot).unwrap();
    harness.send(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":session,"cwd":harness.workspace,"mcpServers":[]}}));
    let loaded = harness.response(2).await;
    assert!(loaded.get("error").is_none(), "{loaded}");
    assert_eq!(loaded["result"]["modes"]["currentModeId"], "plan");
    assert_eq!(
        loaded["result"]["configOptions"][0]["currentValue"],
        "mock/alternate"
    );
    harness.prompt(&json!(session));
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    assert!(harness.notifications.iter().any(|message| {
        message["params"]["update"]["sessionUpdate"] == "user_message_chunk"
            && message["params"]["update"]["content"]["text"] == "Earlier TUI question"
    }));
    let request = harness.requests.recv().await.unwrap();
    assert_eq!(request["model"], "alternate");
    assert!(request.to_string().contains("Earlier TUI question"));
}

#[tokio::test]
async fn client_http_mcp_server_exposes_tools_to_model() {
    let mut harness = Harness::new(vec![final_text()]).await;
    let (url, server) = crate::mcp::tests::spawn_mock_http_server().await;
    // Abort even on assertion failure; the fixture otherwise accepts forever.
    struct HttpFixture(tokio::task::JoinHandle<()>);
    impl Drop for HttpFixture {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _fixture = HttpFixture(server);
    harness.initialize().await;
    harness.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
        "cwd":harness.workspace,"mcpServers":[{"type":"http","name":"wire-http","url":url,"headers":[]}]
    }}));
    let created = harness.response(2).await;
    assert!(created.get("error").is_none(), "{created}");
    wait_for_status(&mut harness, &created["result"]["sessionId"], "mcp", "info").await;
    harness.prompt(&created["result"]["sessionId"]);
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    let request = harness.requests.recv().await.unwrap();
    for name in ["mcp__wire-http__echo", "mcp__wire-http__mutate"] {
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == name),
            "HTTP MCP tool {name} missing: {}",
            request["tools"]
        );
    }
    harness.send(json!({"jsonrpc":"2.0","id":20,"method":"session/close","params":{"sessionId":created["result"]["sessionId"]}}));
    let closed = harness.response(20).await;
    assert!(closed.get("error").is_none(), "{closed}");
}

#[tokio::test]
async fn model_discovery_updates_options_without_blocking_session_creation() {
    let mut harness = Harness::new(vec![]).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (release, released) = tokio::sync::oneshot::channel();
    let provider = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let length = socket.read(&mut request).await.unwrap();
        assert!(String::from_utf8_lossy(&request[..length]).starts_with("GET /models"));
        released.await.unwrap();
        let body = r#"{"object":"list","data":[{"id":"discovered","object":"model","created":0,"owned_by":"test"}]}"#;
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    });
    let configuration = harness.configuration.providers.get_mut("mock").unwrap();
    configuration.models = None;
    configuration.base_url = format!("http://{address}");
    harness.reconnect().await;
    let session = harness.session().await;
    release.send(()).unwrap();
    loop {
        let notification = harness.receive().await;
        if notification["params"]["sessionId"] == session
            && notification["params"]["update"]["sessionUpdate"] == "config_option_update"
        {
            assert!(notification.to_string().contains("mock/discovered"));
            break;
        }
    }
    provider.await.unwrap();
}

#[tokio::test]
async fn close_unknown_session_returns_invalid_params() {
    let mut harness = Harness::new(vec![]).await;
    harness.initialize().await;
    harness.send(json!({"jsonrpc":"2.0","id":20,"method":"session/close","params":{"sessionId":"missing-session"}}));
    assert_eq!(harness.response(20).await["error"]["code"], -32602);
}

async fn wait_for_status(
    harness: &mut Harness,
    session: &Value,
    source: &str,
    level: &str,
) -> Value {
    let matches = |message: &Value| {
        message["method"] == "_programmer/status"
            && message["params"]["sessionId"] == *session
            && message["params"]["source"] == source
            && message["params"]["level"] == level
    };
    if let Some(message) = harness
        .notifications
        .iter()
        .find(|message| matches(message))
    {
        return message.clone();
    }
    loop {
        let message = harness.receive().await;
        let found = matches(&message);
        harness.notifications.push(message.clone());
        if found {
            return message;
        }
    }
}

#[tokio::test]
async fn failed_mcp_reports_idle_status_without_assistant_text() {
    let mut harness = Harness::new(vec![final_text()]).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    harness.initialize().await;
    harness.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
        "cwd":harness.workspace,"mcpServers":[{"type":"http","name":"broken","url":format!("http://{address}/mcp"),"headers":[]}]
    }}));
    let created = harness.response(2).await;
    let session = &created["result"]["sessionId"];
    let status = wait_for_status(&mut harness, session, "mcp", "warning").await;
    assert!(
        status["params"]["message"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
    assert!(
        !harness
            .notifications
            .iter()
            .any(|message| message["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
    );
    harness.prompt(session);
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    let text: String = harness
        .notifications
        .iter()
        .filter(|message| message["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|message| message["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(text, "Hello");
}

#[tokio::test]
async fn slow_mcp_attaches_between_steps_of_the_same_prompt() {
    let mut harness = Harness::new(vec![write_call(), final_text()]).await;
    let (url, server) = crate::mcp::tests::spawn_mock_http_server().await;
    let target = url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (release, released) = tokio::sync::oneshot::channel();
    let proxy = tokio::spawn(async move {
        released.await.unwrap();
        loop {
            let (mut incoming, _) = listener.accept().await.unwrap();
            let target = target.clone();
            tokio::spawn(async move {
                let mut outgoing = tokio::net::TcpStream::connect(target).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await;
            });
        }
    });
    struct Fixtures(tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>);
    impl Drop for Fixtures {
        fn drop(&mut self) {
            self.0.abort();
            self.1.abort();
        }
    }
    let _fixtures = Fixtures(server, proxy);
    harness.initialize().await;
    harness.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
        "cwd":harness.workspace,"mcpServers":[{"type":"http","name":"slow","url":format!("http://{address}/mcp"),"headers":[]}]
    }}));
    let created = harness.response(2).await;
    let session = &created["result"]["sessionId"];
    harness.prompt(session);
    let permission = loop {
        let message = harness.receive().await;
        if message["method"] == "session/request_permission" {
            break message;
        }
        assert_ne!(
            message["id"], 3,
            "prompt ended before permission: {message}"
        );
        harness.notifications.push(message);
    };
    let first = harness.requests.recv().await.unwrap();
    assert!(
        !first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "mcp__slow__echo")
    );
    release.send(()).unwrap();
    wait_for_status(&mut harness, session, "mcp", "info").await;
    harness.send(json!({"jsonrpc":"2.0","id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}));
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    let second = harness.requests.recv().await.unwrap();
    assert!(
        second["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "mcp__slow__echo"),
        "missing late MCP tools: {}",
        second["tools"]
    );
}
