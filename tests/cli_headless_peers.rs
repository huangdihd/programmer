#![cfg(debug_assertions)]
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
struct Fixture(std::path::PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[tokio::test]
async fn followup_limit_and_main_response_and_transient_tools() {
    for (saved, rounds, failure) in [
        (true, 1usize, ""),
        (true, 3, ""),
        (false, 0, ""),
        (true, 0, "error"),
        (true, 0, "input"),
    ] {
        let root = Fixture(
            std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("peer-e2e-{}", uuid::Uuid::new_v4())),
        );
        std::fs::create_dir_all(root.0.join("sessions")).unwrap();
        let session = uuid::Uuid::new_v4().to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = requests.clone();
        let inbox = root.0.join("peer-inboxes").join(&session);
        let target = session.clone();
        let application=axum::Router::new().route("/responses",axum::routing::post(move |axum::Json(request):axum::Json<Value>| {
   let captured=captured.clone();let inbox=inbox.clone();let target=target.clone();
   async move {
    let index={let mut requests=captured.lock().unwrap();let index=requests.len();requests.push(request);index};
    if saved && (index==0 || rounds==3) {
     std::fs::create_dir_all(&inbox).unwrap();let id=uuid::Uuid::new_v4().to_string();
     std::fs::write(inbox.join(format!("{id}.json")),serde_json::to_vec(&json!({"id":id,"from":uuid::Uuid::new_v4().to_string(),"to":target,"kind":"exchange","body":"question","answer":"answer","created_at":1,"target_online":true})).unwrap()).unwrap();
    }
    let text=if index==0 {"main response"} else {"followup response"};
    let item=if failure == "input" { json!({"type":"function_call","id":"call","call_id":"question","name":"ask_user","arguments":"{\"kind\":\"text\",\"question\":\"Which file?\"}"}) } else { json!({"type":"message","id":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]}) };
    if failure == "error" { return ([("content-type","text/event-stream")], format!("data: {}\n\n", json!({"type":"error","code":"test_failure","message":"intentional failure","param":null,"sequence_number":0}))); }
    let events=[json!({"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":item}),json!({"type":"response.output_item.done","sequence_number":1,"output_index":0,"item":item}),json!({"type":"response.completed","sequence_number":2,"response":{"id":"response","created_at":0,"model":"test","object":"response","output":[item],"status":"completed"}})];
    ([("content-type","text/event-stream")],events.iter().map(|event|format!("data: {event}\n\n")).collect::<String>())
   }
  }));
        let server = tokio::spawn(async move {
            axum::serve(listener, application).await.unwrap();
        });
        std::fs::write(root.0.join("config.toml"),format!("default_provider = 'test'\n[memory]\nenabled = false\n[providers.test]\nbase_url = 'http://{address}'\napi_key = 'test'\nmodels = ['test']\ndefault_model = 'test'\n")).unwrap();
        std::fs::write(root.0.join("sessions").join(format!("{session}.json")),serde_json::to_vec(&json!({"uuid":session,"first_message":"fixture","created_at":1,"updated_at":1,"working_dir":root.0,"message_count":0,"items":[],"history":[]})).unwrap()).unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_programmer"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("PROGRAMMER_") {
                command.env_remove(key);
            }
        }
        command
            .env("PROGRAMMER_TEST_CONFIG_DIR", &root.0)
            .current_dir(&root.0)
            .args([
                "run",
                "hello",
                "--format",
                "json",
                "--no-memory",
                "--no-diagnostics",
                "--model",
                "test/test",
                "--config",
            ])
            .arg(root.0.join("config.toml"));
        if saved {
            command.args(["--resume", &session]);
        }
        if failure == "input" {
            command.arg("--suspend");
        }
        let output = command.output().await.unwrap();
        if !failure.is_empty() {
            let result: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["peer_follow_up_rounds"], 0);
            assert_eq!(
                result["stop_reason"],
                if failure == "input" {
                    "input_required"
                } else {
                    "error"
                }
            );
            assert!(
                std::fs::read_dir(root.0.join("peer-inboxes").join(&session))
                    .unwrap()
                    .count()
                    > 0
            );
            server.abort();
            continue;
        }
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["response"], "main response");
        assert_eq!(result["peer_follow_up_rounds"], rounds);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), rounds + 1);
        assert_eq!(
            requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "peer_session"),
            saved
        );
        if saved {
            assert!(
                requests[1]
                    .to_string()
                    .contains("The source has already received the lightweight answer")
            );
            assert_eq!(
                std::fs::read_dir(root.0.join("peer-inboxes").join(&session))
                    .unwrap()
                    .count(),
                usize::from(rounds == 3)
            );
        } else {
            assert!(!root.0.join("peer-online").exists());
        }
        server.abort();
    }
}
