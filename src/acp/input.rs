use agent_client_protocol::v1::schema::{ContentBlock, EmbeddedResourceResource};
use async_openai::types::responses::{
    ImageDetail, InputContent, InputImageContent, InputMessage, InputRole, MessageItem,
    OutputStatus,
};
use base64::Engine;

use crate::conversation::Conversation;

/// Convert a prompt atomically, leaving vision filtering to the runner's request projection.
pub(super) fn append_prompt(
    conversation: &mut Conversation,
    blocks: Vec<ContentBlock>,
) -> Result<(), String> {
    if blocks.is_empty() {
        return Err("Prompt must contain at least one content block".into());
    }

    let mut content = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            ContentBlock::Text(text) => content.push(InputContent::InputText(text.text.into())),
            ContentBlock::ResourceLink(link) => {
                let mut text = format!("Resource reference: {}\nURI: {}", link.name, link.uri);
                if let Some(description) = link.description {
                    text.push_str(&format!("\n{description}"));
                }
                content.push(InputContent::InputText(text.into()));
            }
            ContentBlock::Resource(resource) => match resource.resource {
                EmbeddedResourceResource::TextResourceContents(resource) => {
                    content.push(InputContent::InputText(
                        format!("Resource: {}\n{}", resource.uri, resource.text).into(),
                    ));
                }
                EmbeddedResourceResource::BlobResourceContents(resource) => {
                    let mime_type = resource
                        .mime_type
                        .as_deref()
                        .unwrap_or("application/octet-stream");
                    if mime_type.starts_with("image/") {
                        content.push(InputContent::InputText(
                            format!("Resource: {}", resource.uri).into(),
                        ));
                        content.push(image_content(resource.blob, mime_type)?);
                    } else {
                        content.push(InputContent::InputText(
                            format!(
                                "Resource: {}\nMIME type: {mime_type}\nBase64 content: {}",
                                resource.uri, resource.blob
                            )
                            .into(),
                        ));
                    }
                }
                _ => return Err("Unsupported embedded resource content".into()),
            },
            ContentBlock::Image(image) => {
                content.push(image_content(image.data, &image.mime_type)?);
            }
            ContentBlock::Audio(_) => return Err("Audio prompt content is not supported".into()),
            _ => return Err("Unsupported prompt content block".into()),
        }
    }

    conversation.add_input_message(MessageItem::Input(InputMessage {
        content,
        role: InputRole::User,
        status: Some(OutputStatus::Completed),
    }));
    Ok(())
}

fn image_content(data: String, mime_type: &str) -> Result<InputContent, String> {
    if !mime_type.starts_with("image/")
        || mime_type.len() == "image/".len()
        || mime_type.contains([',', ';'])
        || mime_type.chars().any(char::is_whitespace)
    {
        return Err(format!("Invalid image MIME type: {mime_type}"));
    }
    if data.is_empty() {
        return Err("Image content must not be empty".into());
    }
    base64::engine::general_purpose::STANDARD
        .decode(&data)
        .map_err(|error| format!("Invalid base64 image content: {error}"))?;
    Ok(InputContent::InputImage(InputImageContent {
        detail: ImageDetail::Auto,
        file_id: None,
        image_url: Some(format!("data:{mime_type};base64,{data}")),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::responses::{InputItem, InputParam, Item};
    use serde_json::{Value, json};

    fn block(value: Value) -> ContentBlock {
        serde_json::from_value(value).unwrap()
    }

    fn user_content(conversation: &Conversation, vision_enabled: bool) -> Vec<InputContent> {
        let InputParam::Items(items) =
            conversation.to_input_param_with_vision("test/model", None, None, None, vision_enabled)
        else {
            panic!("expected input items");
        };
        items
            .into_iter()
            .find_map(|item| match item {
                InputItem::Item(Item::Message(MessageItem::Input(message)))
                    if message.role == InputRole::User =>
                {
                    Some(message.content)
                }
                _ => None,
            })
            .unwrap_or_default()
    }

    fn text(content: &InputContent) -> &str {
        let InputContent::InputText(text) = content else {
            panic!("expected text");
        };
        &text.text
    }

    #[test]
    fn text_and_resource_links_preserve_order_without_fetching() {
        let mut conversation = Conversation::new();
        append_prompt(&mut conversation, vec![
            block(json!({"type":"text", "text":"Review this"})),
            block(json!({"type":"resource_link", "name":"source", "uri":"file:///does-not-exist", "description":"Read only if needed"})),
            block(json!({"type":"text", "text":"Then explain"})),
        ]).unwrap();
        let content = user_content(&conversation, true);
        assert_eq!(content.len(), 3);
        assert_eq!(text(&content[0]), "Review this");
        assert_eq!(
            text(&content[1]),
            "Resource reference: source\nURI: file:///does-not-exist\nRead only if needed"
        );
        assert_eq!(text(&content[2]), "Then explain");
    }

    #[test]
    fn embedded_resources_preserve_text_and_binary_content() {
        let mut conversation = Conversation::new();
        append_prompt(&mut conversation, vec![
            block(json!({"type":"resource", "resource":{"uri":"file:///source.rs", "text":"fn main() {}", "mimeType":"text/plain"}})),
            block(json!({"type":"resource", "resource":{"uri":"file:///binary", "blob":"AAAA"}})),
        ]).unwrap();
        let content = user_content(&conversation, true);
        assert_eq!(
            text(&content[0]),
            "Resource: file:///source.rs\nfn main() {}"
        );
        assert_eq!(
            text(&content[1]),
            "Resource: file:///binary\nMIME type: application/octet-stream\nBase64 content: AAAA"
        );
    }

    #[test]
    fn images_and_embedded_images_respect_reversible_vision_filter() {
        let mut conversation = Conversation::new();
        append_prompt(&mut conversation, vec![
            block(json!({"type":"image", "data":"AAAA", "mimeType":"image/png", "uri":"https://not-fetched.invalid/image"})),
            block(json!({"type":"resource", "resource":{"uri":"file:///image", "blob":"AAAA", "mimeType":"image/jpeg"}})),
        ]).unwrap();
        assert_eq!(conversation.image_count(), 2);
        assert!(
            user_content(&conversation, false)
                .iter()
                .all(|part| matches!(part, InputContent::InputText(_)))
        );
        let content = user_content(&conversation, true);
        let urls: Vec<_> = content
            .iter()
            .filter_map(|part| match part {
                InputContent::InputImage(image) => image.image_url.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            ["data:image/png;base64,AAAA", "data:image/jpeg;base64,AAAA"]
        );
    }

    #[test]
    fn invalid_prompts_leave_existing_history_unchanged() {
        for invalid in [
            json!({"type":"audio", "data":"AAAA", "mimeType":"audio/wav"}),
            json!({"type":"image", "data":"!invalid", "mimeType":"image/png"}),
            json!({"type":"image", "data":"", "mimeType":"image/png"}),
            json!({"type":"image", "data":"AAAA", "mimeType":"text/plain"}),
        ] {
            let mut conversation = Conversation::new();
            append_prompt(
                &mut conversation,
                vec![block(json!({"type":"text", "text":"original"}))],
            )
            .unwrap();
            let before = serde_json::to_value(conversation.to_input_param_with_vision(
                "test/model",
                None,
                None,
                None,
                true,
            ))
            .unwrap();
            assert!(
                append_prompt(
                    &mut conversation,
                    vec![
                        block(json!({"type":"text", "text":"must not append"})),
                        block(invalid),
                    ]
                )
                .is_err()
            );
            assert_eq!(
                serde_json::to_value(conversation.to_input_param_with_vision(
                    "test/model",
                    None,
                    None,
                    None,
                    true,
                ))
                .unwrap(),
                before
            );
        }
        assert!(append_prompt(&mut Conversation::new(), vec![]).is_err());
    }
}
