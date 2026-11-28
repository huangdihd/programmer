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

//! Bridges MCP servers into the model's tool list.
//!
//! Discovery side: every MCP tool becomes an OpenAI function tool named
//! `mcp__<server>__<tool>`, and servers with resources/prompts get synthetic
//! `resources_list` / `resources_read` / `prompts_list` / `prompts_get`
//! tools. Execution side: [`run_mcp_call`] routes a call with an `mcp__`
//! prefix to the right server and operation.

use async_openai::types::responses::{
    FunctionCallOutput, FunctionToolCall, InputContent, InputTextContent, Tool,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};

use crate::mcp::{McpManager, types::ToolContent};

// ---------------------------------------------------------------------------
// Discovery: MCP → tool definitions
// ---------------------------------------------------------------------------

/// Append every MCP-derived tool definition to `tools`.
pub(crate) fn extend_with_mcp_tools(tools: &mut Vec<Tool>, mgr: &McpManager) {
    for (fqn, mcp_tool) in mgr.all_tools() {
        tools.push(mcp_function_tool(
            &fqn,
            mcp_tool.description,
            mcp_tool.inputSchema,
        ));
    }
    // Expose MCP resource operations as synthetic tools.
    // Names like `mcp__<server>__resources_list` / `__resources_read`
    // are unlikely to collide with real MCP tools.
    for (_fqn, server_name, _resource) in mgr.all_resources() {
        let list_fqn = format!("mcp__{}__resources_list", server_name);
        if !tools.iter().any(|t| tool_name(t) == Some(&list_fqn[..])) {
            tools.push(mcp_function_tool(
                &list_fqn,
                Some(format!(
                    "List all resources exposed by MCP server '{server_name}'."
                )),
                serde_json::json!({ "type": "object", "properties": {} }),
            ));
        }
        let read_fqn = format!("mcp__{}__resources_read", server_name);
        if !tools.iter().any(|t| tool_name(t) == Some(&read_fqn[..])) {
            let desc = format!(
                "Read a resource from MCP server '{server_name}'. Call \
                 resources_list first to see available URIs, then pass the \
                 desired URI."
            );
            tools.push(mcp_function_tool(
                &read_fqn,
                Some(desc),
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "uri": {
                            "type": "string",
                            "description": "The URI of the resource to read (as returned by resources_list)."
                        }
                    },
                    "required": ["uri"]
                }),
            ));
        }
    }
    // Expose MCP prompt operations as synthetic tools.
    for (_fqn, server_name, _prompt) in mgr.all_prompts() {
        let list_fqn = format!("mcp__{}__prompts_list", server_name);
        if !tools.iter().any(|t| tool_name(t) == Some(&list_fqn[..])) {
            let desc = format!("List all prompt templates from MCP server '{server_name}'.");
            tools.push(mcp_function_tool(
                &list_fqn,
                Some(desc),
                serde_json::json!({ "type": "object", "properties": {} }),
            ));
        }
        let get_fqn = format!("mcp__{}__prompts_get", server_name);
        if !tools.iter().any(|t| tool_name(t) == Some(&get_fqn[..])) {
            let desc = format!(
                "Get a prompt template from MCP server '{server_name}'. \
                 Call prompts_list first to see available prompts, then \
                 pass the prompt name and any optional arguments."
            );
            tools.push(mcp_function_tool(
                &get_fqn,
                Some(desc),
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "The prompt name (as returned by prompts_list)."
                        },
                        "arguments": {
                            "type": "object",
                            "description": "Optional prompt arguments (key-value pairs)."
                        }
                    },
                    "required": ["name"]
                }),
            ));
        }
    }
}

/// Bridge one MCP tool into an OpenAI function tool.
///
/// An MCP tool's `inputSchema` is already a complete JSON Schema object (with
/// its own `properties`/`required`), so it becomes the function `parameters`
/// verbatim. Wrapping it in another `{ properties: … }` would misplace its
/// `required` array as a property value and the API rejects the whole tool.
/// MCP schemas rarely satisfy OpenAI's strict-mode constraints, so strict
/// validation is disabled for them.
fn mcp_function_tool(
    fqn: &str,
    description: Option<String>,
    input_schema: serde_json::Value,
) -> Tool {
    use async_openai::types::responses::FunctionTool;

    let description = description.unwrap_or_else(|| format!("MCP tool: {fqn}"));
    let parameters = if input_schema.is_object() {
        input_schema
    } else {
        // No-parameter tools may send a null/empty schema; give the API a
        // valid empty object rather than a bare scalar.
        serde_json::json!({ "type": "object", "properties": {} })
    };
    Tool::Function(FunctionTool {
        name: fqn.to_string(),
        description: Some(description),
        parameters: Some(parameters),
        strict: Some(false),
        defer_loading: None,
    })
}

/// Extract the tool name from a [`Tool`] enum. Returns `None` for
/// non-Function variants (which we don't produce).
fn tool_name(tool: &Tool) -> Option<&str> {
    match tool {
        Tool::Function(f) => Some(&f.name),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Execution: dispatch an mcp__ call
// ---------------------------------------------------------------------------

/// Run a tool call whose name starts with `mcp__`, routing resource and
/// prompt operations separately from regular tool calls.
pub(crate) async fn run_mcp_call(
    call: &FunctionToolCall,
    mcp: Option<&McpManager>,
) -> Result<FunctionCallOutput, String> {
    let Some(mgr) = mcp else {
        return Err("error: MCP not available (no servers connected)".to_string());
    };
    if let Some(server) = suffixed_server(&call.name, "__resources_list") {
        resources_list(mgr, server).map(FunctionCallOutput::Text)
    } else if let Some(server) = suffixed_server(&call.name, "__resources_read") {
        resources_read(mgr, server, &call.arguments)
            .await
            .map(FunctionCallOutput::Text)
    } else if let Some(server) = suffixed_server(&call.name, "__prompts_list") {
        prompts_list(mgr, server).map(FunctionCallOutput::Text)
    } else if let Some(server) = suffixed_server(&call.name, "__prompts_get") {
        prompts_get(mgr, server, &call.arguments)
            .await
            .map(FunctionCallOutput::Text)
    } else {
        call_tool(mgr, &call.name, &call.arguments).await
    }
}

/// `mcp__<server><suffix>` → `<server>`.
fn suffixed_server<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    name.strip_prefix("mcp__")?.strip_suffix(suffix)
}

/// Whether `name` is one of the read-only resource/prompt tools synthesized by
/// this bridge. A real MCP tool with the same fully-qualified name is present
/// in `McpToolProvider::declared_tool_read_only`, so this fallback is only reached
/// for names the bridge generated itself.
pub(crate) fn is_synthetic_read_only(name: &str, mgr: &McpManager) -> bool {
    if let Some(server) = suffixed_server(name, "__resources_list")
        .or_else(|| suffixed_server(name, "__resources_read"))
    {
        return mgr
            .all_resources()
            .iter()
            .any(|(_, resource_server, _)| resource_server == server);
    }
    if let Some(server) =
        suffixed_server(name, "__prompts_list").or_else(|| suffixed_server(name, "__prompts_get"))
    {
        return mgr
            .all_prompts()
            .iter()
            .any(|(_, prompt_server, _)| prompt_server == server);
    }
    false
}

fn resources_list(mgr: &McpManager, server: &str) -> Result<String, String> {
    let resources = mgr.all_resources();
    let server_resources: Vec<_> = resources.iter().filter(|(_, s, _)| s == server).collect();
    if server_resources.is_empty() {
        return Ok(format!(
            "No resources available from MCP server '{server}'."
        ));
    }
    let lines: Vec<String> = server_resources
        .iter()
        .map(|(_, _, r)| {
            format!(
                "uri: {}\n  name: {}{}",
                r.uri,
                r.name,
                r.description
                    .as_ref()
                    .map(|d| format!("\n  description: {d}"))
                    .unwrap_or_default(),
            )
        })
        .collect();
    Ok(lines.join("\n\n"))
}

async fn resources_read(mgr: &McpManager, server: &str, arguments: &str) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct ReadArgs {
        uri: String,
    }
    let args: ReadArgs =
        serde_json::from_str(arguments).map_err(|e| format!("error: invalid arguments: {e}"))?;
    match mgr.read_resource(server, &args.uri).await {
        Ok(result) => Ok(resource_result_text(&result)),
        Err(e) => Err(format!("error: MCP resource read failed: {e}")),
    }
}

fn prompts_list(mgr: &McpManager, server: &str) -> Result<String, String> {
    let prompts = mgr.all_prompts();
    let server_prompts: Vec<_> = prompts.iter().filter(|(_, s, _)| s == server).collect();
    if server_prompts.is_empty() {
        return Ok(format!("No prompts available from MCP server '{server}'."));
    }
    let lines: Vec<String> = server_prompts
        .iter()
        .map(|(_, _, p)| {
            let mut s = format!(
                "name: {}{}",
                p.name,
                p.description
                    .as_ref()
                    .map(|d| format!("\n  description: {d}"))
                    .unwrap_or_default()
            );
            if let Some(args) = &p.arguments {
                s.push_str("\n  arguments:");
                for a in args {
                    let req = if a.required == Some(true) {
                        " (required)"
                    } else {
                        ""
                    };
                    s.push_str(&format!(
                        "\n    - {}:{}{}",
                        a.name,
                        a.description
                            .as_ref()
                            .map(|d| format!(" {d}"))
                            .unwrap_or_default(),
                        req
                    ));
                }
            }
            s
        })
        .collect();
    Ok(lines.join("\n\n"))
}

async fn prompts_get(mgr: &McpManager, server: &str, arguments: &str) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct PromptGetArgs {
        name: String,
        #[serde(default)]
        arguments: Option<serde_json::Value>,
    }
    let args: PromptGetArgs =
        serde_json::from_str(arguments).map_err(|e| format!("error: invalid arguments: {e}"))?;
    match mgr.get_prompt(server, &args.name, args.arguments).await {
        Ok(result) => Ok(prompt_result_text(&result)),
        Err(e) => Err(format!("error: MCP prompt get failed: {e}")),
    }
}

async fn call_tool(
    mgr: &McpManager,
    fqn: &str,
    arguments: &str,
) -> Result<FunctionCallOutput, String> {
    let arguments = serde_json::from_str(arguments).map_err(|error| {
        format!("error: invalid MCP arguments: not valid JSON: {error}. Not executed: no request was sent to the MCP server.")
    })?;
    match mgr.call_tool(fqn, arguments).await {
        Ok(result) => named_tool_result_output(fqn, result),
        Err(e) => Err(format!("error: MCP tool call failed: {e}")),
    }
}

fn named_tool_result_output(
    fqn: &str,
    result: crate::mcp::types::CallToolResult,
) -> Result<FunctionCallOutput, String> {
    if result.isError != Some(true) {
        return tool_content_output(&result.content);
    }
    tool_result_output(result).map_err(|details| {
        let identity = fqn
            .strip_prefix("mcp__")
            .unwrap_or(fqn)
            .replacen("__", "/", 1);
        format!("error: MCP tool {identity} reported an error: {details}")
    })
}

/// An MCP tool error is a failed tool outcome, not a successful text response.
fn tool_result_output(
    result: crate::mcp::types::CallToolResult,
) -> Result<FunctionCallOutput, String> {
    if result.isError == Some(true) {
        let details = summarized_text(
            result.content.iter().map(|part| match part {
                ToolContent::Text { text } => (Some(text.as_str()), part.content_type()),
                _ => (None, part.content_type()),
            }),
            "MCP",
        );
        return Err(details);
    }
    tool_content_output(&result.content)
}

fn tool_content_output(content: &[ToolContent]) -> Result<FunctionCallOutput, String> {
    if content.is_empty() {
        return Ok(FunctionCallOutput::Text("[empty result]".into()));
    }
    if !content
        .iter()
        .any(|part| matches!(part, ToolContent::Image { .. }))
    {
        return Ok(FunctionCallOutput::Text(summarized_text(
            content.iter().map(|part| match part {
                ToolContent::Text { text } => (Some(text.as_str()), part.content_type()),
                _ => (None, part.content_type()),
            }),
            "MCP",
        )));
    }

    let mut output = Vec::with_capacity(content.len());
    let omitted: Vec<_> = content
        .iter()
        .filter(|part| !matches!(part, ToolContent::Text { .. } | ToolContent::Image { .. }))
        .map(ToolContent::content_type)
        .collect();
    let mut omission_written = false;
    for part in content {
        match part {
            ToolContent::Text { text } => {
                output.push(InputContent::InputText(InputTextContent {
                    text: text.clone(),
                }));
            }
            ToolContent::Image { data, mime_type } => {
                let bytes = STANDARD
                    .decode(data)
                    .map_err(|error| format!("error: invalid MCP {mime_type} image: {error}"))?;
                let image = crate::commands::image_content_from_bytes(&bytes)
                    .map_err(|error| format!("error: invalid MCP {mime_type} image: {error}"))?;
                output.push(InputContent::InputImage(image));
            }
            _ if !omission_written => {
                output.push(InputContent::InputText(InputTextContent {
                    text: omission_summary("MCP", &omitted),
                }));
                omission_written = true;
            }
            _ => {}
        }
    }
    Ok(FunctionCallOutput::Content(output))
}

fn omission_summary(context: &str, types: &[&str]) -> String {
    let mut unique = types.to_vec();
    unique.sort_unstable();
    unique.dedup();
    format!(
        "[{} non-text {context} content item(s) omitted: {}]",
        types.len(),
        unique.join(", ")
    )
}

// Place the aggregate notice at the first omitted item; preserve text order.
fn summarized_text<'a>(
    items: impl Iterator<Item = (Option<&'a str>, &'a str)>,
    context: &str,
) -> String {
    let items: Vec<_> = items.collect();
    if items.is_empty() {
        return "[empty result]".into();
    }
    let omitted: Vec<_> = items
        .iter()
        .filter(|(text, _)| text.is_none())
        .map(|(_, kind)| *kind)
        .collect();
    let mut lines = Vec::new();
    let mut omission_written = false;
    for (text, _) in items {
        if let Some(text) = text {
            lines.push(text.to_owned());
        } else if !omission_written {
            lines.push(omission_summary(context, &omitted));
            omission_written = true;
        }
    }
    lines.join("\n")
}

fn resource_result_text(result: &crate::mcp::types::ReadResourceResult) -> String {
    summarized_text(
        result.contents.iter().map(|part| match part {
            crate::mcp::types::ResourceContent::Text { text, .. } => {
                (Some(text.as_str()), part.content_type())
            }
            _ => (None, part.content_type()),
        }),
        "resource",
    )
}

fn prompt_result_text(result: &crate::mcp::types::GetPromptResult) -> String {
    if result.messages.is_empty() && result.description.is_none() {
        return "[empty result]".into();
    }
    let omitted: Vec<_> = result
        .messages
        .iter()
        .filter(|message| {
            !matches!(
                message.content,
                crate::mcp::types::PromptContent::Text { .. }
            )
        })
        .map(|message| message.content.content_type())
        .collect();
    let mut lines = Vec::new();
    if let Some(description) = &result.description {
        lines.push(format!("description: {description}"));
    }
    let mut omission_written = false;
    for message in &result.messages {
        match &message.content {
            crate::mcp::types::PromptContent::Text { text } => {
                lines.push(format!("[{}]\n{text}", message.role))
            }
            _ if !omission_written => {
                lines.push(omission_summary("prompt", &omitted));
                omission_written = true;
            }
            _ => {}
        }
    }
    lines.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_server_error_has_exact_prefix_and_failed_result() {
        let result = serde_json::from_value(serde_json::json!({
            "isError": true, "content": [{"type": "text", "text": "denied"}]
        }))
        .unwrap();
        assert_eq!(
            named_tool_result_output("mcp__files__write", result),
            Err("error: MCP tool files/write reported an error: denied".into())
        );
    }

    #[test]
    fn unknown_and_audio_items_keep_actual_types_and_total_count() {
        let result: crate::mcp::types::CallToolResult = serde_json::from_value(serde_json::json!({
            "content": [
                {"type": "audio", "data": "AA==", "mimeType": "audio/wav"},
                {"type": "future_widget"}, {"type": "audio"},
                {"type": "resource", "resource": {"uri": "file:///x"}}
            ]
        }))
        .unwrap();
        assert_eq!(
            tool_content_output(&result.content).unwrap(),
            FunctionCallOutput::Text(
                "[4 non-text MCP content item(s) omitted: audio, future_widget, resource]".into()
            )
        );
    }

    #[test]
    fn resource_and_prompt_omissions_and_empty_results_are_explicit() {
        let resource = serde_json::from_value(serde_json::json!({"contents": [
            {"type": "blob", "uri": "file:///x", "blob": "AA=="},
            {"type": "future_resource"}
        ]}))
        .unwrap();
        assert_eq!(
            resource_result_text(&resource),
            "[2 non-text resource content item(s) omitted: blob, future_resource]"
        );
        let prompt = serde_json::from_value(serde_json::json!({"messages": [
            {"role": "user", "content": {"type": "audio"}},
            {"role": "user", "content": {"type": "future_prompt"}}
        ]}))
        .unwrap();
        assert_eq!(
            prompt_result_text(&prompt),
            "[2 non-text prompt content item(s) omitted: audio, future_prompt]"
        );
        assert_eq!(
            resource_result_text(
                &serde_json::from_value(serde_json::json!({"contents": []})).unwrap()
            ),
            "[empty result]"
        );
        assert_eq!(
            prompt_result_text(
                &serde_json::from_value(serde_json::json!({"messages": []})).unwrap()
            ),
            "[empty result]"
        );
    }

    #[test]
    fn successful_mcp_conversion_preserves_text_order_and_resource_placeholder() {
        let content = vec![
            ToolContent::Text {
                text: "first".into(),
            },
            ToolContent::Resource {
                resource: serde_json::json!({"uri": "file:///example"}),
            },
            ToolContent::Text {
                text: "last".into(),
            },
        ];
        assert_eq!(
            tool_content_output(&content),
            Ok(FunctionCallOutput::Text(
                "first\n[1 non-text MCP content item(s) omitted: resource]\nlast".into()
            ))
        );
    }

    #[test]
    fn successful_mcp_results_keep_normal_text_conversion() {
        for is_error in [serde_json::Value::Null, serde_json::json!(false)] {
            let result = serde_json::from_value(serde_json::json!({
                "isError": is_error,
                "content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]
            }))
            .unwrap();
            assert_eq!(
                tool_result_output(result),
                Ok(FunctionCallOutput::Text("one\ntwo".into()))
            );
        }
    }

    #[test]
    fn mcp_tool_error_is_failed_and_retains_server_details() {
        let result = serde_json::from_value(serde_json::json!({
            "isError": true,
            "content": [{"type": "text", "text": "permission denied by remote"}]
        }))
        .unwrap();
        let error = tool_result_output(result).unwrap_err();
        assert!(error.contains("permission denied by remote"));
        assert!(error.contains("permission denied by remote"));
        assert!(error.contains("permission denied by remote"));
    }

    #[test]
    fn mcp_empty_and_non_text_errors_are_not_silent_successes() {
        for content in [
            serde_json::json!([]),
            serde_json::json!([
                {"type": "image", "mimeType": "image/png", "data": "invalid base64"},
                {"type": "resource", "resource": {"uri": "file:///example"}}
            ]),
        ] {
            let result =
                serde_json::from_value(serde_json::json!({"isError": true, "content": content}))
                    .unwrap();
            let error = tool_result_output(result).unwrap_err();
            assert!(error.contains("[empty result]") || error.contains("non-text MCP"));
            assert!(error.contains("[empty result]") || error.contains("non-text MCP"));
        }
        assert_eq!(
            tool_content_output(&[]),
            Ok(FunctionCallOutput::Text("[empty result]".into()))
        );
    }

    #[tokio::test]
    async fn invalid_mcp_json_is_rejected_before_server_routing() {
        let manager = McpManager::from_config_with_updates(&[], ".", |_, _| {}).await;
        let error = call_tool(&manager, "mcp__missing__tool", "{")
            .await
            .unwrap_err();
        assert!(error.contains("invalid MCP arguments"));
        assert!(error.contains("no request was sent"));
        assert!(!error.contains("not found"));
    }

    #[test]
    fn mcp_schema_passes_through_without_rewrapping() {
        // A typical MCP inputSchema with a required field.
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "query": { "type": "string" } },
            "required": ["query"]
        });
        let Tool::Function(f) = mcp_function_tool(
            "mcp__codegraph__search",
            Some("desc".into()),
            schema.clone(),
        ) else {
            panic!("expected a function tool");
        };
        // Parameters must be the schema verbatim — NOT wrapped so that
        // `required` lands inside `properties` (which the API rejects).
        assert_eq!(f.parameters.as_ref().unwrap(), &schema);
        assert_eq!(
            f.parameters.as_ref().unwrap()["required"],
            serde_json::json!(["query"])
        );
        assert!(
            f.parameters.as_ref().unwrap()["properties"]
                .get("required")
                .is_none()
        );
        assert_eq!(f.strict, Some(false));
        assert_eq!(f.name, "mcp__codegraph__search");
    }

    #[test]
    fn mcp_non_object_schema_becomes_empty_object() {
        let Tool::Function(f) = mcp_function_tool("mcp__x__y", None, serde_json::Value::Null)
        else {
            panic!("expected a function tool");
        };
        assert_eq!(f.parameters.as_ref().unwrap()["type"], "object");
        assert!(f.description.as_deref().unwrap().contains("mcp__x__y"));
    }

    #[test]
    fn mcp_text_content_remains_a_text_output() {
        let content = vec![
            crate::mcp::types::ToolContent::Text { text: "one".into() },
            crate::mcp::types::ToolContent::Text { text: "two".into() },
        ];

        assert_eq!(
            tool_content_output(&content),
            Ok(FunctionCallOutput::Text("one\ntwo".into()))
        );
    }

    #[test]
    fn mcp_image_content_becomes_visual_input() {
        let content = vec![
            crate::mcp::types::ToolContent::Text {
                text: "screenshot".into(),
            },
            crate::mcp::types::ToolContent::Image {
                data: STANDARD.encode(b"\x89PNG\r\n\x1a\nfake"),
                mime_type: "image/png".into(),
            },
        ];

        let FunctionCallOutput::Content(output) = tool_content_output(&content).unwrap() else {
            panic!("expected multimodal MCP output");
        };
        assert!(matches!(
            &output[0],
            InputContent::InputText(text) if text.text == "screenshot"
        ));
        assert!(matches!(
            &output[1],
            InputContent::InputImage(image)
                if image.image_url.as_deref().is_some_and(|url| url.starts_with("data:image/png;base64,"))
        ));
    }

    #[test]
    fn suffixed_server_parses_operation_names() {
        assert_eq!(
            suffixed_server("mcp__fs__resources_list", "__resources_list"),
            Some("fs")
        );
        assert_eq!(suffixed_server("mcp__fs__read", "__resources_list"), None);
        assert_eq!(suffixed_server("not_mcp", "__resources_list"), None);
    }
}
