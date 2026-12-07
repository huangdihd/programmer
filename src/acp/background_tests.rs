//! Background task notifications must not depend on the next prompt.
use super::*;

#[cfg(unix)]
#[tokio::test]
async fn idle_task_completion_is_pushed_before_next_prompt() {
    let arguments = json!({"action":"create","command":"attempt=0; while [ ! -f completion-release ] && [ \"$attempt\" -lt 200 ]; do sleep 0.05; attempt=$((attempt + 1)); done; printf idle-marker","name":"idle-test"});
    let body = [frame(json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"background","call_id":"background","name":"task","arguments":arguments.to_string(),"status":"completed"}})), complete(2)].concat();
    let mut harness = Harness::new(vec![body, final_text(), final_text()]).await;
    let session = harness.session().await;
    harness.prompt(&session);
    loop {
        let message = harness.receive().await;
        if message["id"] == 3 && message.get("method").is_none() {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            break;
        }
        if message["method"] == "session/request_permission" {
            harness.send(json!({"jsonrpc":"2.0","id":message["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}));
        } else {
            harness.notifications.push(message);
        }
    }
    std::fs::write(harness.workspace.join("completion-release"), "release").unwrap();
    harness.requests.recv().await.unwrap();
    harness.requests.recv().await.unwrap();
    let status = wait_for_status(&mut harness, &session, "task", "info").await;
    assert!(
        status["params"]["message"]
            .as_str()
            .unwrap()
            .contains("idle-test")
    );
    harness.send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"What finished?"}]}}));
    assert_eq!(
        harness.response(4).await["result"]["stopReason"],
        "end_turn"
    );
    let request = harness.requests.recv().await.unwrap();
    assert_eq!(
        request
            .to_string()
            .matches("[Runtime note, not written by the user] Task #")
            .count(),
        1
    );
    harness.send(
        json!({"jsonrpc":"2.0","id":20,"method":"session/close","params":{"sessionId":session}}),
    );
    assert!(harness.response(20).await.get("error").is_none());
}
