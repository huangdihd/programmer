use super::tests::{create_operation, manager, plan};
use super::*;

fn named_create(name: &str, content: &str) -> DreamOperation {
    let mut operation = create_operation(content);
    operation.name = Some(name.into());
    operation.description = Some(content.into());
    operation
}

fn retirement(id: &str, action: DreamAction) -> DreamOperation {
    let mut operation = create_operation("Unused retirement content");
    operation.action = action;
    operation.id = Some(id.into());
    operation
}

#[test]
fn automatic_merge_reduces_active_memories_and_rollback_restores_sources() {
    let manager = manager();
    manager
        .apply_plan(
            &plan(vec![
                named_create("session-format", "Sessions use JSON"),
                named_create(
                    "session-location",
                    "Sessions live in the configuration directory",
                ),
            ]),
            None,
        )
        .unwrap();
    let before = manager.list(None).unwrap();
    assert_eq!(before.len(), 2);
    let mut replacement = named_create(
        "session-storage",
        "Sessions use JSON in the configuration directory",
    );
    replacement.supersedes = Some(before[0].id.clone());
    let mut consolidation = plan(vec![
        replacement,
        retirement(&before[0].id, DreamAction::Supersede),
        retirement(&before[1].id, DreamAction::Supersede),
    ]);
    consolidation.policy = DreamPolicy::Automatic;
    consolidation.manifest_ids = before.iter().map(|entry| entry.id.clone()).collect();
    assert_eq!(manager.apply_plan(&consolidation, None).unwrap(), 3);
    let active = manager.list(None).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].supersedes.as_deref(), Some(before[0].id.as_str()));
    manager.dream_rollback(&consolidation.run_id).unwrap();
    let restored = manager.list(None).unwrap();
    assert_eq!(restored.len(), 2);
    for source in &before {
        let entry = restored.iter().find(|entry| entry.id == source.id).unwrap();
        assert_eq!(
            serde_json::to_value(entry).unwrap(),
            serde_json::to_value(source).unwrap()
        );
    }
}

#[tokio::test]
async fn active_growth_starts_generation_without_pending_sessions() {
    let manager = manager();
    manager
        .remember(
            MemoryScope::Project,
            MemoryKind::Decision,
            "Use deterministic storage".into(),
            Vec::new(),
        )
        .unwrap();
    let model = DreamModel {
        client: Client::with_config(
            OpenAIConfig::new()
                .with_api_base("http://127.0.0.1:1/v1")
                .with_api_key("test"),
        ),
        model: "test-model".into(),
    };
    let configuration = DreamConfig {
        min_memory_growth: 1,
        timeout_secs: 1,
        min_interval_hours: 0,
        ..Default::default()
    };
    assert!(model.run_auto(&manager, &configuration).await.is_err());
    assert_eq!(manager.pending_count().unwrap(), 0);
    let history = manager.dream_history_list().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, DreamRunStatus::GenerationFailed);
    assert!(history[0].sources.is_empty());
}

#[test]
fn automatic_archive_is_reversible() {
    let manager = manager();
    manager
        .apply_plan(
            &plan(vec![named_create(
                "obsolete-decision",
                "The migration is pending",
            )]),
            None,
        )
        .unwrap();
    let original = manager.list(None).unwrap().remove(0);
    let mut consolidation = plan(vec![retirement(&original.id, DreamAction::Archive)]);
    consolidation.policy = DreamPolicy::Automatic;
    consolidation.manifest_ids = vec![original.id.clone()];
    assert_eq!(manager.apply_plan(&consolidation, None).unwrap(), 1);
    assert!(manager.list(None).unwrap().is_empty());
    manager.dream_rollback(&consolidation.run_id).unwrap();
    let restored = manager.list(None).unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(
        serde_json::to_value(&restored[0]).unwrap(),
        serde_json::to_value(original).unwrap()
    );
}

#[test]
fn retirement_outside_manifest_rejects_the_entire_plan() {
    for action in [DreamAction::Supersede, DreamAction::Archive] {
        let manager = manager();
        manager
            .apply_plan(
                &plan(vec![named_create(
                    "existing-decision",
                    "Keep the existing decision",
                )]),
                None,
            )
            .unwrap();
        let before = manager.list(None).unwrap();
        let mut consolidation = plan(vec![
            named_create("uncommitted-decision", "This must not be committed"),
            retirement(&before[0].id, action),
        ]);
        consolidation.policy = DreamPolicy::Automatic;
        consolidation.manifest_ids.clear();
        let error = manager.apply_plan(&consolidation, None).unwrap_err();
        assert!(error.contains("outside manifest"));
        assert_eq!(
            serde_json::to_value(manager.list(None).unwrap()).unwrap(),
            serde_json::to_value(before).unwrap()
        );
    }
}

#[test]
fn explicit_memory_without_replacement_is_not_retired() {
    for action in [DreamAction::Supersede, DreamAction::Archive] {
        let manager = manager();
        let original = manager
            .remember(
                MemoryScope::Project,
                MemoryKind::Decision,
                "Keep explicit user decisions".into(),
                Vec::new(),
            )
            .unwrap();
        let mut consolidation = plan(vec![retirement(&original.id, action)]);
        consolidation.policy = DreamPolicy::Automatic;
        consolidation.manifest_ids = vec![original.id.clone()];
        assert_eq!(manager.apply_plan(&consolidation, None).unwrap(), 0);
        let active = manager.list(None).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, original.id);
        assert_eq!(active[0].confidence, MemoryConfidence::Explicit);
        assert_eq!(
            manager
                .dream_history_detail(&consolidation.run_id)
                .unwrap()
                .outcomes,
            ["skipped: explicit memory requires replacement"]
        );
    }
}

#[test]
fn normalized_duplicate_updates_only_its_scope_and_inferred_create_is_discarded() {
    let manager = manager();
    let project = named_create("session-storage", "Project sessions use JSON");
    let mut global = project.clone();
    global.scope = Some(MemoryScope::Global);
    manager
        .apply_plan(&plan(vec![project, global]), None)
        .unwrap();
    let project_before = manager.list(Some(MemoryScope::Project)).unwrap().remove(0);
    let global_before = manager.list(Some(MemoryScope::Global)).unwrap().remove(0);
    let mut duplicate = named_create("Session_Storage", "Project sessions use versioned JSON");
    duplicate.description = Some("Updated project storage decision".into());
    let mut inferred = named_create("unverified-format", "The project might switch to YAML");
    inferred.confidence = Some(MemoryConfidence::Inferred);
    let mut consolidation = plan(vec![duplicate, inferred]);
    consolidation.policy = DreamPolicy::Automatic;
    consolidation.manifest_ids = vec![project_before.id.clone(), global_before.id.clone()];
    assert_eq!(manager.apply_plan(&consolidation, None).unwrap(), 1);
    let project_after = manager.list(Some(MemoryScope::Project)).unwrap();
    assert_eq!(project_after.len(), 1);
    assert_eq!(project_after[0].id, project_before.id);
    assert_eq!(
        project_after[0].content,
        "Project sessions use versioned JSON"
    );
    let global_after = manager.list(Some(MemoryScope::Global)).unwrap();
    assert_eq!(global_after.len(), 1);
    assert_eq!(
        serde_json::to_value(&global_after[0]).unwrap(),
        serde_json::to_value(global_before).unwrap()
    );
    assert_eq!(manager.list(None).unwrap().len(), 2);
    assert_eq!(
        manager
            .dream_history_detail(&consolidation.run_id)
            .unwrap()
            .outcomes,
        ["applied", "skipped: inferred create"]
    );
}
