use super::policy::{PermissionEffect, PermissionRule};
use super::*;

struct TestDirectory(std::path::PathBuf);
impl TestDirectory {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// Scope tests mutate private handles, never the process-wide active policy
// used by unrelated diagnostics and tool tests running in parallel.
fn replace_local(handle: &SecurityHandle, security: Arc<SecurityManager>) {
    let mut current = handle.current.write().unwrap();
    security.inherit_session_grants(&current).unwrap();
    *current = security;
}

fn set_local_sandbox_mode(handle: &SecurityHandle, mode: SandboxMode) {
    let current = handle.snapshot();
    let mut configuration = current.security_config();
    mode.apply(&mut configuration.sandbox);
    replace_local(
        handle,
        Arc::new(SecurityManager::new(configuration, current.workspace_path()).unwrap()),
    );
}

fn fixture() -> (TestDirectory, Arc<SecurityHandle>) {
    let directory = TestDirectory(
        std::env::temp_dir().join(format!("programmer-child-scope-{}", uuid::Uuid::new_v4())),
    );
    std::fs::create_dir_all(directory.path()).unwrap();
    let config = SecurityConfig {
        protect_file_changes: false,
        allow_read_outside_workspace: false,
        ..SecurityConfig::default()
    };
    let parent = Arc::new(SecurityHandle::new(Arc::new(
        SecurityManager::new(config, directory.path().to_path_buf()).unwrap(),
    )));
    (directory, parent)
}

#[test]
fn child_scope_is_dynamic_and_write_implies_only_local_read() {
    let (directory, parent) = fixture();
    let child = SecurityManager::child_view(
        parent.clone(),
        directory.path().to_path_buf(),
        FilesystemScope {
            read: Some(vec![]),
            write: Some(vec![".".into()]),
        },
    )
    .unwrap();
    assert!(child.authorize_path(AccessKind::Read, "new.txt").is_ok());
    assert!(child.authorize_path(AccessKind::Write, "new.txt").is_ok());
    let mut config = parent.snapshot().security_config();
    config.rules.push(PermissionRule {
        operation: AccessKind::Read,
        pattern: "workspace/**".into(),
        effect: PermissionEffect::Deny,
    });
    replace_local(
        &parent,
        Arc::new(SecurityManager::new(config, directory.path().to_path_buf()).unwrap()),
    );
    assert!(
        child
            .authorize_path(AccessKind::Read, "new.txt")
            .unwrap_err()
            .contains("parent")
    );
    assert!(child.authorize_path(AccessKind::Write, "new.txt").is_ok());
    child
        .update_filesystem_scope(FilesystemScope {
            read: Some(vec![]),
            write: Some(vec![]),
        })
        .unwrap();
    assert!(child.authorize_path(AccessKind::Write, "new.txt").is_err());
}

#[test]
fn child_cannot_grant_relax_or_replace() {
    let (directory, parent) = fixture();
    let child = Arc::new(
        SecurityManager::child_view(
            parent.clone(),
            directory.path().to_path_buf(),
            FilesystemScope::default(),
        )
        .unwrap(),
    );
    assert!(
        child
            .grant_path(AccessKind::Write, directory.path(), true)
            .is_err()
    );
    let handle = SecurityHandle::new(child);
    assert!(handle.relax_sandbox_mode(SandboxMode::Off).is_err());
    assert!(handle.replace(parent.snapshot()).is_err());
}

#[test]
fn glob_validation_checks_entire_parent_subtree() {
    let (directory, parent) = fixture();
    let scope = FilesystemScope {
        read: Some(vec!["*.txt".into()]),
        write: Some(vec![]),
    };
    let child = SecurityManager::child_view(
        parent.clone(),
        directory.path().to_path_buf(),
        scope.clone(),
    )
    .unwrap();
    assert!(child.authorize_path(AccessKind::Read, "a.txt").is_ok());
    assert!(child.authorize_path(AccessKind::Read, "a.rs").is_err());
    let mut config = parent.snapshot().security_config();
    config.rules.push(PermissionRule {
        operation: AccessKind::Read,
        pattern: "workspace/secret.txt".into(),
        effect: PermissionEffect::Deny,
    });
    replace_local(
        &parent,
        Arc::new(SecurityManager::new(config, directory.path().to_path_buf()).unwrap()),
    );
    assert!(SecurityManager::child_view(parent, directory.path().to_path_buf(), scope).is_err());
    assert!(
        child
            .authorize_path(AccessKind::Read, "secret.txt")
            .is_err()
    );
}

#[test]
fn child_sandbox_intersects_and_tracks_parent_mode() {
    let (directory, parent) = fixture();
    std::fs::create_dir(directory.path().join("limited")).unwrap();
    set_local_sandbox_mode(&parent, SandboxMode::Restricted);
    let child = SecurityManager::child_view(
        parent.clone(),
        directory.path().to_path_buf(),
        FilesystemScope {
            read: Some(vec!["limited".into()]),
            write: Some(vec![]),
        },
    )
    .unwrap();
    let (config, read, write) = child.child_sandbox_boundary().unwrap().unwrap();
    assert!(config.enabled && config.fail_closed);
    assert!(!config.allow_system_read && !config.allow_temp_write);
    assert_eq!(
        read,
        vec![directory.path().join("limited").canonicalize().unwrap()]
    );
    assert!(write.is_empty());
    assert!(child.sandbox_invocation("true", None).unwrap().is_some());
    set_local_sandbox_mode(&parent, SandboxMode::Off);
    assert!(child.sandbox_invocation("true", None).unwrap().is_none());
    assert_eq!(child.sandbox_mode(), SandboxMode::Off);
}

#[test]
fn unrepresentable_glob_sandbox_fails_closed() {
    let (directory, parent) = fixture();
    set_local_sandbox_mode(&parent, SandboxMode::Restricted);
    let child = SecurityManager::child_view(
        parent,
        directory.path().to_path_buf(),
        FilesystemScope {
            read: Some(vec!["*.txt".into()]),
            write: Some(vec![]),
        },
    )
    .unwrap();
    assert!(
        child
            .sandbox_invocation("true", None)
            .err()
            .unwrap()
            .contains("cannot safely represent")
    );
}

#[test]
fn child_sandbox_rejects_dynamic_parent_read_and_write_denies() {
    for operation in [AccessKind::Read, AccessKind::Write] {
        let (directory, parent) = fixture();
        let mut config = parent.snapshot().security_config();
        config.sandbox.enabled = true;
        config.sandbox.allow_temp_write = false;
        replace_local(
            &parent,
            Arc::new(SecurityManager::new(config.clone(), directory.path().to_path_buf()).unwrap()),
        );
        let child = SecurityManager::child_view(
            parent.clone(),
            directory.path().to_path_buf(),
            FilesystemScope::default(),
        )
        .unwrap();
        assert!(child.sandbox_invocation("true", None).unwrap().is_some());
        config.rules.push(PermissionRule {
            operation,
            pattern: "workspace/secret/**".into(),
            effect: PermissionEffect::Deny,
        });
        replace_local(
            &parent,
            Arc::new(SecurityManager::new(config, directory.path().to_path_buf()).unwrap()),
        );
        assert!(child.authorize_path(operation, "secret/value").is_err());
        let error = child
            .sandbox_invocation("true", None)
            .err()
            .expect("unproven parent subtree must fail closed");
        assert!(error.contains("cannot prove subtree coverage"), "{error}");
    }
}

#[test]
fn child_sandbox_system_exception_cannot_bypass_parent_read_deny() {
    let (directory, parent) = fixture();
    let mut config = parent.snapshot().security_config();
    config.sandbox.enabled = true;
    config.sandbox.allow_system_read = true;
    config.sandbox.allow_temp_write = false;
    config.rules.push(PermissionRule {
        operation: AccessKind::Read,
        pattern: "/etc/**".into(),
        effect: PermissionEffect::Deny,
    });
    replace_local(
        &parent,
        Arc::new(SecurityManager::new(config, directory.path().to_path_buf()).unwrap()),
    );
    // A grant proves workspace coverage but does not authorize system reads.
    parent
        .snapshot()
        .grant_path(AccessKind::Read, directory.path(), true)
        .unwrap();
    let child = SecurityManager::child_view(
        parent,
        directory.path().to_path_buf(),
        FilesystemScope::default(),
    )
    .unwrap();
    let (config, _, _) = child.child_sandbox_boundary().unwrap().unwrap();
    assert!(!config.allow_system_read);
    assert!(!config.allow_temp_write);
}

#[test]
fn child_sandbox_temp_exception_cannot_bypass_parent_write_deny() {
    let (directory, parent) = fixture();
    let mut config = parent.snapshot().security_config();
    config.sandbox.enabled = true;
    config.sandbox.allow_temp_write = true;
    config.rules.push(PermissionRule {
        operation: AccessKind::Write,
        pattern: format!(
            "{}/**",
            std::env::temp_dir().canonicalize().unwrap().display()
        ),
        effect: PermissionEffect::Deny,
    });
    replace_local(
        &parent,
        Arc::new(SecurityManager::new(config, directory.path().to_path_buf()).unwrap()),
    );
    parent
        .snapshot()
        .grant_path(AccessKind::Write, directory.path(), true)
        .unwrap();
    let child = SecurityManager::child_view(
        parent,
        directory.path().to_path_buf(),
        FilesystemScope::default(),
    )
    .unwrap();
    assert!(child.sandbox_invocation("true", None).is_err());
}

#[test]
fn filesystem_scope_defaults_and_empty_lists_are_distinct() {
    assert_eq!(
        serde_json::from_str::<FilesystemScope>("{}").unwrap(),
        FilesystemScope::default()
    );
    let (directory, parent) = fixture();
    let child = SecurityManager::child_view(
        parent,
        directory.path().to_path_buf(),
        FilesystemScope {
            read: Some(vec![]),
            write: Some(vec![]),
        },
    )
    .unwrap();
    assert!(child.authorize_path(AccessKind::Read, ".").is_err());
    assert!(child.authorize_path(AccessKind::Write, ".").is_err());
}

#[test]
fn validation_aggregates_workspace_and_all_scope_errors_atomically() {
    let (directory, parent) = fixture();
    let invalid = FilesystemScope {
        read: Some(vec![String::new(), String::new()]),
        write: Some(vec![String::new(), String::new()]),
    };
    let error = SecurityManager::child_view(
        parent.clone(),
        directory.path().join("missing"),
        invalid.clone(),
    )
    .err()
    .unwrap();
    for expected in [
        "workspace",
        "filesystem.read[0]",
        "filesystem.read[1]",
        "filesystem.write[0]",
        "filesystem.write[1]",
    ] {
        assert!(error.contains(expected), "{error}");
    }
    let child = SecurityManager::child_view(
        parent,
        directory.path().to_path_buf(),
        FilesystemScope::default(),
    )
    .unwrap();
    let before = child.filesystem_scope();
    assert!(child.update_filesystem_scope(invalid).is_err());
    assert_eq!(child.filesystem_scope(), before);
}

#[test]
fn scope_widening_proves_directories_and_preserves_uncertain_globs() {
    let (directory, parent) = fixture();
    std::fs::create_dir(directory.path().join("sub")).unwrap();
    let scope = |path: &str| FilesystemScope {
        read: Some(vec![path.into()]),
        write: Some(vec![path.into()]),
    };
    let child =
        SecurityManager::child_view(parent, directory.path().to_path_buf(), scope("sub")).unwrap();
    assert!(child.scope_change_only_broadens(scope(".")).unwrap());
    assert!(child.scope_change_only_broadens(scope("./**")).unwrap());
    assert!(
        !child
            .scope_change_only_broadens(scope("sub/*.txt"))
            .unwrap()
    );
    assert!(child.scope_change_only_broadens(scope("sub/**")).unwrap());
}

#[test]
fn larger_write_scope_does_not_prove_execute_scope_widening() {
    let (directory, parent) = fixture();
    std::fs::create_dir(directory.path().join("sub")).unwrap();
    let child = SecurityManager::child_view(
        parent,
        directory.path().to_path_buf(),
        FilesystemScope {
            read: Some(vec!["sub".into()]),
            write: Some(vec!["sub".into()]),
        },
    )
    .unwrap();
    assert!(
        !child
            .scope_change_only_broadens(FilesystemScope {
                read: Some(vec![]),
                write: Some(vec![".".into()])
            })
            .unwrap()
    );
}

#[test]
fn widening_changes_new_sandbox_boundaries_not_prepared_invocations() {
    let (directory, parent) = fixture();
    std::fs::create_dir(directory.path().join("sub")).unwrap();
    set_local_sandbox_mode(&parent, SandboxMode::Restricted);
    let child = SecurityManager::child_view(
        parent,
        directory.path().to_path_buf(),
        FilesystemScope {
            read: Some(vec!["sub".into()]),
            write: Some(vec!["sub".into()]),
        },
    )
    .unwrap();
    let (_, old_read, old_write) = child.child_sandbox_boundary().unwrap().unwrap();
    child
        .update_filesystem_scope(FilesystemScope {
            read: Some(vec![".".into()]),
            write: Some(vec![".".into()]),
        })
        .unwrap();
    let (_, new_read, new_write) = child.child_sandbox_boundary().unwrap().unwrap();
    let root = directory.path().canonicalize().unwrap();
    assert_eq!(old_read, vec![root.join("sub")]);
    assert_eq!(old_write, vec![root.join("sub")]);
    assert_eq!(new_read, vec![root.clone()]);
    assert_eq!(new_write, vec![root]);
}
