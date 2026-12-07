//! A completion arriving inside a turn reaches the very next model request.
use super::*;

#[cfg(unix)]
#[tokio::test]
async fn midturn_task_completion_is_pushed_and_injected_once() {
    let arguments = json!({
        "action": "create",
        "command": "attempt=0; while [ ! -f completion-release ] && [ \"$attempt\" -lt 200 ]; do sleep 0.05; attempt=$((attempt + 1)); done; printf completion-marker",
        "name": "midturn-test"
    });
    let body = [
        frame(
            json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,
            "item":{"type":"function_call","id":"background","call_id":"background","name":"task",
                "arguments":arguments.to_string(),"status":"completed"}}),
        ),
        complete(2),
    ]
    .concat();
    let mut harness = Harness::new(vec![body, write_call(), final_text(), final_text()]).await;
    let session = harness.session().await;
    harness.prompt(&session);

    // Manual mode may review task creation too. Hold only the subsequent file
    // write: it is a deterministic barrier inside the same active prompt.
    let permission = loop {
        let message = harness.receive().await;
        assert_ne!(
            message["id"], 3,
            "prompt ended before the write barrier: {message}"
        );
        if message["method"] != "session/request_permission" {
            harness.notifications.push(message);
            continue;
        }
        if message["params"]["toolCall"]["toolCallId"] == "write-test" {
            break message;
        }
        harness.send(json!({"jsonrpc":"2.0","id":message["id"],"result":{
            "outcome":{"outcome":"selected","optionId":"allow_once"}
        }}));
    };
    harness.requests.recv().await.unwrap();
    let before_completion = harness.requests.recv().await.unwrap();
    assert!(
        !before_completion
            .to_string()
            .contains("[Runtime note, not written by the user] Task #")
    );
    assert!(!harness.workspace.join("created.txt").exists());

    std::fs::write(harness.workspace.join("completion-release"), "release").unwrap();
    let status = wait_for_status(&mut harness, &session, "task", "info").await;
    assert!(
        status["params"]["message"]
            .as_str()
            .unwrap()
            .contains("midturn-test")
    );
    assert!(
        !harness.workspace.join("created.txt").exists(),
        "status must arrive while permission is pending"
    );
    harness.send(json!({"jsonrpc":"2.0","id":permission["id"],"result":{
        "outcome":{"outcome":"selected","optionId":"allow_once"}
    }}));
    assert_eq!(
        harness.response(3).await["result"]["stopReason"],
        "end_turn"
    );
    let next = harness.requests.recv().await.unwrap();
    let completion_prefix = "[Runtime note, not written by the user] Task #";
    assert_eq!(next.to_string().matches(completion_prefix).count(), 1);
    assert!(next.to_string().contains("completion-marker"));

    // Persisted history keeps the original note; a later prompt must not append
    // another copy merely because the status observer saw the completion first.
    harness.send(
        json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{
            "sessionId":session,"prompt":[{"type":"text","text":"Continue"}]
        }}),
    );
    assert_eq!(
        harness.response(4).await["result"]["stopReason"],
        "end_turn"
    );
    let later = harness.requests.recv().await.unwrap();
    assert_eq!(later.to_string().matches(completion_prefix).count(), 1);
    harness.send(
        json!({"jsonrpc":"2.0","id":20,"method":"session/close","params":{"sessionId":session}}),
    );
    assert!(harness.response(20).await.get("error").is_none());
}
