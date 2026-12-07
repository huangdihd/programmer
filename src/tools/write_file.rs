// Copyright (C) 2026 huangdihd
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

use async_openai::types::responses::Tool;
use serde::Deserialize;
use serde_json::json;

use super::function_tool;

pub const NAME: &str = "write_file";

pub fn tool() -> Tool {
    function_tool(
        NAME,
        "Write text to a file, creating it (and any missing parent directories) \
         or replacing its ENTIRE contents if it already exists. Unlike edit_file, \
         this replaces the whole file — use edit_file for targeted changes.",
        json!({
            "path": {
                "type": "string",
                "description": "Path to the file to write."
            },
            "content": {
                "type": "string",
                "description": "The full contents to write to the file."
            }
        }),
        &["path", "content"],
    )
}

#[derive(Deserialize)]
struct Args {
    path: String,
    content: String,
}

pub async fn run(arguments: &str) -> Result<String, String> {
    let security = crate::security::SecurityManager::standalone()?;
    run_with_security(arguments, &security).await
}

pub(crate) async fn run_with_security(
    arguments: &str,
    security: &crate::security::SecurityManager,
) -> Result<String, String> {
    run_with_security_scope(arguments, security, 0).await
}

pub(crate) async fn run_with_security_scope(
    arguments: &str,
    security: &crate::security::SecurityManager,
    scope: u64,
) -> Result<String, String> {
    let args: Args = match serde_json::from_str(arguments) {
        Ok(args) => args,
        Err(error) => {
            return Err(format!(
                "error: invalid arguments: {error}. No file contents were written."
            ));
        }
    };

    let path = security
        .authorize_path(crate::security::policy::AccessKind::Write, &args.path)
        .map_err(|error| format!("{error}. No file contents were written."))?;
    let current = match tokio::fs::read(&path).await {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!(
                "error: could not inspect {}: {error}. No file contents were written.",
                path.display()
            ));
        }
    };
    security
        .validate_write_scoped(scope, &path, current.as_deref())
        .map_err(|error| format!("{error}. No file contents were written."))?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(error) = tokio::fs::create_dir_all(parent).await
    {
        return Err(format!(
            "error: could not create {}: {error}. No file contents were written; some parent directories may have been created.",
            parent.display()
        ));
    }

    match tokio::fs::write(&path, &args.content).await {
        Ok(()) => {
            security.record_read_scoped(scope, &path, args.content.as_bytes());
            // Binary prior contents cannot be represented faithfully as an ACP text diff.
            if let Ok(old_text) = current.as_deref().map(std::str::from_utf8).transpose() {
                super::record_file_diff(&path, old_text, &args.content);
            }
            Ok(format!(
                "wrote {} bytes to {} successfully. This confirms the file write only, not build or test success.",
                args.content.len(),
                args.path
            ))
        }
        Err(error) => Err(format!(
            "error: could not write {}: {error}. The write was attempted; file contents may be partially changed and parent directories may have been created. Read the file before retrying.",
            path.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_results_distinguish_validation_and_success() {
        let root =
            std::env::temp_dir().join(format!("programmer-write-result-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let security =
            crate::security::SecurityManager::new(Default::default(), root.clone()).unwrap();
        assert!(
            run_with_security("{}", &security)
                .await
                .unwrap_err()
                .contains("No file contents were written")
        );
        let path = root.join("nested/file.txt");
        let result = run_with_security(
            &json!({"path":path,"content":"hello"}).to_string(),
            &security,
        )
        .await
        .unwrap();
        assert!(result.contains("wrote 5 bytes"));
        assert!(result.contains("not build or test success"));
        assert_eq!(tokio::fs::read_to_string(path).await.unwrap(), "hello");
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn refuses_unread_and_stale_existing_files() {
        let root =
            std::env::temp_dir().join(format!("programmer-write-guard-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let path = root.join("file.txt");
        tokio::fs::write(&path, "initial").await.unwrap();
        let security =
            crate::security::SecurityManager::new(Default::default(), root.clone()).unwrap();
        let write = serde_json::json!({"path": path, "content": "agent"}).to_string();

        let unread = run_with_security(&write, &security).await.unwrap_err();
        assert!(unread.contains("has not been read"));

        let read = serde_json::json!({"path": path}).to_string();
        crate::tools::read_file::run_with_security(&read, &security)
            .await
            .unwrap();
        tokio::fs::write(&path, "external").await.unwrap();

        let stale = run_with_security(&write, &security).await.unwrap_err();
        assert!(stale.contains("changed after the last read"));
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "external");
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn independent_agent_scopes_reject_stale_parallel_writes() {
        let root = std::env::temp_dir().join(format!(
            "programmer-agent-write-guard-{}",
            uuid::Uuid::new_v4()
        ));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let path = root.join("file.txt");
        tokio::fs::write(&path, "initial").await.unwrap();
        let security =
            crate::security::SecurityManager::new(Default::default(), root.clone()).unwrap();
        let read = serde_json::json!({"path": path}).to_string();
        crate::tools::read_file::run_with_security_scope(&read, &security, 1)
            .await
            .unwrap();
        crate::tools::read_file::run_with_security_scope(&read, &security, 2)
            .await
            .unwrap();

        let first = serde_json::json!({"path": path, "content": "first"}).to_string();
        run_with_security_scope(&first, &security, 1).await.unwrap();

        let second = serde_json::json!({"path": path, "content": "second"}).to_string();
        let error = run_with_security_scope(&second, &security, 2)
            .await
            .unwrap_err();
        assert!(error.contains("changed after the last read"));

        let _ = tokio::fs::remove_dir_all(root).await;
    }
}
