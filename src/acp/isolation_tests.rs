//! Two live ACP sessions share a process, never a working directory.
use super::*;

async fn call_runtime_tool(
    runtime: &super::super::runtime::AcpRuntime,
    name: &str,
    arguments: Value,
) -> String {
    let questions = crate::tools::ask_user::QuestionHandler::default();
    let cancel = crate::cancel::CancellationToken::new();
    let context = crate::tools::provider::ToolCtx {
        questions: &questions,
        cancel: &cancel,
        operation_id: crate::cancel::OperationId::UNTAGGED,
    };
    let call = async_openai::types::responses::FunctionToolCall {
        arguments: arguments.to_string(),
        call_id: format!("isolation-{name}"),
        namespace: None,
        name: name.into(),
        id: None,
        status: None,
    };
    match runtime
        .test_runner()
        .tools
        .call(&call, &context)
        .await
        .unwrap()
    {
        async_openai::types::responses::FunctionCallOutput::Text(text) => text,
        _ => panic!("expected text tool output"),
    }
}

#[tokio::test]
async fn two_acp_session_runtimes_spawn_children_in_their_own_workspaces() {
    let original = std::env::current_dir().unwrap();
    let harness = Harness::new(vec![
        isolation_call(
            "write_file",
            json!({"path":"child.txt","content":"first-child"}),
            "child-first",
        ),
        final_text(),
        isolation_call(
            "write_file",
            json!({"path":"child.txt","content":"second-child"}),
            "child-second",
        ),
        final_text(),
    ])
    .await;
    let first_workspace = harness.workspace.join("first-child-workspace");
    let second_workspace = harness.workspace.join("second-child-workspace");
    std::fs::create_dir_all(&first_workspace).unwrap();
    std::fs::create_dir_all(&second_workspace).unwrap();
    let mut arguments = Harness::arguments();
    arguments.agent.work_mode = Some(crate::classifier::WorkMode::Yolo);
    let first = super::super::runtime::AcpRuntime::build(
        first_workspace.clone(),
        &arguments,
        harness.configuration.clone(),
    )
    .await
    .unwrap();
    let second = super::super::runtime::AcpRuntime::build(
        second_workspace.clone(),
        &arguments,
        harness.configuration.clone(),
    )
    .await
    .unwrap();
    for (runtime, workspace, expected) in [
        (&first, &first_workspace, "first-child"),
        (&second, &second_workspace, "second-child"),
    ] {
        assert_eq!(
            runtime.test_security().snapshot().workspace_path(),
            workspace.canonicalize().unwrap()
        );
        let spawned = call_runtime_tool(
            runtime,
            "agent",
            json!({"action":"spawn","prompt":"Write your child marker","tools":["write_file"]}),
        )
        .await;
        assert!(spawned.contains("1"), "{spawned}");
        let finished = call_runtime_tool(
            runtime,
            "agent",
            json!({"action":"wait","id":1,"timeout":10}),
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(workspace.join("child.txt"))
                .unwrap_or_else(|error| panic!("{error}: {finished}")),
            expected
        );
    }
    assert_eq!(
        std::fs::read_to_string(first_workspace.join("child.txt")).unwrap(),
        "first-child"
    );
    assert_eq!(
        std::fs::read_to_string(second_workspace.join("child.txt")).unwrap(),
        "second-child"
    );
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
    assert_eq!(std::env::current_dir().unwrap(), original);
}

fn isolation_call(name: &str, arguments: Value, identifier: &str) -> String {
    [
        frame(json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":format!("function-{identifier}"),"call_id":identifier,"name":name,"arguments":arguments.to_string(),"status":"completed"}})),
        complete(2),
    ].concat()
}

async fn finish_isolation_prompt(harness: &mut Harness, session: &Value, identifier: u64) {
    harness.send(json!({"jsonrpc":"2.0","id":identifier,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"Read and update the workspace marker"}]}}));
    loop {
        let message = harness.receive().await;
        if message["method"] == "session/request_permission" {
            assert_eq!(&message["params"]["sessionId"], session);
            harness.send(json!({"jsonrpc":"2.0","id":message["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}));
        }
        if message["id"] == identifier && message.get("method").is_none() {
            assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
            return;
        }
    }
}

#[tokio::test]
async fn two_acp_sessions_isolate_relative_reads_writes_and_persisted_workspaces() {
    let original = std::env::current_dir().unwrap();
    let bodies = ["first", "second"]
        .into_iter()
        .flat_map(|label| {
            [
                isolation_call(
                    "read_file",
                    json!({"path":"marker.txt"}),
                    &format!("read-{label}"),
                ),
                isolation_call(
                    "write_file",
                    json!({"path":"marker.txt","content":format!("updated-{label}")}),
                    &format!("write-{label}"),
                ),
                final_text(),
            ]
        })
        .collect();
    let mut harness = Harness::new(bodies).await;
    let first_workspace = harness.workspace.join("first");
    let second_workspace = harness.workspace.join("second");
    for (workspace, label) in [(&first_workspace, "first"), (&second_workspace, "second")] {
        std::fs::create_dir_all(workspace).unwrap();
        std::fs::write(workspace.join("marker.txt"), format!("original-{label}")).unwrap();
    }
    harness.initialize().await;
    let mut sessions = Vec::new();
    for (identifier, workspace) in [(20, &first_workspace), (21, &second_workspace)] {
        harness.send(json!({"jsonrpc":"2.0","id":identifier,"method":"session/new","params":{"cwd":workspace,"mcpServers":[]}}));
        let response = harness.response(identifier).await;
        assert!(response.get("error").is_none(), "{response}");
        sessions.push(response["result"]["sessionId"].clone());
    }
    assert_ne!(sessions[0], sessions[1]);
    finish_isolation_prompt(&mut harness, &sessions[0], 30).await;
    assert_eq!(
        std::fs::read_to_string(first_workspace.join("marker.txt")).unwrap(),
        "updated-first"
    );
    assert_eq!(
        std::fs::read_to_string(second_workspace.join("marker.txt")).unwrap(),
        "original-second"
    );
    finish_isolation_prompt(&mut harness, &sessions[1], 31).await;
    assert_eq!(
        std::fs::read_to_string(first_workspace.join("marker.txt")).unwrap(),
        "updated-first"
    );
    assert_eq!(
        std::fs::read_to_string(second_workspace.join("marker.txt")).unwrap(),
        "updated-second"
    );
    for (index, workspace) in [&first_workspace, &second_workspace]
        .into_iter()
        .enumerate()
    {
        let initial = harness.requests.recv().await.unwrap();
        let after_read = harness.requests.recv().await.unwrap();
        let after_write = harness.requests.recv().await.unwrap();
        let label = if index == 0 { "first" } else { "second" };
        assert!(
            after_read
                .to_string()
                .contains(&format!("original-{label}"))
        );
        assert!(
            after_write
                .to_string()
                .contains(&format!("updated-{label}"))
        );
        assert!(!initial.to_string().contains(if index == 0 {
            "original-second"
        } else {
            "original-first"
        }));
        let manager = crate::session::SessionManager::for_test(workspace.join("sessions"));
        let snapshot = manager
            .load(sessions[index].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            std::path::Path::new(&snapshot.working_dir),
            workspace.canonicalize().unwrap()
        );
    }
    assert_eq!(std::env::current_dir().unwrap(), original);
}
