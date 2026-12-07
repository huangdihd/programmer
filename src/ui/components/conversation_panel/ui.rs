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

use crate::response::message_item::{MessageItem, extract_input_text};
use crate::ui::components::conversation_panel::conversation_panel::{
    ActivePhase, CachedLiveSlot, CachedParagraph, CachedToolGroup, ConversationPanel,
    ConversationPointerTarget, LiveGroupHeader, LiveParagraph, LiveParagraphContent,
    LiveRenderCache, MaterializedLiveCache, ToolGroupLayout, ViewportParagraphCache, is_foldable,
    live_response_message_key,
};
use crate::ui::components::conversation_panel::tool_group::{
    GroupReasoningRender, MemberHeader, ToolGroup, ToolGroupMember,
    build_tool_group_paragraph_with_reasoning_cache, discover_live_tool_groups,
    discover_tool_group_bridge_outputs, discover_tool_groups, function_call,
    is_hidden_runtime_tool,
};
use crate::ui::components::messages::assistant_message::AssistantMessage;
use crate::ui::components::messages::compacting_message::CompactingMessage;
use crate::ui::components::messages::error_message::ErrorMessage;
use crate::ui::components::messages::info_message::InfoMessage;
use crate::ui::components::messages::peer_exchange::PeerExchangeMessage;
use crate::ui::components::messages::pending_message::PendingMessage;
use crate::ui::components::messages::recall_message::RecallMessage;
use crate::ui::components::messages::tool_result::ToolResultMessage;
use crate::ui::components::messages::usage_message::UsageMessage;
use crate::ui::components::messages::user_message::UserMessage;
use crate::ui::components::messages::warning_message::WarningMessage;
use crate::ui::components::messages::welcome_message::WelcomeMessage;
use crate::ui::markdown_code_block::CodeCopyButton;
use crate::ui::markdown_theme::palette;
use crate::ui::theme::role;
use async_openai::types::responses::{
    FunctionCallOutputItemParam, InputItem, InputRole, Item, MessageItem as ApiMessageItem,
    OutputItem, ReasoningItem,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::widgets::Widget;
use ratatui_widgets::paragraph::Paragraph;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// Index-only history snapshot: payloads remain owned by Conversation. Appends
/// change length; rewrites change mutation_version even when length is unchanged.
#[derive(Debug, Default)]
pub(crate) struct HistoryDerived {
    length: usize,
    version: u64,
    outputs: HashMap<String, usize>,
    calls: HashSet<String>,
    groups: Vec<ToolGroup>,
    group_by_item: Vec<Option<usize>>,
    volatile: HashSet<usize>,
}

impl HistoryDerived {
    fn build(items: &[MessageItem], version: u64) -> Self {
        let mut result = Self {
            length: items.len(),
            version,
            groups: discover_tool_groups(items),
            group_by_item: vec![None; items.len()],
            ..Self::default()
        };
        for (index, item) in items.iter().enumerate() {
            match item {
                MessageItem::ToolOutput { output, .. } => {
                    result.outputs.insert(output.call_id.clone(), index);
                }
                MessageItem::Output(OutputItem::FunctionCall(call)) => {
                    result.calls.insert(call.call_id.clone());
                }
                _ => {}
            }
        }
        for (group_index, group) in result.groups.iter().enumerate() {
            for &index in group.member_indices.iter().chain(&group.absorbed) {
                result.group_by_item[index] = Some(group_index);
            }
        }
        for (index, item) in items.iter().enumerate() {
            if let Some(call) = function_call(item)
                && !result.outputs.contains_key(&call.call_id)
            {
                result.volatile.insert(index);
                if let Some(group) = result.group_by_item[index] {
                    result
                        .volatile
                        .insert(result.groups[group].member_indices[0]);
                }
            }
        }
        result
    }
}

#[derive(Debug, Default)]
pub(crate) struct HistoryEstimates {
    derived: Arc<HistoryDerived>,
    width: u16,
    expand_all: bool,
    expanded_groups: HashSet<String>,
    bridged: HashSet<usize>,
    heights: Vec<u16>,
    estimated_prefix: Vec<u32>,
    measured_prefix: Vec<u32>,
    lazy_indices: BTreeSet<usize>,
    layout_welcome_height: Option<u16>,
    #[cfg(test)]
    visited_entries: usize,
}

fn height_prefix(heights: impl IntoIterator<Item = u16>) -> Vec<u32> {
    let mut prefix = vec![0u32];
    for height in heights {
        prefix.push(
            prefix
                .last()
                .copied()
                .unwrap()
                .saturating_add(u32::from(height)),
        );
    }
    prefix
}

fn history_window(prefix: &[u32], top: u32, bottom: u32) -> std::ops::Range<usize> {
    let length = prefix.len().saturating_sub(1);
    let start = prefix
        .partition_point(|height| *height <= top)
        .saturating_sub(1)
        .min(length);
    let end = prefix
        .partition_point(|height| *height < bottom)
        .min(length);
    start..end.max(start)
}

struct HistoryOutputs<'a> {
    indices: &'a HashMap<String, usize>,
    items: &'a [MessageItem],
}

impl<'a> HistoryOutputs<'a> {
    fn contains_key(&self, key: &str) -> bool {
        self.indices.contains_key(key)
    }

    fn get(&self, key: &str) -> Option<(&'a FunctionCallOutputItemParam, bool, Option<&'a str>)> {
        let index = *self.indices.get(key)?;
        let MessageItem::ToolOutput {
            output,
            failed,
            approval_label,
        } = &self.items[index]
        else {
            unreachable!("history output index must point to a tool output");
        };
        Some((output, *failed, approval_label.as_deref()))
    }
}

/// Rough height estimate for an item, used to avoid expensive markdown rendering
/// for items far from the viewport. Returns a u16 line count.
fn estimate_item_height(item: &MessageItem, width: u16) -> u16 {
    let w = width.max(40) as usize;
    match item {
        MessageItem::Input(input) if is_hidden_developer_input(input) => 0,
        MessageItem::Input(input) if RecallMessage::from_input(input).is_some() => 1,
        MessageItem::Input(input) => {
            let text = extract_input_text(input).unwrap_or_default();
            rough_line_count(&text, w).saturating_add(input_image_rows(input))
        }
        MessageItem::Output(output) => match output {
            OutputItem::Reasoning(_) => 3, // rough
            OutputItem::Message(_) => 4,
            OutputItem::FunctionCall(call) if is_hidden_runtime_tool(call) => 0,
            OutputItem::FunctionCall(_) => 2,
            _ => 1,
        },
        MessageItem::ToolOutput { output, .. } => match &output.output {
            async_openai::types::responses::FunctionCallOutput::Text(t) => {
                rough_line_count(t, w).min(20)
            }
            async_openai::types::responses::FunctionCallOutput::Content(content) => {
                crate::ui::image_preview::estimated_rows(content).max(1)
            }
        },
        MessageItem::OpenAIError(_)
        | MessageItem::Error(_)
        | MessageItem::Warning(_)
        | MessageItem::Info(_) => 1,
        MessageItem::Meta { .. } | MessageItem::PeerExchange { .. } => 1,
        MessageItem::PeerDelegation { .. } => 3,
        MessageItem::Usage(_, _, _, _) => 1,
        // Usually collapsed to its one-line divider (like Reasoning, the
        // estimate ignores the expanded state — the real height comes from the
        // built paragraph).
        MessageItem::Compacted { .. } => 1,
    }
}

fn input_image_rows(input: &InputItem) -> u16 {
    match input {
        InputItem::Item(Item::Message(ApiMessageItem::Input(message))) => {
            crate::ui::image_preview::estimated_rows(&message.content)
        }
        InputItem::EasyMessage(message) => match &message.content {
            async_openai::types::responses::EasyInputContent::ContentList(content) => {
                crate::ui::image_preview::estimated_rows(content)
            }
            async_openai::types::responses::EasyInputContent::Text(_) => 0,
        },
        _ => 0,
    }
}

fn is_hidden_developer_input(input: &InputItem) -> bool {
    let developer = match input {
        InputItem::Item(Item::Message(ApiMessageItem::Input(message))) => {
            message.role == InputRole::Developer
        }
        InputItem::EasyMessage(message) => {
            message.role == async_openai::types::responses::Role::Developer
        }
        _ => false,
    };
    developer && RecallMessage::from_input(input).is_none()
}

/// Rough line count: chars / width, plus explicit newlines.
fn rough_line_count(text: &str, width: usize) -> u16 {
    let lines: u16 = text.lines().count() as u16;
    let wrapped: u16 = text
        .lines()
        .map(|l| (l.chars().count().max(1) / width.max(1)).max(1) as u16)
        .sum();
    lines.max(wrapped).max(1)
}

/// Render one paragraph from virtual conversation coordinates directly into
/// the viewport. A paragraph crossing the top edge is vertically scrolled;
/// everything below the viewport is clipped by the destination buffer.
fn virtual_window(
    item_top: u16,
    item_height: u16,
    viewport_top: u16,
    viewport: Rect,
) -> Option<(u16, Rect)> {
    let visible_top = item_top.max(viewport_top);
    let visible_bottom = item_top
        .saturating_add(item_height)
        .min(viewport_top.saturating_add(viewport.height));
    if visible_top >= visible_bottom {
        return None;
    }

    let source_offset = visible_top.saturating_sub(item_top);
    let destination_y = viewport
        .y
        .saturating_add(visible_top.saturating_sub(viewport_top));
    let destination = Rect::new(
        viewport.x,
        destination_y,
        viewport.width,
        visible_bottom.saturating_sub(visible_top),
    );
    Some((source_offset, destination))
}

/// User bubbles paint through the shared message gutter without moving text.
fn render_user_gutter(
    panel: Rect,
    viewport: Rect,
    item_top: u16,
    item_height: u16,
    viewport_top: u16,
    buf: &mut Buffer,
) {
    let outer_left = panel.x.saturating_add(u16::from(panel.width >= 3));
    let Some((_, visible)) = virtual_window(item_top, item_height, viewport_top, viewport) else {
        return;
    };
    for x in outer_left..viewport.x {
        for y in visible.y..visible.bottom() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_bg(crate::ui::markdown_theme::palette::SURFACE);
            }
        }
    }
}

fn render_virtual_paragraph(
    paragraph: &Arc<Paragraph<'static>>,
    item_top: u16,
    item_height: u16,
    viewport_top: u16,
    viewport: Rect,
    buf: &mut Buffer,
    clipped: &mut ViewportParagraphCache,
) {
    let Some((source_offset, destination)) =
        virtual_window(item_top, item_height, viewport_top, viewport)
    else {
        return;
    };

    if source_offset == 0 {
        paragraph.as_ref().render(destination, buf);
    } else {
        clipped
            .scrolled(paragraph, source_offset)
            .as_ref()
            .render(destination, buf);
    }
}

fn render_virtual_live_paragraph(
    paragraph: &LiveParagraphContent,
    item_top: u16,
    item_height: u16,
    viewport_top: u16,
    viewport: Rect,
    buf: &mut Buffer,
    clipped: &mut ViewportParagraphCache,
) {
    match paragraph {
        LiveParagraphContent::Paragraph(paragraph) => render_virtual_paragraph(
            paragraph,
            item_top,
            item_height,
            viewport_top,
            viewport,
            buf,
            clipped,
        ),
        LiveParagraphContent::Incremental(paragraph) => {
            let Some((source_offset, destination)) =
                virtual_window(item_top, item_height, viewport_top, viewport)
            else {
                return;
            };
            paragraph.render(destination, buf, source_offset);
        }
    }
}

fn render_virtual_borrowed_paragraph(
    paragraph: &Paragraph<'_>,
    item_top: u16,
    item_height: u16,
    viewport_top: u16,
    viewport: Rect,
    buf: &mut Buffer,
) {
    let Some((source_offset, destination)) =
        virtual_window(item_top, item_height, viewport_top, viewport)
    else {
        return;
    };
    if source_offset == 0 {
        paragraph.render(destination, buf);
    } else {
        paragraph
            .clone()
            .scroll((source_offset, 0))
            .render(destination, buf);
    }
}

/// The welcome card is small and not a paragraph, so clip it through a tiny
/// temporary buffer when the viewport starts inside it.
fn render_virtual_welcome(
    welcome: &WelcomeMessage,
    height: u16,
    viewport_top: u16,
    viewport: Rect,
    buf: &mut Buffer,
) {
    if viewport_top >= height {
        return;
    }
    if viewport_top == 0 {
        welcome.render(
            Rect::new(viewport.x, viewport.y, viewport.width, height),
            buf,
        );
        return;
    }

    let mut card = Buffer::empty(Rect::new(0, 0, viewport.width, height));
    welcome.render(card.area, &mut card);
    let rows = height.saturating_sub(viewport_top).min(viewport.height);
    for row in 0..rows {
        for column in 0..viewport.width {
            let source = card[(column, viewport_top + row)].clone();
            if let Some(target) = buf.cell_mut((viewport.x + column, viewport.y + row)) {
                *target = source;
            }
        }
    }
}

fn restore_bottom_follow(panel: &mut ConversationPanel) {
    if !panel.stick_to_bottom && panel.scroll_view_state.is_at_bottom() {
        panel.stick_to_bottom = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn live_cache_matches(
    cache: &LiveRenderCache,
    response_revision: u64,
    content_width: u16,
    tool_title_modifier: Modifier,
    conversation_len: usize,
    conversation_mutation_version: u64,
    expanded_items: &HashSet<usize>,
    live_expanded_items: &HashSet<usize>,
) -> bool {
    cache.response_revision == response_revision
        && cache.content_width == content_width
        && (!cache.animates_tool_titles || cache.tool_title_modifier == tool_title_modifier)
        && cache.conversation_len == conversation_len
        && cache.conversation_mutation_version == conversation_mutation_version
        && cache.expanded_items == *expanded_items
        && cache.live_expanded_items == *live_expanded_items
}

fn materialize_live_cache(
    cache: &LiveRenderCache,
    live_expanded_groups: &HashSet<String>,
    expanded_tool_groups: &HashSet<String>,
    expand_all: bool,
) -> MaterializedLiveCache {
    let mut paragraphs = Vec::with_capacity(cache.slots.len());
    let mut headers = Vec::with_capacity(cache.slots.len());
    for slot in &cache.slots {
        let (paragraph, group_header) =
            materialize_live_slot(slot, live_expanded_groups, expanded_tool_groups, expand_all);
        paragraphs.push(paragraph);
        headers.push(group_header);
    }
    (paragraphs, headers)
}

fn materialize_live_slot(
    slot: &CachedLiveSlot,
    live_expanded_groups: &HashSet<String>,
    expanded_tool_groups: &HashSet<String>,
    expand_all: bool,
) -> (LiveParagraph, LiveGroupHeader) {
    match slot {
        CachedLiveSlot::Fixed {
            paragraph,
            group_header,
        } => (paragraph.clone(), group_header.clone()),
        CachedLiveSlot::Explore {
            group_key,
            collapsed,
            collapsed_headers,
            expanded,
            expanded_headers,
        } => {
            let is_expanded = expand_all
                || live_expanded_groups.contains(group_key)
                || expanded_tool_groups.contains(group_key);
            let (paragraph, headers) = if is_expanded {
                (expanded, expanded_headers)
            } else {
                (collapsed, collapsed_headers)
            };
            (
                paragraph.clone(),
                Some((group_key.clone(), headers.clone())),
            )
        }
    }
}

fn empty_live_slot() -> CachedLiveSlot {
    CachedLiveSlot::Fixed {
        paragraph: (
            LiveParagraphContent::Paragraph(Arc::new(Paragraph::new(""))),
            0,
            Arc::new(Vec::new()),
        ),
        group_header: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_live_group_slot<'a>(
    tasks: &crate::tasks::TaskManager,
    group: &ToolGroup,
    conversation_items: &'a [MessageItem],
    receiving_items: &'a [(&'a OutputItem, bool)],
    outputs_by_call: &HistoryOutputs<'a>,
    expanded_items: &HashSet<usize>,
    live_expanded_items: &HashSet<usize>,
    live_index_base: usize,
    content_width: u16,
    group_expanded: bool,
    expand_all: bool,
    live_reasoning_text: &HashMap<usize, GroupReasoningRender>,
    live_reasoning_indices: &HashSet<usize>,
    image_previews: &crate::ui::image_preview::ImagePreviewStore,
    tool_title_modifier: Modifier,
) -> CachedLiveSlot {
    let live_outputs: Vec<Option<String>> = group
        .member_indices
        .iter()
        .map(|&member_index| {
            if member_index >= live_index_base {
                return None;
            }
            let call = function_call(&conversation_items[member_index]).unwrap();
            (!outputs_by_call.contains_key(call.call_id.as_str())
                && call.name == crate::tools::command::NAME)
                .then(|| crate::tools::command::live_output(tasks, &call.call_id))
                .flatten()
        })
        .collect();
    let members: Vec<ToolGroupMember<'_>> = group
        .member_indices
        .iter()
        .enumerate()
        .map(|(position, &member_index)| {
            if member_index < live_index_base {
                let call = function_call(&conversation_items[member_index]).unwrap();
                return ToolGroupMember {
                    index: member_index,
                    call,
                    output: outputs_by_call.get(call.call_id.as_str()),
                    live_output: live_outputs[position].as_deref(),
                    expanded: expand_all || expanded_items.contains(&member_index),
                };
            }
            let live_index = member_index - live_index_base;
            let call = match &receiving_items[live_index].0 {
                OutputItem::FunctionCall(call) => call,
                _ => unreachable!("group members are calls"),
            };
            ToolGroupMember {
                index: member_index,
                call,
                output: None,
                live_output: None,
                expanded: expand_all || live_expanded_items.contains(&live_index),
            }
        })
        .collect();
    let absorbed: Vec<(usize, &ReasoningItem, bool)> = group
        .absorbed
        .iter()
        .map(|&index| {
            if index < live_index_base {
                let item = match &conversation_items[index] {
                    MessageItem::Output(OutputItem::Reasoning(item)) => item,
                    _ => unreachable!("absorbed items are reasoning"),
                };
                return (index, item, expand_all || expanded_items.contains(&index));
            }
            let live_index = index - live_index_base;
            let item = match &receiving_items[live_index].0 {
                OutputItem::Reasoning(item) => item,
                _ => unreachable!("absorbed items are reasoning"),
            };
            (
                index,
                item,
                expand_all || live_expanded_items.contains(&live_index),
            )
        })
        .collect();
    let thought_in_progress = group
        .absorbed
        .iter()
        .chain(group.member_indices.iter())
        .filter(|&&index| index >= live_index_base)
        .any(|&index| receiving_items[index - live_index_base].1);

    if group.is_explore() {
        let (collapsed, collapsed_headers, collapsed_buttons) =
            build_tool_group_paragraph_with_reasoning_cache(
                group,
                &members,
                &absorbed,
                content_width,
                false,
                thought_in_progress,
                Some(live_reasoning_text),
                live_reasoning_indices,
                Some(image_previews),
                tool_title_modifier,
            );
        let collapsed_height = collapsed.line_count(content_width) as u16;
        let (expanded, expanded_headers, expanded_buttons) =
            build_tool_group_paragraph_with_reasoning_cache(
                group,
                &members,
                &absorbed,
                content_width,
                true,
                thought_in_progress,
                Some(live_reasoning_text),
                live_reasoning_indices,
                Some(image_previews),
                tool_title_modifier,
            );
        let expanded_height = expanded.line_count(content_width) as u16;
        CachedLiveSlot::Explore {
            group_key: group.key.clone(),
            collapsed: (
                LiveParagraphContent::Paragraph(Arc::new(collapsed)),
                collapsed_height,
                Arc::new(collapsed_buttons),
            ),
            collapsed_headers,
            expanded: (
                LiveParagraphContent::Paragraph(Arc::new(expanded)),
                expanded_height,
                Arc::new(expanded_buttons),
            ),
            expanded_headers,
        }
    } else {
        let (paragraph, member_headers, copy_buttons) =
            build_tool_group_paragraph_with_reasoning_cache(
                group,
                &members,
                &absorbed,
                content_width,
                group_expanded,
                thought_in_progress,
                Some(live_reasoning_text),
                live_reasoning_indices,
                Some(image_previews),
                tool_title_modifier,
            );
        let height = paragraph.line_count(content_width) as u16;
        CachedLiveSlot::Fixed {
            paragraph: (
                LiveParagraphContent::Paragraph(Arc::new(paragraph)),
                height,
                Arc::new(copy_buttons),
            ),
            group_header: Some((group.key.clone(), member_headers)),
        }
    }
}

/// Recover the actual injected text from this turn, never from the mutable
/// memory store. Older sessions without injection snapshots remain unavailable.
fn recalled_memory_snapshots(items: &[MessageItem]) -> Vec<String> {
    let mut snapshots = Vec::new();
    for item in items.iter().rev() {
        match item {
            MessageItem::Usage(..) | MessageItem::Compacted { .. } => break,
            MessageItem::Input(InputItem::Item(Item::Message(ApiMessageItem::Input(message)))) => {
                if message.role == InputRole::User {
                    break;
                }
                if message.role != InputRole::Developer {
                    continue;
                }
                for content in &message.content {
                    let async_openai::types::responses::InputContent::InputText(text) = content
                    else {
                        continue;
                    };
                    if text
                        .text
                        .starts_with("<!-- programmer-associated-memory-ids: ")
                        && let Some((_, body)) = text
                            .text
                            .split_once("Relevant memories from previous sessions:\n")
                    {
                        snapshots.push(body.trim().to_owned());
                    }
                }
            }
            MessageItem::Input(InputItem::EasyMessage(message))
                if message.role == async_openai::types::responses::Role::User =>
            {
                break;
            }
            _ => {}
        }
    }
    snapshots.reverse();
    snapshots
}

/// Builds the paragraph for a finished history item. Called at most once per
/// item (the result is cached in [`ConversationPanel::render_cache`]).
#[allow(clippy::too_many_arguments)]
fn build_item_paragraph(
    item: &MessageItem,
    content_width: u16,
    expanded: bool,
    tool_output: Option<(&FunctionCallOutputItemParam, bool, Option<&str>)>,
    live_output: Option<&str>,
    memory_snapshots: Vec<String>,
    image_previews: &crate::ui::image_preview::ImagePreviewStore,
    tool_title_modifier: Modifier,
) -> (Paragraph<'static>, Vec<CodeCopyButton>) {
    match item {
        MessageItem::ToolOutput { output, failed, .. } => {
            // Only reached for orphan results whose call is missing; results
            // with a call render inside that call's item.
            (
                ToolResultMessage::new(output, content_width)
                    .image_previews(image_previews)
                    .failed(*failed)
                    .expanded(expanded)
                    .into_paragraph(),
                Vec::new(),
            )
        }
        MessageItem::Input(input_item) => {
            if let Some(recall) = RecallMessage::from_input(input_item) {
                return (recall.into_paragraph(expanded, content_width), Vec::new());
            }
            (
                UserMessage::new(input_item, content_width)
                    .image_previews(image_previews)
                    .into_paragraph(),
                Vec::new(),
            )
        }
        MessageItem::Output(output_item) => AssistantMessage::new(output_item, content_width)
            .image_previews(image_previews)
            .expanded(expanded)
            .tool_output(tool_output)
            .live_output(live_output)
            .tool_title_modifier(tool_title_modifier)
            .into_paragraph(),
        MessageItem::OpenAIError(error) => (
            ErrorMessage::new(error.to_string()).into_paragraph(),
            Vec::new(),
        ),
        MessageItem::Error(message) => (
            ErrorMessage::new(message.clone()).into_paragraph(),
            Vec::new(),
        ),
        MessageItem::Info(message) => (
            InfoMessage::new(message.clone()).into_paragraph(),
            Vec::new(),
        ),
        MessageItem::PeerExchange {
            from,
            question,
            answer,
            ..
        } => (
            PeerExchangeMessage::new(from, question, answer.as_deref())
                .expanded(expanded)
                .into_paragraph(),
            Vec::new(),
        ),
        MessageItem::PeerDelegation {
            from, body, state, ..
        } => (
            crate::ui::components::messages::peer_delegation::paragraph(
                from,
                body.as_deref(),
                *state,
                expanded,
            ),
            Vec::new(),
        ),
        // The collapsed row names the note; expanding shows the exact text
        // the model received.
        MessageItem::Meta { label, text } => (
            InfoMessage::new(if expanded {
                // Pre-wrap so continuation rows keep the body's indent; the
                // notice indents only explicit lines. 3 = notice gutter,
                // 2 = body indent under the label.
                let room = usize::from(content_width.saturating_sub(5)).max(1);
                let body = text
                    .lines()
                    .flat_map(|line| crate::ui::text::wrap_to_width(line, room))
                    .map(|line| format!("  {line}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                format!("\u{25BE} {label}\n{body}")
            } else {
                format!("\u{25B8} {label}")
            })
            .into_paragraph(),
            Vec::new(),
        ),
        MessageItem::Warning(message) => (
            WarningMessage::new(message.clone()).into_paragraph(),
            Vec::new(),
        ),
        MessageItem::Usage(input, output, cached, recalled) => (
            UsageMessage::new(*input, *output, *cached, *recalled)
                .expanded(expanded)
                .memories(memory_snapshots)
                .into_paragraph(),
            Vec::new(),
        ),
        MessageItem::Compacted { summary } => {
            use ratatui::text::{Line, Span, Text};
            use ratatui::widgets::Wrap;
            let arrow = if expanded { "\u{25BE}" } else { "\u{25B8}" };
            let mut lines: Vec<Line<'static>> = vec![Line::from(Span::styled(
                format!("{arrow} \u{2500}\u{2500} context compacted \u{2500}\u{2500}"),
                Style::new().fg(palette::MUTED).add_modifier(Modifier::BOLD),
            ))];
            if expanded {
                for line in summary.lines() {
                    lines.push(Line::from(Span::styled(
                        line.to_string(),
                        Style::new().fg(palette::MUTED),
                    )));
                }
            }
            (
                Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
                Vec::new(),
            )
        }
    }
}

/// Inset the transcript once: outer left margin + message gutter, with the
/// existing right margin reserved for the overlay scrollbar. On narrow panels,
/// retain a content column before adding either left inset.
fn transcript_content_area(area: Rect) -> Rect {
    let outer_left = u16::from(area.width >= 3);
    let message_left = u16::from(area.width >= 4);
    let left = outer_left + message_left;
    Rect {
        x: area.x.saturating_add(left),
        width: area.width.saturating_sub(left + 1),
        ..area
    }
}

impl Widget for &mut ConversationPanel {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.frame_count = self.frame_count.wrapping_add(1);
        // All transcript items share this viewport, including live Markdown,
        // cached paragraphs and mouse coordinates. Keep the panel's outer
        // margins plus one extra left column here, not in individual messages.
        let content_area = transcript_content_area(area);
        let content_width = content_area.width;
        let image_previews = self.image_previews.clone();
        let tool_title_modifier =
            crate::ui::components::status_bar::status_bar::tool_title_modifier();
        // Pull a completed background Markdown result into the front buffer
        // before calculating live layout. No Markdown parser is run on this
        // render thread.
        self.prepare_live_markdown(content_width);
        // Keep the semantic follow flag consistent with the actual scroll
        // position. A response can finish between frames and increase the
        // virtual height; if the previous frame was already at the bottom,
        // continue following the new bottom even if an intermediate event did
        // not update the flag.
        restore_bottom_follow(self);
        let stick_to_bottom = self.stick_to_bottom;
        let welcome_message = WelcomeMessage;
        let welcome_height = welcome_message.line_count(content_width);
        let mut content_height: u16 = welcome_height;

        // Snapshot the shared conversation for this frame. The guard borrows
        // from a local Arc clone (not `self`), so the render cache below can be
        // borrowed mutably alongside; it is dropped as soon as the cached
        // paragraphs are built, before any rendering.
        let conv_arc = self.conversation.clone();
        let conv = conv_arc.lock().unwrap();
        self.queue_committed_markdown_jobs(&conv.items, content_width);

        let width_changed = self.render_cache.width != content_width;
        let mutation_changed = self.render_cache.seen_mutation_version != conv.mutation_version;
        if width_changed || mutation_changed {
            self.render_cache.width = content_width;
            self.render_cache.seen_mutation_version = conv.mutation_version;
            self.render_cache.entries.clear();
            // Cached paragraphs and their private-use image markers are one
            // cache generation. Drop pointer ids too because the fresh image
            // registry starts allocating ids from zero again.
            self.invalidate_image_previews();
            self.selection = None;
        }

        // A response is appended to `conv` before the commit event reaches the
        // UI. Keep its worker keys addressable by absolute history index so a
        // still-running background job can finish the hand-off without making
        // the first committed frame parse the full document synchronously.
        let mut committed_reasoning_text: HashMap<usize, GroupReasoningRender> = HashMap::new();
        let mut committed_pending_reasoning = HashSet::new();
        for (&index, key) in &self.live_markdown_history_keys {
            let Some(MessageItem::Output(output)) = conv.items.get(index) else {
                continue;
            };
            let snapshot = self.live_markdown_front.get(key).filter(|snapshot| {
                // A fold toggle is a new view request, but the previous-width
                // paragraph is still a valid front buffer while the worker
                // materializes the target fold state.
                snapshot.width == content_width
            });
            if let Some(snapshot) = snapshot {
                if let Some(text) = &snapshot.reasoning_text {
                    committed_reasoning_text.insert(
                        index,
                        GroupReasoningRender {
                            text: text.clone(),
                            copy_buttons: snapshot.copy_buttons.clone(),
                        },
                    );
                }
            } else if matches!(output, OutputItem::Reasoning(_)) {
                committed_pending_reasoning.insert(index);
            }
        }

        let live_response_revision = self
            .receiving_response
            .as_ref()
            .map(|response| response.item_render_revision())
            .unwrap_or_default();
        let live_cache_hit = self.live_render_cache.as_ref().is_some_and(|cache| {
            live_cache_matches(
                cache,
                live_response_revision,
                content_width,
                tool_title_modifier,
                conv.items.len(),
                conv.mutation_version,
                &self.expanded_items,
                &self.live_expanded_items,
            )
        });
        // Borrow the live protocol items instead of cloning the growing
        // Markdown payload on every cache miss. A small owned copy is created
        // only when a committed tool run may bridge into the stream; the
        // ordinary standalone Markdown path never needs it.
        let receiving_items: Vec<(&OutputItem, bool)> = if live_cache_hit {
            Vec::new()
        } else {
            self.receiving_response
                .as_ref()
                .map(|receiving_response| receiving_response.message_item_refs())
                .unwrap_or_default()
        };
        let live_output_refs: Vec<&OutputItem> = receiving_items
            .iter()
            .map(|(output_item, _)| *output_item)
            .collect();
        let (bridge_group, bridged_committed_items) = if live_cache_hit {
            (
                None,
                self.live_render_cache
                    .as_ref()
                    .unwrap()
                    .bridged_committed_items
                    .clone(),
            )
        } else {
            let bridge_group = discover_tool_group_bridge_outputs(&conv.items, &live_output_refs);
            let bridged_committed_items: HashSet<usize> = bridge_group
                .iter()
                .flat_map(|group| group.member_indices.iter().chain(group.absorbed.iter()))
                .copied()
                .filter(|&index| index < conv.items.len())
                .collect();
            (bridge_group, bridged_committed_items)
        };

        // Tool calls render together with their result as one message: map each
        // call_id to its result, and collect the call ids so the standalone
        // result items can be hidden (they draw inside their call's entry).
        if self.render_cache.derived.length != conv.items.len()
            || self.render_cache.derived.version != conv.mutation_version
        {
            self.render_cache.derived =
                Arc::new(HistoryDerived::build(&conv.items, conv.mutation_version));
            // Groups only change when history does, so new groups are found
            // here rather than by walking every group on every frame.
            for group in &self.render_cache.derived.groups {
                if !self.seen_tool_groups.contains(&group.key) {
                    self.seen_tool_groups.insert(group.key.clone());
                    if group
                        .member_indices
                        .iter()
                        .any(|index| self.expanded_items.contains(index))
                    {
                        self.expanded_tool_groups.insert(group.key.clone());
                    }
                }
            }
        }
        let derived = self.render_cache.derived.clone();
        let outputs_by_call = HistoryOutputs {
            indices: &derived.outputs,
            items: &conv.items,
        };
        let call_ids = &derived.calls;
        let tool_groups = &derived.groups;
        let group_by_item = &derived.group_by_item;

        // Refresh the cache of finished messages. `items` is append-only, so an
        // entry is only rebuilt when the width changes (invalidating all), when
        // the user toggles that specific item's expand/collapse state, or when a
        // tool call's result arrives.
        let cache = &mut self.render_cache;
        if cache.entries.len() > conv.items.len() {
            cache.entries.truncate(conv.items.len());
        }

        // First pass: compute estimated heights for every item without
        // fully rendering them, so we can figure out which ones are visible.
        let estimates_changed = !Arc::ptr_eq(&cache.estimates.derived, &derived)
            || cache.estimates.width != content_width
            || cache.estimates.expand_all != self.expand_all
            || cache.estimates.expanded_groups != self.expanded_tool_groups
            || cache.estimates.bridged != bridged_committed_items;
        if estimates_changed {
            let mut est_heights: Vec<u16> = Vec::with_capacity(conv.items.len());
            for (index, &group_index) in group_by_item.iter().enumerate() {
                let mut h = if bridged_committed_items.contains(&index) {
                    0
                } else if let Some(group_index) = group_index {
                    let group = &tool_groups[group_index];
                    if group.member_indices[0] != index {
                        0
                    } else if self.expand_all || self.expanded_tool_groups.contains(&group.key) {
                        1 + group
                            .member_indices
                            .iter()
                            .chain(group.absorbed.iter())
                            .map(|&member| estimate_item_height(&conv.items[member], content_width))
                            .sum::<u16>()
                    } else {
                        2
                    }
                } else if matches!(&conv.items[index], MessageItem::ToolOutput { output, .. }
                if call_ids.contains(output.call_id.as_str()))
                {
                    0 // hidden inside its call's entry
                } else {
                    estimate_item_height(&conv.items[index], content_width)
                };
                if let MessageItem::Output(OutputItem::FunctionCall(call)) = &conv.items[index]
                    && let Some((output, _, _)) = outputs_by_call.get(call.call_id.as_str())
                    && let async_openai::types::responses::FunctionCallOutput::Content(content) =
                        &output.output
                {
                    h = h.saturating_add(crate::ui::image_preview::estimated_rows(content));
                }
                est_heights.push(h);
            }

            cache.estimates = HistoryEstimates {
                derived: derived.clone(),
                width: content_width,
                expand_all: self.expand_all,
                expanded_groups: self.expanded_tool_groups.clone(),
                bridged: bridged_committed_items.clone(),
                estimated_prefix: height_prefix(est_heights.iter().copied()),
                heights: est_heights,
                ..HistoryEstimates::default()
            };
        }
        let est_heights = &cache.estimates.heights;

        // With stick_to_bottom, the viewport covers roughly `area.height`
        // lines above the bottom. Build items within ~4 screenfuls; the
        // rest stay as cheap estimates until the user scrolls near them.
        let viewport_lines = area.height.max(20) as u32 * 4;
        let estimated_prefix = &cache.estimates.estimated_prefix;
        let estimated_total = estimated_prefix.last().copied().unwrap_or_default();
        let build_from = if estimated_total < viewport_lines {
            0
        } else {
            estimated_prefix
                .partition_point(|height| *height <= estimated_total - viewport_lines)
                .saturating_sub(1)
                .min(conv.items.len())
        };

        // When the user has scrolled away from the bottom, also build the
        // items overlapping the scroll window (plus a margin in both
        // directions), so scrolling up never lands on a blank placeholder.
        // Positions come from the cached heights (real for built entries,
        // estimates for lazy ones) — good enough to pick candidates, and
        // self-correcting as entries get built on subsequent frames.
        let stable_view = !estimates_changed
            && cache.expanded_items == self.expanded_items
            && self.live_markdown_history_dirty.is_empty()
            && cache.entries.len() == conv.items.len();
        let window = if stick_to_bottom {
            0..0
        } else {
            let offset_y = u32::from(self.scroll_view_state.offset().y);
            let top = offset_y
                .saturating_sub(viewport_lines)
                .saturating_sub(u32::from(welcome_height));
            let bottom = (offset_y + u32::from(area.height) + viewport_lines)
                .saturating_sub(u32::from(welcome_height));
            if stable_view {
                history_window(&cache.estimates.measured_prefix, top, bottom)
            } else {
                let prefix = height_prefix((0..conv.items.len()).map(|index| {
                    cache
                        .entries
                        .get(index)
                        .filter(|entry| !entry.lazy)
                        .map_or(est_heights[index], |entry| entry.height)
                }));
                history_window(&prefix, top, bottom)
            }
        };

        // Only unmaterialized visible entries and unfinished tools need work on
        // an unchanged frame. The ordered set avoids scanning all cached rows.
        let candidates: Vec<usize> = if stable_view {
            let mut candidates: Vec<usize> = derived
                .volatile
                .iter()
                .copied()
                .chain(cache.estimates.lazy_indices.range(build_from..).copied())
                .chain(cache.estimates.lazy_indices.range(window.clone()).copied())
                .collect();
            candidates.sort_unstable();
            candidates.dedup();
            candidates
        } else {
            (0..conv.items.len()).collect()
        };
        #[cfg(test)]
        {
            cache.estimates.visited_entries = candidates.len();
        }
        let mut entries_changed = !stable_view;
        cache.expanded_items.clone_from(&self.expanded_items);
        for index in candidates {
            let group_index = group_by_item[index];
            let expanded = self.expand_all || self.expanded_items.contains(&index);
            let group = group_index.map(|group_index| &tool_groups[group_index]);
            let is_group_start = group.is_some_and(|group| group.member_indices[0] == index);
            let hidden_group_member = group.is_some() && !is_group_start;
            let bridged_group_member = bridged_committed_items.contains(&index);
            let (hidden, tool_output) = match &conv.items[index] {
                MessageItem::ToolOutput { output, .. } => {
                    (call_ids.contains(output.call_id.as_str()), None)
                }
                MessageItem::Output(OutputItem::FunctionCall(call)) => (
                    is_hidden_runtime_tool(call),
                    outputs_by_call.get(call.call_id.as_str()),
                ),
                MessageItem::Input(input) => (is_hidden_developer_input(input), None),
                _ => (false, None),
            };
            let hidden = hidden || hidden_group_member || bridged_group_member;
            let has_output = tool_output.is_some();
            let effective_has_output = group
                .filter(|_| is_group_start)
                .map(|group| {
                    group.member_indices.iter().all(|&member_index| {
                        let call = function_call(&conv.items[member_index]).unwrap();
                        outputs_by_call.contains_key(call.call_id.as_str())
                    })
                })
                .unwrap_or(has_output);
            // A still-running `command` call streams its output live: fetch the
            // in-flight buffer and force a rebuild each frame while it grows, so
            // the panel shows output as it arrives rather than only the final
            // committed result.
            let live_output = match &conv.items[index] {
                MessageItem::Output(OutputItem::FunctionCall(call))
                    if !has_output && call.name == crate::tools::command::NAME =>
                {
                    crate::tools::command::live_output(&self.tasks, &call.call_id)
                }
                _ => None,
            };
            let foldable = is_foldable(&conv.items[index]);
            let in_viewport = index >= build_from || window.contains(&index);
            let animates_tool_title = !hidden
                && if is_group_start {
                    !effective_has_output
                } else {
                    matches!(
                        conv.items[index],
                        MessageItem::Output(OutputItem::FunctionCall(_))
                    ) && !has_output
                };
            let cached_tool_title_modifier = if animates_tool_title {
                tool_title_modifier
            } else {
                Modifier::empty()
            };
            let group_render_key = group.filter(|_| is_group_start).map(|group| {
                // Open runs stay collapsed by default, same as closed ones;
                // only the user's explicit expansion opens a group.
                let group_expanded =
                    self.expand_all || self.expanded_tool_groups.contains(&group.key);
                let member_states = group.member_indices.iter().map(|&member_index| {
                    let call = function_call(&conv.items[member_index]).unwrap();
                    let output = outputs_by_call.get(call.call_id.as_str());
                    format!(
                        "{}{}",
                        usize::from(self.expand_all || self.expanded_items.contains(&member_index)),
                        output.map_or('p', |(_, failed, _)| if failed { 'f' } else { 's' })
                    )
                });
                let absorbed_states = group.absorbed.iter().map(|&index| {
                    usize::from(self.expand_all || self.expanded_items.contains(&index)).to_string()
                });
                format!(
                    "{}:{}:{}",
                    usize::from(group_expanded),
                    member_states.collect::<String>(),
                    absorbed_states.collect::<String>()
                )
            });
            let group_has_live_output = group.filter(|_| is_group_start).is_some_and(|group| {
                self.expand_all
                    || self.expanded_tool_groups.contains(&group.key)
                        && group.member_indices.iter().any(|&member_index| {
                            let call = function_call(&conv.items[member_index]).unwrap();
                            !outputs_by_call.contains_key(call.call_id.as_str())
                                && call.name == crate::tools::command::NAME
                                && crate::tools::command::live_output(&self.tasks, &call.call_id)
                                    .is_some()
                        })
            });
            let history_dirty = if is_group_start {
                group.is_some_and(|group| {
                    group
                        .member_indices
                        .iter()
                        .chain(group.absorbed.iter())
                        .any(|index| self.live_markdown_history_dirty.contains(index))
                })
            } else {
                self.live_markdown_history_dirty.contains(&index)
            };
            let needs_build = live_output.is_some()
                || group_has_live_output
                || history_dirty
                || cache.entries.get(index).is_none_or(|entry| {
                    let cached_group_key = entry
                        .tool_group
                        .as_ref()
                        .map(|group| group.render_key.as_str());
                    entry.expanded != expanded
                        || entry.has_output != effective_has_output
                        || cached_group_key != group_render_key.as_deref()
                        || entry.hidden != hidden
                        || entry.tool_title_modifier != cached_tool_title_modifier
                        || (entry.lazy && in_viewport)
                });
            if needs_build {
                let entry = if hidden {
                    CachedParagraph {
                        paragraph: LiveParagraphContent::Paragraph(Arc::new(Paragraph::new(""))),
                        height: 0,
                        hidden: true,
                        expanded,
                        has_output: effective_has_output,
                        tool_title_modifier: cached_tool_title_modifier,
                        copy_buttons: Arc::new(Vec::new()),
                        foldable,
                        lazy: false,
                        tool_group: None,
                    }
                } else if !in_viewport {
                    CachedParagraph {
                        paragraph: LiveParagraphContent::Paragraph(Arc::new(Paragraph::new(""))),
                        height: est_heights[index],
                        hidden: false,
                        expanded,
                        has_output: effective_has_output,
                        tool_title_modifier: cached_tool_title_modifier,
                        copy_buttons: Arc::new(Vec::new()),
                        foldable,
                        lazy: true,
                        tool_group: group
                            .filter(|_| is_group_start)
                            .map(|group| CachedToolGroup {
                                key: group.key.clone(),
                                render_key: group_render_key.clone().unwrap(),
                                member_headers: Vec::new(),
                            }),
                    }
                } else if let Some(group) = group.filter(|_| is_group_start) {
                    let group_expanded =
                        self.expand_all || self.expanded_tool_groups.contains(&group.key);
                    let live_outputs: Vec<Option<String>> = group
                        .member_indices
                        .iter()
                        .map(|&member_index| {
                            let call = function_call(&conv.items[member_index]).unwrap();
                            (!outputs_by_call.contains_key(call.call_id.as_str())
                                && call.name == crate::tools::command::NAME)
                                .then(|| {
                                    crate::tools::command::live_output(&self.tasks, &call.call_id)
                                })
                                .flatten()
                        })
                        .collect();
                    let members: Vec<ToolGroupMember<'_>> = group
                        .member_indices
                        .iter()
                        .enumerate()
                        .map(|(position, &member_index)| {
                            let call = function_call(&conv.items[member_index]).unwrap();
                            ToolGroupMember {
                                index: member_index,
                                call,
                                output: outputs_by_call.get(call.call_id.as_str()),
                                live_output: live_outputs[position].as_deref(),
                                expanded: self.expand_all
                                    || self.expanded_items.contains(&member_index),
                            }
                        })
                        .collect();
                    let absorbed: Vec<(usize, &ReasoningItem, bool)> = group
                        .absorbed
                        .iter()
                        .map(|&index| {
                            let item = match &conv.items[index] {
                                MessageItem::Output(OutputItem::Reasoning(item)) => item,
                                _ => unreachable!("absorbed items are reasoning"),
                            };
                            (
                                index,
                                item,
                                self.expand_all || self.expanded_items.contains(&index),
                            )
                        })
                        .collect();
                    let (paragraph, member_headers, copy_buttons) =
                        build_tool_group_paragraph_with_reasoning_cache(
                            group,
                            &members,
                            &absorbed,
                            content_width,
                            group_expanded,
                            false,
                            Some(&committed_reasoning_text),
                            &committed_pending_reasoning,
                            Some(&image_previews),
                            tool_title_modifier,
                        );
                    let height = paragraph.line_count(content_width) as u16;
                    CachedParagraph {
                        paragraph: LiveParagraphContent::Paragraph(Arc::new(paragraph)),
                        height,
                        hidden: false,
                        expanded,
                        has_output: effective_has_output,
                        tool_title_modifier: cached_tool_title_modifier,
                        copy_buttons: Arc::new(copy_buttons),
                        foldable,
                        lazy: false,
                        tool_group: Some(CachedToolGroup {
                            key: group.key.clone(),
                            render_key: group_render_key.clone().unwrap(),
                            member_headers,
                        }),
                    }
                } else {
                    let history_snapshot = self
                        .live_markdown_history_keys
                        .get(&index)
                        .and_then(|key| self.live_markdown_front.get(key))
                        .filter(|snapshot| snapshot.width == content_width);
                    if let Some(snapshot) = history_snapshot {
                        let paragraph = snapshot.incremental.as_ref().map_or_else(
                            || LiveParagraphContent::Paragraph(snapshot.paragraph.clone()),
                            |paragraph| LiveParagraphContent::Incremental(paragraph.clone()),
                        );
                        CachedParagraph {
                            paragraph,
                            height: snapshot.height,
                            hidden: false,
                            expanded,
                            has_output: effective_has_output,
                            tool_title_modifier: cached_tool_title_modifier,
                            copy_buttons: snapshot.copy_buttons.clone(),
                            foldable,
                            lazy: false,
                            tool_group: None,
                        }
                    } else if self.live_markdown_history_keys.contains_key(&index) {
                        // The committed item is still being materialized by
                        // the worker. Keep it in the virtual layout without
                        // falling back to a synchronous Markdown parse.
                        CachedParagraph {
                            paragraph: LiveParagraphContent::Paragraph(Arc::new(Paragraph::new(
                                "…",
                            ))),
                            height: 1,
                            hidden: false,
                            expanded,
                            has_output: effective_has_output,
                            tool_title_modifier: cached_tool_title_modifier,
                            copy_buttons: Arc::new(Vec::new()),
                            foldable,
                            lazy: false,
                            tool_group: None,
                        }
                    } else {
                        let (paragraph, copy_buttons) = build_item_paragraph(
                            &conv.items[index],
                            content_width,
                            expanded,
                            tool_output,
                            live_output.as_deref(),
                            if expanded && matches!(&conv.items[index], MessageItem::Usage(..)) {
                                recalled_memory_snapshots(&conv.items[..index])
                            } else {
                                Vec::new()
                            },
                            &image_previews,
                            tool_title_modifier,
                        );
                        let height = paragraph.line_count(content_width) as u16;
                        CachedParagraph {
                            paragraph: LiveParagraphContent::Paragraph(Arc::new(paragraph)),
                            height,
                            hidden: false,
                            expanded,
                            has_output: effective_has_output,
                            tool_title_modifier: cached_tool_title_modifier,
                            copy_buttons: Arc::new(copy_buttons),
                            foldable,
                            lazy: false,
                            tool_group: None,
                        }
                    }
                };
                if needs_build && in_viewport && is_group_start {
                    if let Some(group) = group {
                        for &member_index in
                            group.member_indices.iter().chain(group.absorbed.iter())
                        {
                            self.live_markdown_history_dirty.remove(&member_index);
                        }
                    }
                } else if needs_build && in_viewport && group.is_none() {
                    self.live_markdown_history_dirty.remove(&index);
                }
                entries_changed = true;
                if entry.lazy {
                    cache.estimates.lazy_indices.insert(index);
                } else {
                    cache.estimates.lazy_indices.remove(&index);
                }
                if index < cache.entries.len() {
                    cache.entries[index] = entry;
                } else {
                    cache.entries.push(entry);
                }
            }
        }
        if entries_changed {
            cache.estimates.measured_prefix =
                height_prefix(cache.entries.iter().map(|entry| entry.height));
            // A new estimate generation can reuse existing paragraphs without
            // rebuilding them, but must still restore the lazy-entry index.
            if !stable_view {
                cache.estimates.lazy_indices = cache
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(index, entry)| entry.lazy.then_some(index))
                    .collect();
            }
        }
        let history_height = cache
            .estimates
            .measured_prefix
            .last()
            .copied()
            .unwrap_or_default();
        content_height =
            content_height.saturating_add(history_height.min(u32::from(u16::MAX)) as u16);

        let live_index_base = conv.items.len();
        if live_cache_hit {
            #[cfg(test)]
            {
                self.live_explore_cache_hits = self.live_explore_cache_hits.wrapping_add(1);
            }
            let (paragraphs, headers) = materialize_live_cache(
                self.live_render_cache.as_ref().unwrap(),
                &self.live_expanded_groups,
                &self.expanded_tool_groups,
                self.expand_all,
            );
            self.live_paragraphs = paragraphs;
            self.live_group_headers = headers;
        } else {
            // Generate a new live cache only when stream content or nested view
            // state changes. Explore groups pre-render both outer fold states;
            // standalone Markdown items use the same cache so animation ticks
            // do not clone their full OutputItem again.
            let mut live_groups = discover_live_tool_groups(&live_output_refs);
            for group in &mut live_groups {
                group.offset_indices(live_index_base);
            }
            if let Some(bridge_group) = bridge_group {
                live_groups.retain(|group| {
                    !group
                        .member_indices
                        .iter()
                        .chain(group.absorbed.iter())
                        .any(|&index| {
                            bridge_group
                                .member_indices
                                .iter()
                                .chain(bridge_group.absorbed.iter())
                                .any(|&bridge_index| bridge_index == index)
                        })
                });
                live_groups.push(bridge_group);
                live_groups.sort_by_key(|group| {
                    group
                        .member_indices
                        .iter()
                        .chain(group.absorbed.iter())
                        .filter(|&&index| index >= live_index_base)
                        .copied()
                        .min()
                        .unwrap_or(usize::MAX)
                });
            }
            for group in &live_groups {
                if !self.seen_tool_groups.contains(&group.key)
                    && self.seen_tool_groups.insert(group.key.clone())
                    && group.member_indices.iter().any(|&index| {
                        if index < live_index_base {
                            self.expanded_items.contains(&index)
                        } else {
                            self.live_expanded_items
                                .contains(&(index - live_index_base))
                        }
                    })
                {
                    self.live_expanded_groups.insert(group.key.clone());
                }
            }
            let mut live_group_by_item = vec![None; receiving_items.len()];
            for (group_index, group) in live_groups.iter().enumerate() {
                for &item_index in group.member_indices.iter().chain(group.absorbed.iter()) {
                    if item_index >= live_index_base {
                        live_group_by_item[item_index - live_index_base] = Some(group_index);
                    }
                }
            }

            // Live reasoning bodies are the expensive part of an expanded
            // Explore group.  Feed the latest completed worker text into the
            // cheap group assembler; a missing entry is represented by a
            // placeholder rather than triggering Markdown parsing here.
            // Include committed reasoning that is being bridged into this
            // still-live tool group. If its hand-off snapshot is not ready,
            // mark it pending too; otherwise the group renderer would fall
            // back to synchronous Markdown parsing for the old item.
            let mut reasoning_text = committed_reasoning_text.clone();
            let mut reasoning_pending = committed_pending_reasoning.clone();
            for (i, (item, _)) in receiving_items.iter().enumerate() {
                if !matches!(item, OutputItem::Reasoning(_)) {
                    continue;
                }
                let transcript_index = live_index_base + i;
                reasoning_pending.insert(transcript_index);
                if let Some(key) = live_response_message_key(item, i, self.live_markdown_generation)
                    && let Some(snapshot) = self.live_markdown_front.get(&key)
                    && snapshot.width == content_width
                    && let Some(text) = &snapshot.reasoning_text
                {
                    reasoning_text.insert(
                        transcript_index,
                        GroupReasoningRender {
                            text: text.clone(),
                            copy_buttons: snapshot.copy_buttons.clone(),
                        },
                    );
                }
            }

            let mut live_group_headers = Vec::with_capacity(receiving_items.len());
            let mut live_paragraphs = Vec::with_capacity(receiving_items.len());
            let mut cache_slots = Vec::with_capacity(receiving_items.len());
            let mut cacheable = !receiving_items.is_empty();
            for i in 0..receiving_items.len() {
                let (output_item, in_progress) = &receiving_items[i];
                let expanded = self.expand_all || self.live_expanded_items.contains(&i);
                if let Some(group_index) = live_group_by_item[i] {
                    let group = &live_groups[group_index];
                    let first_live_index = group
                        .member_indices
                        .iter()
                        .chain(group.absorbed.iter())
                        .filter(|&&index| index >= live_index_base)
                        .copied()
                        .min()
                        .expect("live group has a streaming item")
                        - live_index_base;
                    if first_live_index != i {
                        let slot = empty_live_slot();
                        let (paragraph, group_header) = materialize_live_slot(
                            &slot,
                            &self.live_expanded_groups,
                            &self.expanded_tool_groups,
                            self.expand_all,
                        );
                        live_paragraphs.push(paragraph);
                        live_group_headers.push(group_header);
                        cache_slots.push(slot);
                        continue;
                    }
                    if group.is_explore() {
                        #[cfg(test)]
                        {
                            self.live_explore_builds = self.live_explore_builds.wrapping_add(1);
                        }
                    } else {
                        cacheable = false;
                    }
                    let group_expanded = self.expand_all
                        || self.live_expanded_groups.contains(&group.key)
                        || self.expanded_tool_groups.contains(&group.key);
                    let slot = build_live_group_slot(
                        &self.tasks,
                        group,
                        &conv.items,
                        &receiving_items,
                        &outputs_by_call,
                        &self.expanded_items,
                        &self.live_expanded_items,
                        live_index_base,
                        content_width,
                        group_expanded,
                        self.expand_all,
                        &reasoning_text,
                        &reasoning_pending,
                        &image_previews,
                        tool_title_modifier,
                    );
                    let (paragraph, group_header) = materialize_live_slot(
                        &slot,
                        &self.live_expanded_groups,
                        &self.expanded_tool_groups,
                        self.expand_all,
                    );
                    live_paragraphs.push(paragraph);
                    live_group_headers.push(group_header);
                    cache_slots.push(slot);
                } else {
                    if matches!(output_item, OutputItem::FunctionCall(call) if is_hidden_runtime_tool(call))
                    {
                        let slot = empty_live_slot();
                        let (paragraph, group_header) = materialize_live_slot(
                            &slot,
                            &self.live_expanded_groups,
                            &self.expanded_tool_groups,
                            self.expand_all,
                        );
                        live_paragraphs.push(paragraph);
                        live_group_headers.push(group_header);
                        cache_slots.push(slot);
                        continue;
                    }
                    if !matches!(
                        output_item,
                        OutputItem::Message(_) | OutputItem::Reasoning(_)
                    ) {
                        // Function/tool items may expose a separately changing
                        // live output buffer, so keep rebuilding those frames.
                        cacheable = false;
                    }
                    // Ordinary live Markdown (including standalone reasoning)
                    // is generated by the background worker.  Keep the last
                    // completed paragraph visible while a newer one is being
                    // built.  Non-Markdown live items still use their cheap
                    // synchronous renderer; they must never disappear just
                    // because no worker key exists for them.
                    let paragraph = if let Some(key) =
                        live_response_message_key(output_item, i, self.live_markdown_generation)
                    {
                        self.live_markdown_front
                            .get(&key)
                            .filter(|snapshot| snapshot.width == content_width)
                            .map(|snapshot| {
                                let content = snapshot.incremental.as_ref().map_or_else(
                                    || LiveParagraphContent::Paragraph(snapshot.paragraph.clone()),
                                    |paragraph| {
                                        LiveParagraphContent::Incremental(paragraph.clone())
                                    },
                                );
                                (content, snapshot.height, snapshot.copy_buttons.clone())
                            })
                            .unwrap_or_else(|| {
                                // A one-line placeholder keeps the live item
                                // in the virtual layout without parsing its
                                // incomplete Markdown on this thread.
                                (
                                    LiveParagraphContent::Paragraph(Arc::new(Paragraph::new("…"))),
                                    1,
                                    Arc::new(Vec::new()),
                                )
                            })
                    } else {
                        let (paragraph, copy_buttons) =
                            AssistantMessage::new(output_item, content_width)
                                .in_progress(*in_progress)
                                .expanded(expanded)
                                .tool_title_modifier(tool_title_modifier)
                                .frame_count(self.frame_count)
                                .into_paragraph();
                        let height = paragraph.line_count(content_width) as u16;
                        (
                            LiveParagraphContent::Paragraph(Arc::new(paragraph)),
                            height,
                            Arc::new(copy_buttons),
                        )
                    };
                    live_paragraphs.push(paragraph.clone());
                    live_group_headers.push(None);
                    cache_slots.push(CachedLiveSlot::Fixed {
                        paragraph,
                        group_header: None,
                    });
                }
            }
            self.live_paragraphs = live_paragraphs;
            self.live_group_headers = live_group_headers;
            self.live_render_cache = cacheable.then(|| LiveRenderCache {
                response_revision: live_response_revision,
                content_width,
                tool_title_modifier,
                animates_tool_titles: receiving_items
                    .iter()
                    .any(|(item, _)| matches!(item, OutputItem::FunctionCall(_))),
                conversation_len: conv.items.len(),
                conversation_mutation_version: conv.mutation_version,
                expanded_items: self.expanded_items.clone(),
                live_expanded_items: self.live_expanded_items.clone(),
                bridged_committed_items: bridged_committed_items.clone(),
                slots: cache_slots,
            });
        }
        for (_, height, _) in &self.live_paragraphs {
            content_height = content_height.saturating_add(*height);
        }

        let compacting = (self.phase == ActivePhase::Compacting).then(|| {
            let paragraph = CompactingMessage::into_paragraph();
            let height = paragraph.line_count(content_width) as u16;
            (Arc::new(paragraph), height)
        });
        if let Some((_, height)) = &compacting {
            content_height = content_height.saturating_add(*height);
        }

        let pending = self.pending_message.as_ref().map(|text| {
            let paragraph = PendingMessage::new(text).into_paragraph();
            let height = paragraph.line_count(content_width) as u16;
            (paragraph, height)
        });
        if let Some((_, height)) = &pending {
            content_height = content_height.saturating_add(*height);
        }

        content_height = content_height.max(area.height);

        // New content arriving while the user is scrolled up shifts their view
        // relative to the content — count that as scroll activity so the
        // scrollbar appears as a "new messages" cue. (Field-level mutation:
        // `cache` below still holds a mutable borrow of `self`.)
        if !stick_to_bottom && content_height > self.last_content_height {
            crate::ui::components::conversation_panel::conversation_panel::note_scroll_activity_field(
                &mut self.last_scroll_activity_at,
            );
        }
        self.last_content_height = content_height;

        // Clamp the virtual scroll range after content height changes, then
        // follow the bottom while the user hasn't manually scrolled away.
        self.scroll_view_state.update(content_height, area.height);
        if stick_to_bottom {
            self.scroll_view_state.scroll_to_bottom();
        }

        // Paint directly into the viewport. This avoids `ScrollView`'s
        // width-by-full-content-height backing buffer, which made a large
        // expanded group expensive on every animation frame.
        let visible_top = self.scroll_view_state.offset().y;
        let visible_bottom = visible_top.saturating_add(area.height);
        let visible =
            |y: u16, height: u16| y < visible_bottom && y.saturating_add(height) > visible_top;
        let clipped_paragraphs = &mut self.viewport_paragraph_cache;
        clipped_paragraphs.begin_frame(visible_top);

        let mut y = 0u16;
        if visible(y, welcome_height) {
            render_virtual_welcome(
                &welcome_message,
                welcome_height,
                visible_top,
                content_area,
                buf,
            );
        }
        y = y.saturating_add(welcome_height);

        // Record each item's vertical extent (in buffer coordinates) so a click
        // can be mapped back to the item under the cursor.
        let mut layout = std::mem::take(&mut self.item_layout);
        let mut tool_group_layout = std::mem::take(&mut self.tool_group_layout);
        if entries_changed || cache.estimates.layout_welcome_height != Some(welcome_height) {
            layout.clear();
            tool_group_layout.clear();
            for (index, entry) in cache.entries.iter().enumerate() {
                layout.push((index, y, y.saturating_add(entry.height)));
                if let Some(group) = &entry.tool_group {
                    tool_group_layout.push(ToolGroupLayout {
                        key: group.key.clone(),
                        top: y,
                        bottom: y.saturating_add(entry.height),
                        live_index_base: None,
                        member_headers: group
                            .member_headers
                            .iter()
                            .map(|header| MemberHeader {
                                index: header.index,
                                top: y.saturating_add(header.top),
                                bottom: y.saturating_add(header.bottom),
                            })
                            .collect(),
                    });
                }
                y = y.saturating_add(entry.height);
            }
            cache.estimates.layout_welcome_height = Some(welcome_height);
        }
        let first_visible = layout.partition_point(|(_, _, bottom)| *bottom <= visible_top);
        for &(index, top, bottom) in &layout[first_visible..] {
            if top >= visible_bottom {
                break;
            }
            let entry = &cache.entries[index];
            y = top;
            if bottom > visible_top {
                if matches!(&conv.items[index], MessageItem::Input(input)
                    if !is_hidden_developer_input(input) && RecallMessage::from_input(input).is_none())
                {
                    render_user_gutter(area, content_area, y, entry.height, visible_top, buf);
                }
                render_virtual_live_paragraph(
                    &entry.paragraph,
                    y,
                    entry.height,
                    visible_top,
                    content_area,
                    buf,
                    clipped_paragraphs,
                );
            }
        }
        y = welcome_height.saturating_add(history_height.min(u32::from(u16::MAX)) as u16);
        // History rendering above is the final consumer of this frame's
        // conversation snapshot. Release it before pointer hit-testing: link
        // resolution may briefly lock the same model, and keeping this guard
        // alive would self-deadlock whenever a history row is hovered.
        drop(conv);

        let mut live_layout: Vec<(usize, u16, u16)> =
            Vec::with_capacity(self.live_paragraphs.len());
        let mut live_tool_group_layout = Vec::new();
        for (i, (paragraph, height, _)) in self.live_paragraphs.iter().enumerate() {
            live_layout.push((i, y, y.saturating_add(*height)));
            if let Some((key, headers)) = &self.live_group_headers[i] {
                live_tool_group_layout.push(ToolGroupLayout {
                    key: key.clone(),
                    top: y,
                    bottom: y.saturating_add(*height),
                    live_index_base: Some(live_index_base),
                    member_headers: headers
                        .iter()
                        .map(|header| MemberHeader {
                            index: header.index,
                            top: y.saturating_add(header.top),
                            bottom: y.saturating_add(header.bottom),
                        })
                        .collect(),
                });
            }
            if visible(y, *height) {
                render_virtual_live_paragraph(
                    paragraph,
                    y,
                    *height,
                    visible_top,
                    content_area,
                    buf,
                    clipped_paragraphs,
                );
            }
            y = y.saturating_add(*height);
        }
        if let Some((paragraph, height)) = &compacting {
            if visible(y, *height) {
                render_virtual_paragraph(
                    paragraph,
                    y,
                    *height,
                    visible_top,
                    content_area,
                    buf,
                    clipped_paragraphs,
                );
            }
            y = y.saturating_add(*height);
        }
        self.pending_layout = pending.as_ref().map(|(_, height)| (y, *height));
        if let Some((paragraph, height)) = &pending
            && visible(y, *height)
        {
            render_virtual_borrowed_paragraph(
                paragraph,
                y,
                *height,
                visible_top,
                content_area,
                buf,
            );
        }
        clipped_paragraphs.finish_frame();
        let image_placements = image_previews.render_protocol_images(content_area, buf);
        self.set_image_placements(image_placements);

        // Store the virtual offset and layout before painting pointer feedback,
        // so hit-testing and activation use the exact same frame geometry.
        let offset = self.scroll_view_state.offset().y;
        self.set_layout(
            content_area,
            offset,
            layout,
            live_layout,
            tool_group_layout,
            live_tool_group_layout,
        );

        // Keep scrollbar geometry even while auto-hidden so the right-margin
        // track remains a stable mouse target. Dragging pins the thumb visible.
        self.update_scrollbar_geometry(Rect::new(
            content_area.right(),
            area.y,
            u16::from(area.width > 0),
            area.height,
        ));
        if (self.scrollbar_recently_active()
            || self.scrollbar_dragging()
            || self.scrollbar_hovered())
            && let Some(thumb) = self.scrollbar_thumb()
        {
            let style = if self.scrollbar_pressed() || self.scrollbar_dragging() {
                Style::new()
                    .fg(role::SELECTION_TEXT)
                    .bg(role::INTERACTION_PRESSED_BG)
                    .add_modifier(Modifier::BOLD)
            } else if self.scrollbar_hovered() {
                Style::new()
                    .fg(palette::TEXT)
                    .bg(self.pointer_hover_background())
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(palette::MUTED)
            };
            for row in thumb.y..thumb.bottom() {
                if let Some(cell) = buf.cell_mut((thumb.x, row)) {
                    cell.set_symbol("█").set_style(style);
                }
            }
        }

        if let Some(hit) = self
            .pointer_hit()
            .filter(|hit| !matches!(hit.target, ConversationPointerTarget::Image { .. }))
        {
            let pressed = self.pointer_is_pressed(hit.target);
            let top = hit.rect.y.max(offset);
            let bottom = hit
                .rect
                .bottom()
                .min(offset.saturating_add(content_area.height));
            let mut left = hit.rect.x.min(content_area.width);
            let mut right = hit.rect.right().min(content_area.width);
            let link = matches!(hit.target, ConversationPointerTarget::Link { .. });
            if link && top < bottom {
                let screen_y = content_area.y.saturating_add(top.saturating_sub(offset));
                let linked = |cell: &ratatui::buffer::Cell| {
                    cell.modifier.contains(Modifier::UNDERLINED) && !cell.symbol().trim().is_empty()
                };
                while left > 0
                    && buf
                        .cell((content_area.x + left - 1, screen_y))
                        .is_some_and(linked)
                {
                    left -= 1;
                }
                while right < content_area.width
                    && buf
                        .cell((content_area.x + right, screen_y))
                        .is_some_and(linked)
                {
                    right += 1;
                }
            }
            for buffer_y in top..bottom {
                let screen_y = content_area
                    .y
                    .saturating_add(buffer_y.saturating_sub(offset));
                for relative_x in left..right {
                    let screen_x = content_area.x.saturating_add(relative_x);
                    // A tool/member card can contain an expanded read_image
                    // result. Its outer hover target spans the full card, but
                    // protocol/half-block image cells carry real pixel colors
                    // and must never receive the card's hover/pressed fill.
                    if self.screen_cell_is_image(screen_x, screen_y) {
                        continue;
                    }
                    if let Some(cell) = buf.cell_mut((screen_x, screen_y)) {
                        if pressed {
                            cell.set_style(
                                Style::default()
                                    .fg(role::SELECTION_TEXT)
                                    .bg(role::INTERACTION_PRESSED_BG)
                                    .add_modifier(Modifier::BOLD),
                            );
                        } else {
                            cell.set_bg(self.pointer_hover_background());
                            if link {
                                cell.modifier.insert(Modifier::BOLD);
                            }
                        }
                    }
                }
            }
        }

        // Paint the mouse selection as reversed cells on top of the rendered
        // content (screen coordinates, visible rows only).
        if let Some(sel) = self.selection {
            for screen_row in 0..area.height {
                let buffer_row = offset.saturating_add(screen_row);
                if let Some((from, to)) = sel.row_range(buffer_row, content_width) {
                    for x in from..=to {
                        if let Some(cell) = buf.cell_mut((content_area.x + x, area.y + screen_row))
                        {
                            cell.set_style(Style::new().add_modifier(Modifier::REVERSED));
                        }
                    }
                }
            }
        }

        if self.copied_visible() && content_area.width >= 10 && content_area.height > 0 {
            let label = " ✓ Copied ";
            let width = label.chars().count() as u16;
            let x = content_area.right().saturating_sub(width);
            buf.set_string(
                x,
                content_area.y,
                label,
                Style::default()
                    .fg(role::SELECTION_TEXT)
                    .bg(role::SELECTION_BG)
                    .add_modifier(Modifier::BOLD),
            );
        }

        // "Jump to bottom" indicator: shown only while scrolled up, at the
        // bottom-right of the content area. Clickable (see the mouse handler).
        if area.height > 0 && !self.scroll_view_state.is_at_bottom() {
            let label = " \u{2193} latest ";
            let w = label.chars().count() as u16;
            if content_area.width >= w {
                let x = content_area.right().saturating_sub(w);
                let y = area.y + area.height - 1;
                let style = if self.jump_button_pressed() {
                    Style::new()
                        .fg(role::SELECTION_TEXT)
                        .bg(role::INTERACTION_PRESSED_BG)
                        .add_modifier(Modifier::BOLD)
                } else if self.jump_button_hovered() {
                    Style::new()
                        .fg(palette::TEXT)
                        .bg(self.pointer_hover_background())
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                        .fg(palette::TEXT)
                        .bg(palette::SURFACE)
                        .add_modifier(Modifier::BOLD)
                };
                buf.set_string(x, y, label, style);
                self.set_jump_button(Some(Rect {
                    x,
                    y,
                    width: w,
                    height: 1,
                }));
            } else {
                self.set_jump_button(None);
            }
        } else {
            self.set_jump_button(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_hidden_developer_input, live_cache_matches, render_virtual_paragraph,
        restore_bottom_follow, transcript_content_area,
    };
    use async_openai::types::responses::{
        AssistantRole, FunctionCallOutput, FunctionCallOutputItemParam, FunctionToolCall,
        InputContent, InputMessage, InputRole, InputTextContent, Item,
        MessageItem as ApiMessageItem, OutputItem, OutputMessage, OutputMessageContent,
        OutputStatus, OutputTextContent,
    };
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier};
    use ratatui::widgets::Widget;
    use ratatui_widgets::paragraph::Paragraph;
    use std::sync::Arc;

    use crate::tools::ToolOutput;
    use crate::ui::components::conversation_panel::conversation_panel::{
        ActivePhase, ConversationPanel, ConversationPointerTarget, LiveRenderCache,
        ViewportParagraphCache,
    };
    use crate::ui::components::conversation_panel::tool_group::MEMBER_INDENT;
    use crate::ui::markdown_theme::palette;
    use crate::ui::theme::role;
    use std::collections::HashSet;

    fn assert_hover_background(color: Color) {
        assert!(
            matches!(
                color,
                palette::SURFACE_HOVER_SOFT
                    | palette::SURFACE_HOVER_MEDIUM
                    | palette::SURFACE_HOVER
            ),
            "unexpected hover background: {color:?}"
        );
    }

    #[test]
    fn expanded_compaction_summary_stays_at_historical_boundary() {
        let mut panel = ConversationPanel::new();
        {
            let mut conversation = panel.conversation.lock().unwrap();
            conversation.add_info_string("summarized-history-marker");
            conversation.add_info_string("retained-history-marker");
        }
        let area = Rect::new(0, 0, 100, 40);
        let mut buffer = Buffer::empty(area);
        // Warm index-keyed caches before inserting into the middle of history.
        panel.render(area, &mut buffer);
        {
            let mut conversation = panel.conversation.lock().unwrap();
            conversation.add_info_string("appended-during-compaction-marker");
            assert!(conversation.apply_compaction_at(1, "summary-body-marker".into()));
            conversation.add_info_string("compaction-completed-notice-marker");
        }
        panel.history_compacted();
        buffer.reset();
        panel.render(area, &mut buffer);
        let row_text = |buffer: &Buffer, y| -> String {
            (area.x..area.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        };
        let divider_row = (area.y..area.bottom())
            .find(|&y| row_text(&buffer, y).contains("context compacted"))
            .expect("the boundary must be visible");
        assert!(
            !(area.y..area.bottom()).any(|y| row_text(&buffer, y).contains("summary-body-marker"))
        );
        panel.handle_click(2, divider_row).unwrap();
        buffer.reset();
        panel.render(area, &mut buffer);
        let markers = [
            "summarized-history-marker",
            "context compacted",
            "summary-body-marker",
            "retained-history-marker",
            "appended-during-compaction-marker",
            "compaction-completed-notice-marker",
        ];
        let rows: Vec<_> = markers
            .iter()
            .map(|marker| {
                (area.y..area.bottom())
                    .find(|&y| row_text(&buffer, y).contains(marker))
                    .unwrap_or_else(|| panic!("missing {marker}"))
            })
            .collect();
        assert!(rows.windows(2).all(|pair| pair[0] < pair[1]), "{rows:?}");
        assert!(panel.expanded_items.contains(&1));

        // Every row of a disclosure is interactive, not only its title. Use
        // empty horizontal space on the compaction summary row to prove both
        // pointer feedback and click handling cover the complete expanded item.
        let summary_hit = panel.pointer_hit_screen(80, rows[2]).unwrap();
        assert_eq!(
            summary_hit.target,
            ConversationPointerTarget::HistoryItem { index: 1 }
        );
        assert!(summary_hit.rect.height > 1);
        panel.handle_click(80, rows[2]).unwrap();
        assert!(!panel.expanded_items.contains(&1));
    }

    #[test]
    fn user_background_extends_into_gutter_without_changing_content_geometry() {
        use crate::ui::markdown_theme::palette;
        let panel = Rect::new(7, 3, 30, 8);
        let viewport = super::transcript_content_area(panel);
        for (top, height, scroll, rows) in [(2, 3, 0, 5..8), (2, 5, 4, 3..6)] {
            let mut buffer = Buffer::empty(panel);
            super::render_user_gutter(panel, viewport, top, height, scroll, &mut buffer);
            for y in panel.y..panel.bottom() {
                assert_eq!(
                    buffer[(panel.x + 1, y)].bg == palette::SURFACE,
                    rows.contains(&y)
                );
                assert_ne!(buffer[(panel.x, y)].bg, palette::SURFACE);
                assert_ne!(buffer[(viewport.x, y)].bg, palette::SURFACE);
            }
        }
        assert_eq!(viewport.x, panel.x + 2);
    }

    #[test]
    fn transcript_viewport_owns_the_common_left_inset() {
        use crate::response::message_item::MessageItem;
        use async_openai::types::responses::InputItem;

        let mut panel = ConversationPanel::new();
        {
            let mut conversation = panel.conversation.lock().unwrap();
            conversation.items.push(MessageItem::Input(
                serde_json::from_value::<InputItem>(serde_json::json!({
                    "type": "message", "role": "user", "content": [
                        {"type": "input_text", "text": "user-marker"}
                    ]
                }))
                .unwrap(),
            ));
            conversation.add_output(
                serde_json::from_value(serde_json::json!({
                    "type": "message", "id": "message", "role": "assistant",
                    "status": "completed", "content": [
                        {"type": "output_text", "text": "assistant-marker", "annotations": []}
                    ]
                }))
                .unwrap(),
            );
            conversation.add_output(OutputItem::FunctionCall(tool_call(10, "command")));
            conversation.add_info_string("info-marker");
            for index in 0..3 {
                conversation.add_output(OutputItem::FunctionCall(tool_call(index, "read_file")));
            }
            conversation.items.push(MessageItem::Usage(10, 5, 0, None));
        }
        panel.conversation.lock().unwrap().upsert_peer_exchange(
            "exchange",
            "peer-marker",
            "question",
            None,
        );
        // Nonzero origin catches accidental screen-relative padding/hit tests.
        let area = Rect::new(7, 3, 100, 40);
        for width in [100, 55, 100] {
            let area = Rect { width, ..area };
            let mut buffer = Buffer::empty(area);
            panel.render(area, &mut buffer);
            assert_eq!(super::transcript_content_area(area).x, area.x + 2);
            assert_eq!(panel.render_cache.width, width - 3);
            for marker in [
                "user-marker",
                "assistant-marker",
                "command",
                "info-marker",
                "Exploring",
                "tokens",
                "peer-marker",
            ] {
                let row = (area.y..area.bottom())
                    .find(|&y| {
                        let text: String = (area.x..area.right())
                            .map(|x| buffer[(x, y)].symbol())
                            .collect();
                        text.contains(marker)
                    })
                    .unwrap_or_else(|| panic!("missing {marker}"));
                let first = (area.x..area.right())
                    .find(|&x| buffer[(x, row)].symbol() != " ")
                    .unwrap();
                assert_eq!(first, area.x + 2, "{marker}");
            }
            let peer_row = (area.y..area.bottom())
                .find(|&y| {
                    let text: String = (area.x..area.right())
                        .map(|x| buffer[(x, y)].symbol())
                        .collect();
                    text.contains("peer-marker")
                })
                .unwrap();
            panel.handle_click(area.x + 1, peer_row).unwrap();
            assert!(
                panel.expanded_items.is_empty(),
                "gutter must not toggle items"
            );
            panel.handle_click(area.x + 2, peer_row).unwrap();
            assert!(!panel.expanded_items.is_empty());
            panel.handle_click(area.x + 2, peer_row).unwrap();
        }
    }

    #[test]
    fn transcript_inset_saturates_on_narrow_panels() {
        for width in 0..5 {
            let area = Rect::new(7, 3, width, 2);
            let content = super::transcript_content_area(area);
            assert!(content.x >= area.x && content.right() <= area.right());
            assert_eq!(
                content.width,
                width.saturating_sub(if width >= 4 {
                    3
                } else if width >= 3 {
                    2
                } else {
                    1
                })
            );
        }
    }

    #[test]
    fn runtime_note_expands_to_the_text_the_model_received() {
        use crate::response::message_item::MessageItem;
        let mut panel = ConversationPanel::new();
        panel
            .conversation
            .lock()
            .unwrap()
            .items
            .push(MessageItem::Meta {
                label: "Runtime interruption".into(),
                text: "[Runtime note] The user interrupted your previous turn.".into(),
            });
        let area = Rect::new(0, 0, 80, 10);
        let text = render_text(&mut panel, area);
        assert!(text.contains("\u{25B8} Runtime interruption"), "{text}");
        assert!(!text.contains("interrupted your previous turn"), "{text}");
        let row = text
            .lines()
            .position(|line| line.contains("Runtime interruption"))
            .unwrap() as u16;
        panel.handle_click(10, row).unwrap();
        let text = render_text(&mut panel, area);
        assert!(text.contains("\u{25BE} Runtime interruption"), "{text}");
        assert!(text.contains("interrupted your previous turn"), "{text}");
        panel.handle_click(10, row).unwrap();
        let text = render_text(&mut panel, area);
        assert!(!text.contains("interrupted your previous turn"), "{text}");
    }

    #[test]
    fn usage_card_toggles_from_header_details_and_empty_horizontal_space() {
        use crate::response::message_item::MessageItem;
        use async_openai::types::responses::InputItem;
        let snapshot = |body: &str| {
            MessageItem::Input(InputItem::Item(Item::Message(
            ApiMessageItem::Input(InputMessage {
                content: vec![InputContent::InputText(format!(
                    "<!-- programmer-associated-memory-ids: [\"mem_test\"] -->\n<!-- programmer-associated-memory: persistent recalled context -->\nRelevant memories from previous sessions:\n{body}"
                ).into())],
                role: InputRole::Developer,
                status: None,
            }),
        )))
        };
        let mut panel = ConversationPanel::new();
        {
            let mut conv = panel.conversation.lock().unwrap();
            conv.items.push(snapshot("old turn memory"));
            conv.items.push(MessageItem::Usage(1, 1, 0, Some(1)));
            conv.items.push(snapshot("[ProjectFact] original snapshot"));
            conv.items
                .push(MessageItem::Usage(188867, 268, 62848, Some(1)));
        }
        let area = Rect::new(0, 0, 100, 30);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let top = (0..area.height)
            .find(|&y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("189.1k tokens")
            })
            .unwrap();
        panel.handle_click(2, top).unwrap();
        assert!(panel.expanded_items.contains(&3));
        panel.render(area, &mut buffer);
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("189.1k tokens · 33% cached"));
        assert!(text.contains("original snapshot"));
        assert!(!text.contains("old turn memory"));
        let top = (0..area.height)
            .find(|&y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("189.1k tokens")
            })
            .unwrap();
        // Empty horizontal space on a detail row belongs to the same card,
        // including hover/pressed hit-testing rather than click handling alone.
        let detail_hit = panel.pointer_hit_screen(80, top + 1).unwrap();
        assert_eq!(
            detail_hit.target,
            ConversationPointerTarget::HistoryItem { index: 3 }
        );
        assert!(detail_hit.rect.height > 1);
        panel.handle_click(80, top + 1).unwrap();
        assert!(!panel.expanded_items.contains(&3));

        panel.render(area, &mut buffer);
        let top = (0..area.height)
            .find(|&y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("189.1k tokens")
            })
            .unwrap();
        // Empty horizontal space on the collapsed row expands it again.
        panel.handle_click(80, top).unwrap();
        assert!(panel.expanded_items.contains(&3));
        panel.render(area, &mut buffer);
        panel.handle_click(2, top + 1).unwrap();
        assert!(!panel.expanded_items.contains(&3));

        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(!text.contains("original snapshot"));
    }

    #[test]
    fn unavailable_usage_renders_after_reply_in_the_conversation() {
        let mut panel = ConversationPanel::new();
        panel
            .conversation
            .lock()
            .unwrap()
            .add_info_string("Finished reply marker");
        panel.scroll_to_bottom();
        panel
            .conversation
            .lock()
            .unwrap()
            .record_response_usage(Some((0, 0, 0)));
        panel.conversation.lock().unwrap().flush_usage();
        let area = Rect::new(0, 0, 180, 35);
        for theme in [
            crate::ui::theme::Theme::Dark,
            crate::ui::theme::Theme::Light,
        ] {
            let mut buffer = Buffer::empty(area);
            (&mut panel).render(area, &mut buffer);
            crate::ui::theme::apply(theme, area, &mut buffer);
            let rows: Vec<String> = (0..area.height)
                .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect())
                .collect();
            let reply = rows
                .iter()
                .position(|r| r.contains("Finished reply marker"))
                .unwrap();
            let usage = rows
                .iter()
                .position(|r| r.contains("Usage unavailable:"))
                .unwrap();
            assert!(usage > reply);
            assert!(rows[usage].contains("·  Usage unavailable: 0 response(s) omitted usage; 1 response(s) reported all-zero token counts. No token estimate substituted."));
        }
    }

    #[test]
    fn streaming_output_growth_keeps_a_previous_bottom_view_at_the_bottom() {
        let mut panel = ConversationPanel::new();
        panel.stick_to_bottom = false;
        panel.scroll_view_state.update(20, 10);
        panel.scroll_view_state.scroll_to_bottom();

        // The flag may be stale when the response finishes, but the view was
        // still at the old bottom before the virtual content grew.
        restore_bottom_follow(&mut panel);
        assert!(panel.stick_to_bottom);

        panel.scroll_view_state.update(40, 10);
        if panel.stick_to_bottom {
            panel.scroll_view_state.scroll_to_bottom();
        }
        assert_eq!(panel.scroll_view_state.offset().y, 30);
        assert!(panel.scroll_view_state.is_at_bottom());
    }

    #[test]
    fn live_layout_cache_key_invalidates_revision_width_and_fold_state() {
        let cache = LiveRenderCache {
            response_revision: 7,
            content_width: 80,
            tool_title_modifier: Modifier::DIM,
            animates_tool_titles: true,
            conversation_len: 12,
            conversation_mutation_version: 3,
            expanded_items: HashSet::from([2]),
            live_expanded_items: HashSet::from([0]),
            bridged_committed_items: HashSet::from([4]),
            slots: Vec::new(),
        };
        let expanded_items = HashSet::from([2]);
        let live_expanded_items = HashSet::from([0]);

        assert!(live_cache_matches(
            &cache,
            7,
            80,
            Modifier::DIM,
            12,
            3,
            &expanded_items,
            &live_expanded_items
        ));
        assert!(!live_cache_matches(
            &cache,
            8,
            80,
            Modifier::DIM,
            12,
            3,
            &expanded_items,
            &live_expanded_items
        ));
        assert!(!live_cache_matches(
            &cache,
            7,
            81,
            Modifier::DIM,
            12,
            3,
            &expanded_items,
            &live_expanded_items
        ));

        assert!(!live_cache_matches(
            &cache,
            7,
            80,
            Modifier::BOLD,
            12,
            3,
            &expanded_items,
            &live_expanded_items,
        ));

        let mut changed_folds = expanded_items.clone();
        changed_folds.insert(5);
        assert!(!live_cache_matches(
            &cache,
            7,
            80,
            Modifier::DIM,
            12,
            3,
            &changed_folds,
            &live_expanded_items,
        ));
    }

    #[test]
    fn developer_runtime_inputs_are_hidden_from_chat_rendering() {
        let input = Item::Message(ApiMessageItem::Input(InputMessage {
            content: vec![InputContent::InputText(InputTextContent {
                text: "runtime notification".to_string(),
            })],
            role: InputRole::Developer,
            status: Some(OutputStatus::Completed),
        }))
        .into();
        assert!(is_hidden_developer_input(&input));
    }

    #[test]
    fn recalled_memory_click_expands_and_collapses_injected_snapshot() {
        let mut panel = ConversationPanel::new();
        let area = Rect::new(0, 0, 100, 24);
        panel.conversation.lock().unwrap().add_input_message(ApiMessageItem::Input(InputMessage {
            content: vec![InputContent::InputText(InputTextContent {
                text: "<!-- programmer-associated-memory-ids: [\"snapshot-id\"] -->\n<!-- programmer-associated-memory: persistent recalled context -->\nRelevant memories from previous sessions:\n- [Preference] (saved now) snapshot-body-marker\ncontinuation-marker\n".into(),
            })],
            role: InputRole::Developer,
            status: Some(OutputStatus::Completed),
        }));
        let collapsed = render_text(&mut panel, area);
        assert!(collapsed.contains("Recalled 1 memory"), "{collapsed}");
        assert!(!collapsed.contains("snapshot-body-marker"));
        panel.toggle_expand_all();
        assert!(render_text(&mut panel, area).contains("snapshot-body-marker"));
        assert!(panel.expanded_items.is_empty());
        panel.toggle_expand_all();
        assert!(!render_text(&mut panel, area).contains("snapshot-body-marker"));
        let row = collapsed
            .lines()
            .position(|line| line.contains("Recalled 1 memory"))
            .unwrap() as u16;
        panel.handle_click(2, row).unwrap();
        assert!(panel.expanded_items.contains(&0));
        let expanded = render_text(&mut panel, area);
        assert!(expanded.contains("snapshot-body-marker"), "{expanded}");
        assert!(expanded.contains("continuation-marker"));
        assert!(!expanded.contains("programmer-associated-memory"));
        let row = expanded
            .lines()
            .position(|line| line.contains("Recalled 1 memory"))
            .unwrap() as u16;
        panel.handle_click(2, row).unwrap();
        assert!(!panel.expanded_items.contains(&0));
        assert!(!render_text(&mut panel, area).contains("snapshot-body-marker"));
    }

    #[test]
    fn compacting_phase_renders_a_transient_conversation_message() {
        let mut panel = ConversationPanel::new();
        panel.phase = ActivePhase::Compacting;

        let active = render_text(&mut panel, Rect::new(0, 0, 80, 8));
        assert!(active.contains("⧉  Compacting context…"), "{active}");

        panel.phase = ActivePhase::None;
        let finished = render_text(&mut panel, Rect::new(0, 0, 80, 8));
        assert!(!finished.contains("Compacting context"), "{finished}");
    }

    #[test]
    fn load_skill_call_and_instructions_are_hidden_from_chat_rendering() {
        let mut panel = ConversationPanel::new();
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(OutputItem::FunctionCall(tool_call(
                0,
                crate::tools::load_skill::NAME,
            )));
        panel
            .conversation
            .lock()
            .unwrap()
            .add_tool_output(ToolOutput {
                param: FunctionCallOutputItemParam {
                    call_id: "call-0".into(),
                    output: FunctionCallOutput::Text(
                        "very large private skill instructions".into(),
                    ),
                    id: None,
                    status: None,
                },
                failed: false,
                approval_label: None,
            });

        let rendered = render_text(&mut panel, Rect::new(0, 0, 80, 24));
        assert!(!rendered.contains("load_skill"), "{rendered}");
        assert!(
            !rendered.contains("private skill instructions"),
            "{rendered}"
        );
        assert!(!rendered.contains("Used tools"), "{rendered}");
    }

    #[test]
    fn streaming_load_skill_call_is_hidden_immediately() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{ResponseOutputItemAddedEvent, ResponseStreamEvent};

        let mut panel = ConversationPanel::new();
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::FunctionCall(tool_call(0, crate::tools::load_skill::NAME)),
            },
        ));

        let rendered = render_text(&mut panel, Rect::new(0, 0, 80, 24));
        assert!(!rendered.contains("load_skill"), "{rendered}");
        assert!(!rendered.contains("Used tools"), "{rendered}");
    }

    #[test]
    fn new_tool_groups_inherit_expanded_calls_only_once() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{ResponseOutputItemAddedEvent, ResponseStreamEvent};

        // Exercise history, live, and bridge groups with both commit paths.
        for (live, bridge, aborted) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, false, true),
            (true, true, true),
        ] {
            let mut panel = ConversationPanel::new();
            let area = Rect::new(0, 0, 100, 40);
            if !live || bridge {
                panel
                    .conversation
                    .lock()
                    .unwrap()
                    .add_output(OutputItem::FunctionCall(tool_call(0, "grep")));
                panel.expanded_items.insert(0);
            }
            if live {
                panel.receiving_response =
                    Some(crate::response::partial_response::PartialResponse::new(
                        CancellationToken::new(),
                    ));
            }
            let append = |panel: &mut ConversationPanel, index: usize| {
                let item = OutputItem::FunctionCall(tool_call(index, "grep"));
                if live {
                    panel.handle_response_stream_event(
                        ResponseStreamEvent::ResponseOutputItemAdded(
                            ResponseOutputItemAddedEvent {
                                sequence_number: index as u64,
                                output_index: (index - usize::from(bridge)) as u32,
                                item,
                            },
                        ),
                    );
                } else {
                    panel.conversation.lock().unwrap().add_output(item);
                }
            };
            if live && !bridge {
                append(&mut panel, 0);
                panel.live_expanded_items.insert(0);
            }
            render_text(&mut panel, area);
            assert!(panel.seen_tool_groups.is_empty());
            append(&mut panel, 1);
            render_text(&mut panel, area);
            assert!(panel.seen_tool_groups.contains("call-0"));
            if live {
                assert!(panel.live_expanded_groups.contains("call-0"));
                let start = panel.conversation.lock().unwrap().items.len();
                let items: Vec<_> = panel
                    .receiving_response
                    .as_ref()
                    .unwrap()
                    .items
                    .iter()
                    .flatten()
                    .cloned()
                    .collect();
                let retained: Vec<_> = (0..items.len()).collect();
                for item in items {
                    panel.conversation.lock().unwrap().add_output(item);
                }
                if aborted {
                    panel.commit_aborted_live(start, &retained);
                } else {
                    panel.commit_live();
                }
                render_text(&mut panel, area);
            }
            assert!(panel.expanded_tool_groups.contains("call-0"));
            let rendered = render_text(&mut panel, area);
            let row = rendered
                .lines()
                .position(|line| line.contains("Exploring"))
                .unwrap();
            panel.handle_click(2, row as u16).unwrap();
            assert!(!panel.expanded_tool_groups.contains("call-0"));
            panel
                .conversation
                .lock()
                .unwrap()
                .add_output(OutputItem::FunctionCall(tool_call(2, "grep")));
            render_text(&mut panel, area);
            assert!(!panel.expanded_tool_groups.contains("call-0"));
        }
    }

    #[test]
    fn collapsed_live_group_stays_collapsed_when_growing_and_committing() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{ResponseOutputItemAddedEvent, ResponseStreamEvent};

        let mut panel = ConversationPanel::new();
        // A committed prefix makes live and history indices differ.
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(assistant_message("prefix"));
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        let area = Rect::new(0, 0, 100, 40);
        for index in 0..3 {
            panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
                ResponseOutputItemAddedEvent {
                    sequence_number: index as u64,
                    output_index: index as u32,
                    item: OutputItem::FunctionCall(tool_call(index, "grep")),
                },
            ));
            if index == 0 {
                panel.live_expanded_items.insert(0);
            }
            let rendered = render_text(&mut panel, area);
            if index == 1 {
                assert!(panel.live_expanded_groups.contains("call-0"));
                let row = rendered
                    .lines()
                    .position(|line| line.contains("Exploring"))
                    .unwrap();
                panel.handle_click(2, row as u16).unwrap();
            }
            assert!(panel.live_expanded_groups.is_empty());
        }
        let items: Vec<_> = panel
            .receiving_response
            .as_ref()
            .unwrap()
            .items
            .iter()
            .flatten()
            .cloned()
            .collect();
        for item in items {
            panel.conversation.lock().unwrap().add_output(item);
        }
        panel.commit_live();
        render_text(&mut panel, area);
        assert!(panel.expanded_items.contains(&1));
        assert!(panel.expanded_tool_groups.is_empty());
        assert!(panel.seen_tool_groups.contains("call-0"));
    }

    #[test]
    fn reasoning_expansion_does_not_open_new_tool_group() {
        use async_openai::types::responses::ReasoningItem;
        let mut panel = ConversationPanel::new();
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(OutputItem::Reasoning(ReasoningItem {
                id: Some("thought".into()),
                summary: vec![],
                content: None,
                encrypted_content: None,
                status: None,
            }));
        panel.expanded_items.insert(0);
        render_text(&mut panel, Rect::new(0, 0, 80, 24));
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(OutputItem::FunctionCall(tool_call(0, "grep")));
        render_text(&mut panel, Rect::new(0, 0, 80, 24));
        assert!(panel.seen_tool_groups.contains("call-0"));
        assert!(panel.expanded_tool_groups.is_empty());
    }

    #[test]
    fn group_inheritance_resets_with_history_view() {
        for reset in [
            ConversationPanel::clear_view,
            ConversationPanel::history_truncated,
            ConversationPanel::history_compacted,
            ConversationPanel::history_restored,
        ] {
            let mut panel = ConversationPanel::new();
            for index in 0..2 {
                panel
                    .conversation
                    .lock()
                    .unwrap()
                    .add_output(OutputItem::FunctionCall(tool_call(index, "grep")));
            }
            render_text(&mut panel, Rect::new(0, 0, 80, 24));
            assert!(!panel.seen_tool_groups.is_empty());
            reset(&mut panel);
            assert!(panel.seen_tool_groups.is_empty());
            assert!(panel.expanded_tool_groups.is_empty());
            panel.expanded_items.insert(0);
            render_text(&mut panel, Rect::new(0, 0, 80, 24));
            assert!(panel.expanded_tool_groups.contains("call-0"));
        }
    }

    #[test]
    fn long_tool_run_collapses_and_refreshes_as_results_arrive() {
        let mut panel = ConversationPanel::new();
        for (index, name) in ["grep", "blob", "read_file"].into_iter().enumerate() {
            panel
                .conversation
                .lock()
                .unwrap()
                .add_output(OutputItem::FunctionCall(tool_call(index, name)));
        }
        let area = Rect::new(0, 0, 80, 24);

        let pending = render_text(&mut panel, area);
        assert!(pending.contains("Exploring… · 0/3"));
        assert!(!pending.contains("grep  {}"));

        let group_row = pending
            .lines()
            .position(|line| line.contains("Exploring"))
            .unwrap() as u16;
        panel.pointer_moved(2, group_row);
        let mut hover_buffer = Buffer::empty(area);
        panel.render(area, &mut hover_buffer);
        assert_hover_background(hover_buffer[(2, group_row)].bg);
        panel.pointer_down(2, group_row);
        let mut pressed_buffer = Buffer::empty(area);
        panel.render(area, &mut pressed_buffer);
        assert_eq!(
            pressed_buffer[(2, group_row)].bg,
            role::INTERACTION_PRESSED_BG
        );
        panel.pointer_up(2, group_row);

        let summary_row = group_row + 1;
        panel.pointer_moved(2, summary_row);
        let mut summary_hover = Buffer::empty(area);
        panel.render(area, &mut summary_hover);
        assert_hover_background(summary_hover[(2, summary_row)].bg);

        panel.handle_click(2, summary_row).unwrap();
        assert!(panel.expanded_tool_groups.contains("call-0"));
        let expanded = render_text(&mut panel, area);
        assert!(expanded.contains("grep  {}"), "{expanded}");
        assert!(expanded.contains("blob  {}"), "{expanded}");
        assert!(expanded.contains("read_file  {}"), "{expanded}");

        let first_call_row = expanded
            .lines()
            .position(|line| line.contains("grep  {}"))
            .unwrap() as u16;
        let member_column = transcript_content_area(area).x + MEMBER_INDENT;
        panel.handle_click(member_column, first_call_row).unwrap();
        assert!(panel.expanded_items.contains(&0));

        for index in 0..3 {
            panel
                .conversation
                .lock()
                .unwrap()
                .add_tool_output(ToolOutput {
                    param: FunctionCallOutputItemParam {
                        call_id: format!("call-{index}"),
                        output: FunctionCallOutput::Text("done".into()),
                        id: None,
                        status: None,
                    },
                    failed: index == 1,
                    approval_label: None,
                });
        }
        let completed = render_text(&mut panel, area);
        assert!(completed.contains("Explored · 1 failed"));
    }

    #[test]
    fn welcome_link_hover_and_copy_confirmation_are_visible() {
        let mut panel = ConversationPanel::new();
        let area = Rect::new(0, 0, 100, 24);
        let mut base = Buffer::empty(area);
        panel.render(area, &mut base);
        let link_position = (area.y..area.bottom())
            .find_map(|y| {
                (area.x..area.right())
                    .find(|&x| base[(x, y)].modifier.contains(Modifier::UNDERLINED))
                    .map(|x| (x, y))
            })
            .expect("welcome project link");

        panel.pointer_moved(link_position.0, link_position.1);
        panel.show_copied();
        let mut hover = Buffer::empty(area);
        panel.render(area, &mut hover);
        assert_hover_background(hover[link_position].bg);
        assert!(hover[link_position].modifier.contains(Modifier::BOLD));
        let first_row = (area.x..area.right())
            .filter_map(|x| hover.cell((x, area.y)))
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(first_row.contains("Copied"), "{first_row}");
    }

    #[test]
    fn history_hover_does_not_wait_for_the_conversation_lock() {
        let mut panel = ConversationPanel::new();
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(assistant_message("[project](https://example.com)"));
        let area = Rect::new(0, 0, 80, 24);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let link_position = (area.y..area.bottom())
            .find_map(|y| {
                (area.x..area.right())
                    .find(|&x| buffer[(x, y)].modifier.contains(Modifier::UNDERLINED))
                    .map(|x| (x, y))
            })
            .expect("history link");

        let conversation = Arc::clone(&panel.conversation);
        let guard = conversation.lock().unwrap();
        panel.pointer_moved(link_position.0, link_position.1);
        drop(guard);

        panel.pointer_moved(link_position.0, link_position.1);
        assert!(matches!(
            panel.pointer_hit().map(|hit| hit.target),
            Some(ConversationPointerTarget::Link { .. })
        ));
    }

    #[test]
    fn tool_card_hover_and_pressed_preserve_embedded_image_cells() {
        let mut panel = ConversationPanel::new();
        {
            let mut conversation = panel.conversation.lock().unwrap();
            conversation.add_output(OutputItem::FunctionCall(tool_call(
                0,
                crate::tools::read_image::NAME,
            )));
            conversation.add_tool_output(ToolOutput {
                param: image_tool_output("call-0"),
                failed: false,
                approval_label: None,
            });
        }
        panel.expanded_items.insert(0);

        let area = Rect::new(0, 0, 80, 24);
        let mut idle = Buffer::empty(area);
        panel.render(area, &mut idle);
        panel.image_previews.wait_for_all_inline_images();
        idle.reset();
        panel.render(area, &mut idle);
        let mut image_positions = Vec::new();
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                if panel.screen_cell_is_image(x, y) {
                    image_positions.push((x, y));
                }
            }
        }
        assert!(
            !image_positions.is_empty(),
            "expanded image must be visible"
        );

        let card_position = (area.y..area.bottom())
            .find_map(|y| {
                (area.x..area.right()).find_map(|x| {
                    matches!(
                        panel.pointer_hit_screen(x, y).map(|hit| hit.target),
                        Some(ConversationPointerTarget::HistoryItem { index: 0 })
                    )
                    .then_some((x, y))
                })
            })
            .expect("non-image part of the read_image card");

        panel.pointer_moved(card_position.0, card_position.1);
        let mut hover = Buffer::empty(area);
        panel.render(area, &mut hover);
        assert_hover_background(hover[card_position].bg);
        for &position in &image_positions {
            assert_eq!(
                hover[position].symbol(),
                idle[position].symbol(),
                "{position:?}"
            );
            assert_eq!(hover[position].fg, idle[position].fg, "{position:?}");
            assert_eq!(hover[position].bg, idle[position].bg, "{position:?}");
            assert_eq!(
                hover[position].modifier, idle[position].modifier,
                "{position:?}"
            );
        }

        panel.pointer_down(card_position.0, card_position.1);
        let mut pressed = Buffer::empty(area);
        panel.render(area, &mut pressed);
        assert_eq!(pressed[card_position].bg, role::INTERACTION_PRESSED_BG);
        for &position in &image_positions {
            assert_eq!(
                pressed[position].symbol(),
                idle[position].symbol(),
                "{position:?}"
            );
            assert_eq!(pressed[position].fg, idle[position].fg, "{position:?}");
            assert_eq!(pressed[position].bg, idle[position].bg, "{position:?}");
            assert_eq!(
                pressed[position].modifier, idle[position].modifier,
                "{position:?}"
            );
        }
    }

    #[test]
    fn standalone_tool_and_copy_button_have_hover_and_pressed_feedback() {
        let mut panel = ConversationPanel::new();
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(OutputItem::FunctionCall(tool_call(
                0,
                crate::tools::command::NAME,
            )));
        panel
            .conversation
            .lock()
            .unwrap()
            .add_tool_output(ToolOutput {
                param: FunctionCallOutputItemParam {
                    call_id: "call-0".into(),
                    output: FunctionCallOutput::Text("done".into()),
                    id: None,
                    status: None,
                },
                failed: false,
                approval_label: None,
            });
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(assistant_message(
                "after the standalone tool\n\n```rust\nfn main() {}\n```",
            ));
        let area = Rect::new(0, 0, 80, 24);
        let rendered = render_text(&mut panel, area);
        let tool_row = rendered
            .lines()
            .position(|line| line.contains("command  {}"))
            .expect("standalone command header") as u16;

        panel.pointer_moved(2, tool_row);
        let mut hover_buffer = Buffer::empty(area);
        panel.render(area, &mut hover_buffer);
        assert_hover_background(hover_buffer[(2, tool_row)].bg);
        panel.pointer_down(2, tool_row);
        let mut pressed_buffer = Buffer::empty(area);
        panel.render(area, &mut pressed_buffer);
        assert_eq!(
            pressed_buffer[(2, tool_row)].bg,
            role::INTERACTION_PRESSED_BG
        );
        panel.pointer_up(2, tool_row);

        let copy_position = (area.y..area.bottom())
            .find_map(|y| {
                (area.x..area.right())
                    .find(|&x| pressed_buffer[(x, y)].symbol() == "⧉")
                    .map(|x| (x, y))
            })
            .expect("code copy button");
        panel.pointer_moved(copy_position.0, copy_position.1);
        let mut copy_hover = Buffer::empty(area);
        panel.render(area, &mut copy_hover);
        assert_hover_background(copy_hover[copy_position].bg);
        panel.pointer_down(copy_position.0, copy_position.1);
        let mut copy_pressed = Buffer::empty(area);
        panel.render(area, &mut copy_pressed);
        assert_eq!(copy_pressed[copy_position].bg, role::INTERACTION_PRESSED_BG);
    }

    #[test]
    fn grouped_reasoning_copy_button_keeps_its_own_pointer_feedback() {
        use async_openai::types::responses::{ReasoningItem, SummaryPart, SummaryTextContent};

        let mut panel = ConversationPanel::new();
        {
            let mut conversation = panel.conversation.lock().unwrap();
            conversation.add_output(OutputItem::Reasoning(ReasoningItem {
                id: Some("grouped-reasoning-copy".into()),
                summary: vec![SummaryPart::SummaryText(SummaryTextContent {
                    text: "grouped reasoning\n\n```rust\nfn grouped() {}\n```".into(),
                })],
                content: None,
                encrypted_content: None,
                status: None,
            }));
            conversation.add_output(OutputItem::FunctionCall(tool_call(0, "grep")));
            conversation.add_output(OutputItem::FunctionCall(tool_call(1, "blob")));
        }
        panel.expanded_tool_groups.insert("call-0".into());
        panel.expanded_items.insert(0);

        let area = Rect::new(0, 0, 80, 24);
        let rendered = render_text(&mut panel, area);
        assert!(rendered.contains("fn grouped() {}"), "{rendered}");
        let mut base = Buffer::empty(area);
        panel.render(area, &mut base);
        let copy_position = (area.y..area.bottom())
            .find_map(|y| {
                (area.x..area.right())
                    .find(|&x| base[(x, y)].symbol() == "⧉")
                    .map(|x| (x, y))
            })
            .expect("grouped reasoning copy button");
        let hit = panel
            .pointer_hit_screen(copy_position.0, copy_position.1)
            .expect("copy button pointer target");
        assert!(matches!(
            hit.target,
            crate::ui::components::conversation_panel::conversation_panel::ConversationPointerTarget::HistoryCopyButton { .. }
        ));

        panel.pointer_moved(copy_position.0, copy_position.1);
        let mut hover = Buffer::empty(area);
        panel.render(area, &mut hover);
        assert_hover_background(hover[copy_position].bg);
        panel.pointer_down(copy_position.0, copy_position.1);
        let mut pressed = Buffer::empty(area);
        panel.render(area, &mut pressed);
        assert_eq!(pressed[copy_position].bg, role::INTERACTION_PRESSED_BG);
        assert!(panel.expanded_tool_groups.contains("call-0"));
        assert!(panel.expanded_items.contains(&0));
    }

    #[test]
    fn expand_all_opens_group_members_and_restores_individual_choices() {
        let mut panel = ConversationPanel::new();
        for index in 0..2 {
            let mut conversation = panel.conversation.lock().unwrap();
            conversation.add_output(OutputItem::FunctionCall(tool_call(
                index,
                crate::tools::command::NAME,
            )));
            conversation.add_tool_output(ToolOutput {
                param: FunctionCallOutputItemParam {
                    call_id: format!("call-{index}"),
                    output: FunctionCallOutput::Text(format!(
                        "first-{index}\nexpanded-detail-{index}"
                    )),
                    id: None,
                    status: None,
                },
                failed: false,
                approval_label: None,
            });
        }
        // Observe the group before changing a nested member choice.
        render_text(&mut panel, Rect::new(0, 0, 100, 50));
        panel.expanded_items.insert(0);
        let original_items = panel.expanded_items.clone();
        let area = Rect::new(0, 0, 100, 50);
        let collapsed = render_text(&mut panel, area);
        assert!(!collapsed.contains("expanded-detail-1"));
        panel.toggle_expand_all();
        let expanded = render_text(&mut panel, area);
        assert!(expanded.contains("expanded-detail-0"), "{expanded}");
        assert!(expanded.contains("expanded-detail-1"), "{expanded}");
        assert_eq!(panel.expanded_items, original_items);
        assert!(panel.expanded_tool_groups.is_empty());
        panel.toggle_expand_all();
        assert_eq!(render_text(&mut panel, area), collapsed);
        assert_eq!(panel.expanded_items, original_items);
    }

    #[test]
    fn completed_run_group_clicks_expand_and_collapse() {
        let mut panel = ConversationPanel::new();
        for index in 0..2 {
            panel
                .conversation
                .lock()
                .unwrap()
                .add_output(OutputItem::FunctionCall(tool_call(
                    index,
                    crate::tools::command::NAME,
                )));
            panel
                .conversation
                .lock()
                .unwrap()
                .add_tool_output(ToolOutput {
                    param: FunctionCallOutputItemParam {
                        call_id: format!("call-{index}"),
                        output: FunctionCallOutput::Text(format!(
                            "first-line-{index}\nfull-only-{index}"
                        )),
                        id: None,
                        status: None,
                    },
                    failed: false,
                    approval_label: None,
                });
        }
        let area = Rect::new(0, 0, 80, 24);

        let collapsed = render_text(&mut panel, area);
        let header_row = collapsed
            .lines()
            .position(|line| line.contains("Ran tools"))
            .expect("completed run header") as u16;
        panel.handle_click(2, header_row).unwrap();
        let expanded = render_text(&mut panel, area);
        assert!(expanded.contains("command  {}"), "{expanded}");

        let member_row = expanded
            .lines()
            .position(|line| line.contains("command  {}"))
            .expect("first command header") as u16;
        let member_column = transcript_content_area(area).x + MEMBER_INDENT;
        let mut member_idle = Buffer::empty(area);
        panel.render(area, &mut member_idle);
        let idle_background = member_idle[(member_column, member_row)].bg;
        assert_eq!(idle_background, palette::SURFACE);

        panel.pointer_moved(member_column, member_row);
        let mut member_hover = Buffer::empty(area);
        panel.render(area, &mut member_hover);
        assert_hover_background(member_hover[(member_column, member_row)].bg);
        assert_ne!(
            member_hover[(member_column, member_row)].bg,
            idle_background
        );
        panel.pointer_down(member_column, member_row);
        let mut member_pressed = Buffer::empty(area);
        panel.render(area, &mut member_pressed);
        assert_eq!(
            member_pressed[(member_column, member_row)].bg,
            role::INTERACTION_PRESSED_BG
        );
        panel.pointer_up(member_column, member_row);
        panel.handle_click(member_column, member_row).unwrap();
        assert!(panel.expanded_items.contains(&0));
        let member_expanded = render_text(&mut panel, area);
        assert!(member_expanded.contains("full-only-0"), "{member_expanded}");

        let detail_row = member_expanded
            .lines()
            .position(|line| line.contains("full-only-0"))
            .expect("expanded command detail") as u16;
        panel.pointer_moved(member_column, detail_row);
        let mut detail_hover = Buffer::empty(area);
        panel.render(area, &mut detail_hover);
        assert_hover_background(detail_hover[(member_column, detail_row)].bg);

        // Moving while held becomes selection and never dispatches the card
        // click that would fold this member.
        panel.pointer_down(member_column, detail_row);
        panel.selection_begin(member_column, detail_row);
        panel.pointer_dragged(member_column + 4, detail_row);
        panel.selection_drag(member_column + 4, detail_row);
        assert!(matches!(
            panel.selection_end(member_column + 4, detail_row),
            crate::ui::components::conversation_panel::conversation_panel::SelectionEnd::Copied(_)
        ));
        assert!(panel.expanded_items.contains(&0));
        panel.cancel_pointer_gesture();

        panel.handle_click(member_column, detail_row).unwrap();
        assert!(!panel.expanded_items.contains(&0));
        let member_collapsed = render_text(&mut panel, area);
        assert!(
            !member_collapsed.contains("full-only-0"),
            "{member_collapsed}"
        );

        let header_row = member_collapsed
            .lines()
            .position(|line| line.contains("Ran tools"))
            .expect("expanded run header") as u16;
        panel.handle_click(2, header_row).unwrap();
        let collapsed_again = render_text(&mut panel, area);
        assert!(
            !collapsed_again.contains("command  {}"),
            "{collapsed_again}"
        );
    }

    fn tool_call(index: usize, name: &str) -> FunctionToolCall {
        FunctionToolCall {
            arguments: "{}".into(),
            call_id: format!("call-{index}"),
            namespace: None,
            name: name.into(),
            id: None,
            status: None,
        }
    }

    fn image_tool_output(call_id: &str) -> FunctionCallOutputItemParam {
        use async_openai::types::responses::{ImageDetail, InputImageContent};
        use base64::Engine;
        use image::{ImageBuffer, ImageFormat, Rgb};
        use std::io::Cursor;

        let image = ImageBuffer::from_fn(32, 32, |x, y| {
            Rgb([x.saturating_mul(8) as u8, y.saturating_mul(8) as u8, 128])
        });
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, ImageFormat::Png).unwrap();
        FunctionCallOutputItemParam {
            call_id: call_id.into(),
            output: FunctionCallOutput::Content(vec![
                InputContent::InputText("Read image test.png (32x32).".into()),
                InputContent::InputImage(InputImageContent {
                    detail: ImageDetail::Auto,
                    file_id: None,
                    image_url: Some(format!(
                        "data:image/png;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())
                    )),
                }),
            ]),
            id: None,
            status: None,
        }
    }

    fn assistant_message(text: &str) -> OutputItem {
        OutputItem::Message(OutputMessage {
            content: vec![OutputMessageContent::OutputText(OutputTextContent {
                annotations: Vec::new(),
                logprobs: None,
                text: text.into(),
            })],
            id: "assistant-message".into(),
            role: AssistantRole::Assistant,
            phase: None,
            status: OutputStatus::Completed,
        })
    }

    #[test]
    fn history_indices_and_estimates_survive_scroll_but_not_history_rewrites() {
        let mut panel = ConversationPanel::new();
        for _ in 0..100 {
            panel
                .conversation
                .lock()
                .unwrap()
                .add_info_string("history");
        }
        let area = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let original = panel.render_cache.derived.clone();
        let estimates = panel.render_cache.estimates.heights.as_ptr();
        panel.stick_to_bottom = false;
        panel.scroll_view_state.scroll_page_up();
        buffer.reset();
        panel.render(area, &mut buffer);
        assert!(Arc::ptr_eq(&original, &panel.render_cache.derived));
        assert_eq!(estimates, panel.render_cache.estimates.heights.as_ptr());
        for operation in ["rewind", "compact", "clear"] {
            let previous = panel.render_cache.derived.clone();
            {
                let mut conversation = panel.conversation.lock().unwrap();
                match operation {
                    "rewind" => conversation.truncate(90),
                    "compact" => assert!(conversation.apply_compaction_at(1, "summary".into())),
                    "clear" => conversation.clear(),
                    _ => unreachable!(),
                }
            }
            buffer.reset();
            panel.render(area, &mut buffer);
            assert!(
                !Arc::ptr_eq(&previous, &panel.render_cache.derived),
                "{operation}"
            );
            assert_eq!(
                panel.render_cache.entries.len(),
                panel.conversation.lock().unwrap().items.len()
            );
        }
    }

    #[test]
    fn info_append_preserves_existing_paragraphs() {
        let mut panel = ConversationPanel::new();
        panel
            .conversation
            .lock()
            .unwrap()
            .add_info_string("original");
        let area = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let original = match &panel.render_cache.entries[0].paragraph {
            super::LiveParagraphContent::Paragraph(paragraph) => paragraph.clone(),
            _ => panic!("info must use a paragraph"),
        };
        panel
            .conversation
            .lock()
            .unwrap()
            .add_info_string("appended");
        buffer.reset();
        panel.render(area, &mut buffer);
        let super::LiveParagraphContent::Paragraph(current) =
            &panel.render_cache.entries[0].paragraph
        else {
            panic!("info must use a paragraph");
        };
        assert!(Arc::ptr_eq(&original, current));
        assert_eq!(panel.render_cache.entries.len(), 2);
    }

    #[test]
    fn stable_history_frames_reuse_layout_and_visit_no_finished_entries() {
        let mut panel = ConversationPanel::new();
        for _ in 0..2_000 {
            panel
                .conversation
                .lock()
                .unwrap()
                .add_info_string("finished history");
        }
        let area = Rect::new(0, 0, 100, 30);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let layout_pointer = panel.item_layout.as_ptr();
        let original_layout = panel.item_layout.clone();
        buffer.reset();
        panel.render(area, &mut buffer);
        assert_eq!(panel.render_cache.estimates.visited_entries, 0);
        assert_eq!(panel.item_layout.as_ptr(), layout_pointer);
        assert_eq!(panel.item_layout, original_layout);

        panel.scroll_up_by(500);
        buffer.reset();
        panel.render(area, &mut buffer);
        assert!(panel.render_cache.estimates.visited_entries < 500);
        for _ in 0..20 {
            buffer.reset();
            panel.render(area, &mut buffer);
            if panel.render_cache.estimates.visited_entries == 0 {
                break;
            }
        }
        assert_eq!(panel.render_cache.estimates.visited_entries, 0);
        assert_eq!(
            panel.item_layout.len(),
            2_000,
            "cross-screen selection retains all extents"
        );

        let cached = buffer.clone();
        panel.render_cache.estimates.layout_welcome_height = None;
        buffer.reset();
        panel.render(area, &mut buffer);
        assert_eq!(buffer, cached, "cached layout matches a fresh layout");
    }

    #[test]
    fn indexed_history_window_handles_hidden_rows_and_boundaries() {
        let prefix = super::height_prefix([0, 5, 0, 3, 0]);
        assert_eq!(super::history_window(&prefix, 0, 5), 1..2);
        assert_eq!(super::history_window(&prefix, 5, 8), 3..4);
        assert_eq!(super::history_window(&prefix, 8, 20), 5..5);
        assert_eq!(super::history_window(&[0], 0, 10), 0..0);
    }

    #[test]
    #[ignore = "manual 20 MiB stable-history rendering benchmark"]
    fn twenty_megabyte_stable_history_render_benchmark() {
        let mut panel = ConversationPanel::new();
        let text = "x".repeat(2_048);
        {
            let mut conversation = panel.conversation.lock().unwrap();
            for _ in 0..10_240 {
                conversation.add_info_string(&text);
            }
        }
        let area = Rect::new(0, 0, 100, 30);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        let start = std::time::Instant::now();
        for _ in 0..100 {
            buffer.reset();
            panel.render(area, &mut buffer);
            assert_eq!(panel.render_cache.estimates.visited_entries, 0);
        }
        eprintln!("20 MiB history, 100 stable frames: {:?}", start.elapsed());
    }

    #[test]
    #[ignore = "manual debug rendering benchmark"]
    fn large_history_render_benchmark() {
        use crate::response::message_item::MessageItem;
        use std::time::Instant;

        use base64::Engine;
        use image::{ImageBuffer, ImageFormat, Rgb};
        let mut random = 123456789u32;
        let image = ImageBuffer::from_fn(400, 300, |_, _| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            Rgb([random as u8, (random >> 8) as u8, (random >> 16) as u8])
        });
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, ImageFormat::Png).unwrap();
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())
        );
        let mut panel = ConversationPanel::new();
        {
            let mut conversation = panel.conversation.lock().unwrap();
            for index in 0..2874 {
                if index % 2 == 0 {
                    conversation.add_output(assistant_message(
                        &"## Result\nSome **markdown** and `code`.\n".repeat(30),
                    ));
                }
                conversation.add_output(OutputItem::FunctionCall(tool_call(index, "read_file")));
                let output = if index % 74 == 0 {
                    let mut output = image_tool_output(&format!("call-{index}"));
                    if let FunctionCallOutput::Content(content) = &mut output.output
                        && let InputContent::InputImage(image) = &mut content[1]
                    {
                        image.image_url = Some(url.clone());
                    }
                    output
                } else {
                    FunctionCallOutputItemParam {
                        call_id: format!("call-{index}"),
                        output: FunctionCallOutput::Text(
                            "file contents line\n".repeat(if index % 300 == 0 {
                                22000
                            } else {
                                220
                            }),
                        ),
                        id: None,
                        status: None,
                    }
                };
                conversation.items.push(MessageItem::ToolOutput {
                    output,
                    failed: false,
                    approval_label: None,
                });
                if index % 22 == 0 {
                    conversation.add_info_string("Finished reading file");
                }
            }
            eprintln!(
                "items={}, png data URL bytes={}",
                conversation.items.len(),
                url.len()
            );
        }
        let area = Rect::new(0, 0, 160, 45);
        let mut buffer = Buffer::empty(area);
        for scenario in ["cold", "unchanged", "page scroll", "append info", "rewrite"] {
            if scenario == "page scroll" {
                panel.stick_to_bottom = false;
                panel.scroll_view_state.scroll_page_up();
            } else if scenario == "append info" {
                panel
                    .conversation
                    .lock()
                    .unwrap()
                    .add_info_string("Appended info");
            } else if scenario == "rewrite" {
                panel.conversation.lock().unwrap().mutation_version += 1;
            }
            buffer.reset();
            let start = Instant::now();
            panel.render(area, &mut buffer);
            eprintln!("{scenario}: {:?}", start.elapsed());
        }
    }

    fn render_text(panel: &mut ConversationPanel, area: Rect) -> String {
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer);
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .filter_map(|x| buffer.cell((x, y)))
                    .map(|cell| cell.symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn delegation_lifecycle_updates_one_slot_preserves_fold_and_resets_pending() {
        use crate::response::message_item::PeerDelegationState::*;
        let mut panel = ConversationPanel::new();
        let area = Rect::new(0, 0, 120, 24);
        panel.conversation.lock().unwrap().upsert_peer_delegation(
            "id".into(),
            "source-session".into(),
            Some("task excerpt\nfull-task-marker".into()),
            Pending,
        );
        let collapsed = render_text(&mut panel, area);
        assert!(collapsed.contains("task excerpt · pending"), "{collapsed}");
        assert!(!collapsed.contains("full-task-marker"));
        let row = collapsed
            .lines()
            .position(|line| line.contains('↔'))
            .unwrap() as u16;
        panel.handle_click(2, row).unwrap();
        assert!(panel.expanded_items.contains(&0));
        for (state, label) in [
            (AcceptedQueued, "accepted · queued"),
            (Pending, "pending"),
            (AcceptedQueued, "accepted · queued"),
            (Cancelled, "cancelled"),
        ] {
            panel.conversation.lock().unwrap().upsert_peer_delegation(
                "id".into(),
                "source-session".into(),
                None,
                state,
            );
            assert_eq!(panel.items_snapshot().len(), 1);
            assert!(panel.expanded_items.contains(&0));
            let rendered = render_text(&mut panel, area);
            assert!(rendered.contains(label), "{rendered}");
            assert!(rendered.contains("full-task-marker"), "{rendered}");
        }

        panel.conversation.lock().unwrap().upsert_peer_delegation(
            "id".into(),
            "source-session".into(),
            None,
            AcceptedQueued,
        );
        let rendered = render_text(&mut panel, area);
        assert!(rendered.contains("cancelled"), "{rendered}");
    }

    #[test]
    fn peer_exchange_click_fold_and_upsert_preserve_one_slot() {
        let mut panel = ConversationPanel::new();
        let area = Rect::new(0, 0, 100, 24);
        let source = "e172f842-2450-4ac5-88ec-691aef419bfa";
        panel.conversation.lock().unwrap().upsert_peer_exchange(
            "exchange",
            source,
            "question-body-marker",
            None,
        );
        let collapsed = render_text(&mut panel, area);
        assert!(collapsed.contains("↔ e172f842 · pending"), "{collapsed}");
        assert!(!collapsed.contains("question-body-marker"));
        assert!(!collapsed.contains(source));
        let row = collapsed
            .lines()
            .position(|line| line.contains('↔'))
            .unwrap() as u16;
        panel.handle_click(2, row).unwrap();
        assert!(panel.expanded_items.contains(&0));
        let expanded = render_text(&mut panel, area);
        assert!(expanded.contains(source), "{expanded}");
        assert!(expanded.contains("question-body-marker"));
        assert!(expanded.contains("Pending reply…"));

        panel.conversation.lock().unwrap().upsert_peer_exchange(
            "exchange",
            source,
            "question-body-marker",
            Some("answer-body-marker".into()),
        );
        assert_eq!(panel.items_snapshot().len(), 1);
        assert!(panel.expanded_items.contains(&0));
        let answered = render_text(&mut panel, area);
        assert!(answered.contains("↔ e172f842 · answered"), "{answered}");
        assert!(answered.contains("answer-body-marker"), "{answered}");
        assert!(!answered.contains("Pending reply…"));
        assert!(!answered.contains("approved"));
        let row = answered
            .lines()
            .position(|line| line.contains('↔'))
            .unwrap() as u16;
        panel.handle_click(2, row).unwrap();
        let collapsed = render_text(&mut panel, area);
        assert!(!panel.expanded_items.contains(&0));
        assert!(!collapsed.contains("answer-body-marker"));
        assert!(collapsed.contains("answered"));
        panel.conversation.lock().unwrap().upsert_peer_exchange(
            "another",
            "other source",
            "another question",
            None,
        );
        assert_eq!(panel.items_snapshot().len(), 2);
    }

    #[test]
    fn virtual_paragraph_renders_only_the_requested_window() {
        let lines = (0..1_000)
            .map(|line| ratatui::text::Line::from(format!("row {line}")))
            .collect::<Vec<_>>();
        let paragraph = Arc::new(Paragraph::new(lines));
        let area = Rect::new(0, 0, 20, 4);
        let mut buffer = Buffer::empty(area);
        let mut cache = ViewportParagraphCache::default();
        cache.begin_frame(990);

        render_virtual_paragraph(&paragraph, 0, 1_000, 990, area, &mut buffer, &mut cache);

        assert_eq!(buffer[(0, 0)].symbol(), "r");
        assert!(
            buffer
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .contains("row 990")
        );
        assert_eq!(buffer.area.height, 4);
    }

    #[test]
    fn rebuilt_paragraph_is_not_served_a_stale_scrolled_clone() {
        // Live paragraphs are rebuilt as fresh Arcs while streaming. When the
        // previous Arc was freed, the allocator commonly hands the same
        // address to the replacement; a pointer-keyed cache must not then
        // serve the old paragraph's scrolled clone.
        let area = Rect::new(0, 0, 20, 2);
        let mut cache = ViewportParagraphCache::default();
        let rows = |label: &str| {
            Arc::new(Paragraph::new(
                (0..20)
                    .map(|line| ratatui::text::Line::from(format!("{label} {line}")))
                    .collect::<Vec<_>>(),
            ))
        };

        for frame in 0..64 {
            let label = format!("v{frame}");
            let paragraph = rows(&label);
            let mut buffer = Buffer::empty(area);
            cache.begin_frame(10);
            render_virtual_paragraph(&paragraph, 0, 20, 10, area, &mut buffer, &mut cache);
            cache.finish_frame();
            let text = buffer
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(
                text.contains(&format!("{label} 10")),
                "frame {frame}: {text}"
            );
        }
    }

    #[test]
    fn streaming_thought_is_absorbed_into_the_tool_group() {
        // A thought plus a single call arrive in the live stream. Before this
        // fix the thought rendered standalone until the whole response was
        // committed; now the open run groups immediately and the thought is
        // absorbed into the group's muted summary line. The group stays
        // collapsed by default.
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{
            ReasoningItem, ResponseOutputItemAddedEvent, ResponseOutputItemDoneEvent,
            ResponseStreamEvent,
        };
        let mut panel = ConversationPanel::new();
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        let reasoning = ReasoningItem {
            id: None,
            summary: Vec::new(),
            content: None,
            encrypted_content: None,
            status: None,
        };
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::Reasoning(reasoning.clone()),
            },
        ));
        // Real Responses streams finish the reasoning item before starting the
        // function call. The old test omitted this event, so it never exercised
        // the state transition that made Thinking jump out of the group.
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemDone(
            ResponseOutputItemDoneEvent {
                sequence_number: 1,
                output_index: 0,
                item: OutputItem::Reasoning(reasoning),
            },
        ));
        let call = tool_call(0, "grep");
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 2,
                output_index: 1,
                item: OutputItem::FunctionCall(call.clone()),
            },
        ));

        let area = Rect::new(0, 0, 80, 24);
        let rendered = render_text(&mut panel, area);
        // The group header is there and the group is collapsed: the call's
        // detail text is hidden behind the folded header.
        assert!(rendered.contains("Exploring… · 0/1"), "{rendered}");
        assert!(!rendered.contains("grep  {}"), "{rendered}");
        // The thought was absorbed into the group: it appears on the muted
        // summary line right under the header, still streaming, and its
        // status string is the last piece of that line.
        let header_row = rendered
            .lines()
            .position(|l| l.contains("Exploring"))
            .unwrap();
        let summary_row = rendered.lines().position(|l| l.contains("✻")).unwrap();
        assert_eq!(summary_row, header_row + 1, "{rendered}");
        let summary = rendered.lines().nth(summary_row).unwrap();
        assert!(summary.contains("grep"), "{summary}");
        let grep_pos = summary.find("grep").unwrap();
        let thought_pos = summary.find("✻").unwrap();
        assert!(thought_pos > grep_pos, "{summary}");
        assert!(summary.contains("✻ Thinking"), "{summary}");

        // Once the call itself is done, the absorbed state settles to Thought.
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemDone(
            ResponseOutputItemDoneEvent {
                sequence_number: 3,
                output_index: 1,
                item: OutputItem::FunctionCall(call),
            },
        ));
        let completed = render_text(&mut panel, area);
        assert!(completed.contains("✻ Thought"), "{completed}");
        assert!(!completed.contains("✻ Thinking"), "{completed}");

        // Clicking the header expands the live group, showing the call.
        panel.handle_click(2, header_row as u16).unwrap();
        let expanded = render_text(&mut panel, area);
        assert!(expanded.contains("grep  {}"), "{expanded}");
    }

    #[test]
    fn standalone_streaming_reasoning_swaps_in_background_markdown() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{
            ReasoningItem, ResponseOutputItemAddedEvent, ResponseStreamEvent, SummaryPart,
            SummaryTextContent,
        };

        let mut panel = ConversationPanel::new();
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        panel.live_expanded_items.insert(0);
        let body = format!(
            "# background reasoning\n\n{}\n\nworker-marker-standalone",
            "line with **markdown** and `code`\n".repeat(500)
        );
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::Reasoning(ReasoningItem {
                    id: Some("standalone-reasoning".into()),
                    summary: vec![SummaryPart::SummaryText(SummaryTextContent { text: body })],
                    content: None,
                    encrypted_content: None,
                    status: None,
                }),
            },
        ));

        let area = Rect::new(0, 0, 80, 24);
        let mut rendered = render_text(&mut panel, area);
        for _ in 0..200 {
            if rendered.contains("worker-marker-standalone") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            rendered = render_text(&mut panel, area);
        }
        assert!(rendered.contains("worker-marker-standalone"), "{rendered}");
    }

    #[test]
    fn streaming_message_renders_the_persistent_incremental_front() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{
            AssistantRole, OutputMessage, OutputMessageContent, OutputTextContent,
            ResponseOutputItemAddedEvent, ResponseStreamEvent,
        };

        let mut panel = ConversationPanel::new();
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::Message(OutputMessage {
                    content: vec![OutputMessageContent::OutputText(OutputTextContent {
                        annotations: Vec::new(),
                        logprobs: None,
                        text: "# stable title\n\nstreaming-message-marker".into(),
                    })],
                    id: "incremental-message".into(),
                    role: AssistantRole::Assistant,
                    phase: None,
                    status: OutputStatus::InProgress,
                }),
            },
        ));

        let area = Rect::new(0, 0, 80, 24);
        let mut rendered = render_text(&mut panel, area);
        for _ in 0..100 {
            if rendered.contains("streaming-message-marker") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            rendered = render_text(&mut panel, area);
        }

        assert!(rendered.contains("stable title"), "{rendered}");
        assert!(rendered.contains("streaming-message-marker"), "{rendered}");
        assert!(
            panel
                .live_markdown_front
                .values()
                .any(|snapshot| snapshot.incremental.is_some())
        );
    }

    #[test]
    fn committed_streaming_reasoning_keeps_front_until_history_swap() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{
            ReasoningItem, ResponseOutputItemAddedEvent, ResponseOutputItemDoneEvent,
            ResponseStreamEvent, SummaryPart, SummaryTextContent,
        };

        let mut panel = ConversationPanel::new();
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        panel.live_expanded_items.insert(0);
        let reasoning = ReasoningItem {
            id: Some("commit-reasoning".into()),
            summary: vec![SummaryPart::SummaryText(SummaryTextContent {
                text: "commit-worker-marker\n\n**long body**".into(),
            })],
            content: None,
            encrypted_content: None,
            status: None,
        };
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::Reasoning(reasoning.clone()),
            },
        ));

        let area = Rect::new(0, 0, 80, 24);
        let mut rendered = render_text(&mut panel, area);
        for _ in 0..100 {
            if rendered.contains("commit-worker-marker") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            rendered = render_text(&mut panel, area);
        }
        assert!(rendered.contains("commit-worker-marker"), "{rendered}");

        // Finish the item and commit immediately, without giving the old
        // in-progress front snapshot another render tick.
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemDone(
            ResponseOutputItemDoneEvent {
                sequence_number: 1,
                output_index: 0,
                item: OutputItem::Reasoning(reasoning),
            },
        ));

        let committed = panel
            .receiving_response
            .as_ref()
            .unwrap()
            .get_message_items();
        for (item, _) in committed {
            panel.conversation.lock().unwrap().add_output(item);
        }
        panel.commit_live();
        let committed_render = render_text(&mut panel, area);
        assert!(
            committed_render.contains("commit-worker-marker"),
            "{committed_render}"
        );

        // A post-commit fold change must schedule a new worker snapshot rather
        // than leaving the historical item at the one-line placeholder.
        panel.expanded_items.remove(&0);
        let _ = render_text(&mut panel, area);
        for _ in 0..100 {
            if panel
                .live_markdown_front
                .values()
                .any(|snapshot| !snapshot.expanded && !snapshot.in_progress)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            let _ = render_text(&mut panel, area);
        }
        assert!(
            panel
                .live_markdown_front
                .values()
                .any(|snapshot| !snapshot.expanded && !snapshot.in_progress)
        );

        // Starting another response must not discard a committed hand-off
        // that is still used by the historical renderer.
        let history_count = panel.live_markdown_history_keys.len();
        panel.begin_live_response();
        assert_eq!(panel.live_markdown_history_keys.len(), history_count);
        assert!(render_text(&mut panel, area).contains("commit-worker-marker"));
    }

    #[test]
    fn live_explore_group_reuses_layout_until_content_or_view_changes() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{
            ReasoningItem, ResponseOutputItemAddedEvent, ResponseReasoningSummaryTextDeltaEvent,
            ResponseStreamEvent, SummaryPart, SummaryTextContent,
        };

        let mut panel = ConversationPanel::new();
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::Reasoning(ReasoningItem {
                    id: Some("reasoning-0".into()),
                    summary: vec![SummaryPart::SummaryText(SummaryTextContent {
                        text: "cached reasoning".into(),
                    })],
                    content: None,
                    encrypted_content: None,
                    status: None,
                }),
            },
        ));
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 1,
                output_index: 1,
                item: OutputItem::FunctionCall(tool_call(0, "grep")),
            },
        ));

        let area = Rect::new(0, 0, 80, 24);
        let collapsed = render_text(&mut panel, area);
        assert_eq!(panel.live_explore_builds, 1);
        let header_row = collapsed
            .lines()
            .position(|line| line.contains("Exploring"))
            .unwrap() as u16;

        panel.handle_click(2, header_row).unwrap();
        let mut expanded = render_text(&mut panel, area);
        // The background Markdown worker can be starved while the full suite
        // runs in parallel; give it a generous deadline (the loop exits early).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !expanded.contains("cached reasoning") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
            expanded = render_text(&mut panel, area);
        }
        assert!(expanded.contains("cached reasoning"), "{expanded}");
        let builds_after_expand = panel.live_explore_builds;
        assert!(builds_after_expand <= 2, "{builds_after_expand}");

        let unchanged = render_text(&mut panel, area);
        assert!(unchanged.contains("cached reasoning"), "{unchanged}");
        assert_eq!(panel.live_explore_builds, builds_after_expand);

        panel.handle_response_stream_event(ResponseStreamEvent::ResponseReasoningSummaryTextDelta(
            ResponseReasoningSummaryTextDeltaEvent {
                sequence_number: 2,
                item_id: "reasoning-0".into(),
                output_index: 0,
                summary_index: 0,
                delta: " updated".into(),
            },
        ));
        let mut updated = render_text(&mut panel, area);
        for _ in 0..100 {
            if updated.contains("cached reasoning updated") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            updated = render_text(&mut panel, area);
        }
        assert!(updated.contains("cached reasoning updated"), "{updated}");
        assert!(
            panel.live_explore_builds > builds_after_expand,
            "new content must invalidate"
        );
    }

    #[test]
    fn streaming_run_group_members_expand_and_collapse_independently() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{
            ReasoningItem, ResponseOutputItemAddedEvent, ResponseStreamEvent, SummaryPart,
            SummaryTextContent,
        };

        let mut panel = ConversationPanel::new();
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::Reasoning(ReasoningItem {
                    id: Some("run-reasoning".into()),
                    summary: vec![SummaryPart::SummaryText(SummaryTextContent {
                        text: "reasoning-body-marker\n\n```rust\nfn live_grouped() {}\n```".into(),
                    })],
                    content: None,
                    encrypted_content: None,
                    status: None,
                }),
            },
        ));
        for output_index in 1..=3 {
            let mut call = tool_call(output_index, crate::tools::command::NAME);
            call.arguments = format!(r#"{{"cmd":"command-marker-{output_index}"}}"#);
            panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
                ResponseOutputItemAddedEvent {
                    sequence_number: output_index as u64,
                    output_index: output_index as u32,
                    item: OutputItem::FunctionCall(call),
                },
            ));
        }

        let area = Rect::new(0, 0, 80, 40);
        let collapsed = render_text(&mut panel, area);
        panel.toggle_expand_all();
        let mut all_expanded = render_text(&mut panel, area);
        for _ in 0..200 {
            if all_expanded.contains("reasoning-body-marker") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            all_expanded = render_text(&mut panel, area);
        }
        assert!(
            all_expanded.contains("reasoning-body-marker"),
            "{all_expanded}"
        );
        assert!(
            all_expanded.contains("cmd: command-marker-2"),
            "{all_expanded}"
        );
        assert!(panel.live_expanded_items.is_empty());
        assert!(panel.live_expanded_groups.is_empty());
        panel.toggle_expand_all();
        let restored = render_text(&mut panel, area);
        assert!(restored.contains("Running tools"), "{restored}");
        assert!(!restored.contains("cmd: command-marker-2"));
        let group_row = collapsed
            .lines()
            .position(|line| line.contains("Running tools"))
            .expect("streaming run group") as u16;
        panel.handle_click(2, group_row).unwrap();

        let expanded = render_text(&mut panel, area);
        let second_call_row = expanded
            .lines()
            .position(|line| line.contains("command-marker-2"))
            .expect("second live command") as u16;
        let member_column = transcript_content_area(area).x + MEMBER_INDENT;
        panel.pointer_moved(member_column, second_call_row);
        let mut live_hover = Buffer::empty(area);
        panel.render(area, &mut live_hover);
        assert_hover_background(live_hover[(member_column, second_call_row)].bg);
        panel.pointer_down(member_column, second_call_row);
        let mut live_pressed = Buffer::empty(area);
        panel.render(area, &mut live_pressed);
        assert_eq!(
            live_pressed[(member_column, second_call_row)].bg,
            role::INTERACTION_PRESSED_BG
        );
        panel.pointer_up(member_column, second_call_row);
        panel.handle_click(member_column, second_call_row).unwrap();
        assert!(panel.live_expanded_items.contains(&2));
        let second_expanded = render_text(&mut panel, area);
        assert!(
            second_expanded.contains("cmd: command-marker-2"),
            "{second_expanded}"
        );

        let detail_row = second_expanded
            .lines()
            .position(|line| line.contains("cmd: command-marker-2"))
            .expect("expanded command detail") as u16;
        panel
            .handle_click(member_column, detail_row.saturating_sub(1))
            .unwrap();
        assert!(!panel.live_expanded_items.contains(&2));

        let collapsed_member = render_text(&mut panel, area);
        let reasoning_row = collapsed_member
            .lines()
            .position(|line| line.contains("Thinking") || line.contains("Thought"))
            .expect("live reasoning member") as u16;
        panel.handle_click(member_column, reasoning_row).unwrap();
        assert!(panel.live_expanded_items.contains(&0));
        let mut reasoning_expanded = render_text(&mut panel, area);
        for _ in 0..200 {
            if reasoning_expanded.contains("⧉") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            reasoning_expanded = render_text(&mut panel, area);
        }
        assert!(
            reasoning_expanded.contains("reasoning-body-marker"),
            "{reasoning_expanded}"
        );
        assert!(reasoning_expanded.contains("fn live_grouped() {}"));
        assert!(reasoning_expanded.contains("⧉"), "{reasoning_expanded}");
        let mut reasoning_buffer = Buffer::empty(area);
        panel.render(area, &mut reasoning_buffer);
        let copy_position = (area.y..area.bottom())
            .find_map(|y| {
                (area.x..area.right())
                    .find(|&x| reasoning_buffer[(x, y)].symbol() == "⧉")
                    .map(|x| (x, y))
            })
            .unwrap_or_else(|| panic!("live grouped reasoning copy button\n{reasoning_expanded}"));
        let copy_hit = panel
            .pointer_hit_screen(copy_position.0, copy_position.1)
            .expect("live copy pointer target");
        assert!(matches!(
            copy_hit.target,
            crate::ui::components::conversation_panel::conversation_panel::ConversationPointerTarget::LiveCopyButton { .. }
        ));

        let reasoning_header_row = reasoning_expanded
            .lines()
            .position(|line| line.contains("reasoning-body-marker"))
            .expect("expanded live reasoning header") as u16;
        panel
            .handle_click(member_column, reasoning_header_row)
            .unwrap();
        assert!(!panel.live_expanded_items.contains(&0));
    }

    #[test]
    fn bridged_streaming_run_toggles_committed_and_live_members() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{
            ReasoningItem, ResponseOutputItemAddedEvent, ResponseStreamEvent,
        };

        let mut panel = ConversationPanel::new();
        let mut committed_call = tool_call(0, crate::tools::command::NAME);
        committed_call.arguments = r#"{"cmd":"committed-marker"}"#.into();
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(OutputItem::FunctionCall(committed_call));
        panel
            .conversation
            .lock()
            .unwrap()
            .add_tool_output(ToolOutput {
                param: FunctionCallOutputItemParam {
                    call_id: "call-0".into(),
                    output: FunctionCallOutput::Text(
                        "committed-first-line\ncommitted-full-only".into(),
                    ),
                    id: None,
                    status: None,
                },
                failed: false,
                approval_label: None,
            });

        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::Reasoning(ReasoningItem {
                    id: Some("bridge-run-reasoning".into()),
                    summary: Vec::new(),
                    content: None,
                    encrypted_content: None,
                    status: None,
                }),
            },
        ));
        for output_index in 1..=2 {
            let mut call = tool_call(output_index, crate::tools::command::NAME);
            call.arguments = format!(r#"{{"cmd":"live-marker-{output_index}"}}"#);
            panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
                ResponseOutputItemAddedEvent {
                    sequence_number: output_index as u64,
                    output_index: output_index as u32,
                    item: OutputItem::FunctionCall(call),
                },
            ));
        }

        let area = Rect::new(0, 0, 80, 24);
        let collapsed = render_text(&mut panel, area);
        let group_row = collapsed
            .lines()
            .position(|line| line.contains("Running tools"))
            .expect("bridged running-tools header") as u16;
        panel.handle_click(2, group_row).unwrap();

        let expanded = render_text(&mut panel, area);
        let committed_row = expanded
            .lines()
            .position(|line| line.contains("committed-marker"))
            .expect("committed member") as u16;
        let member_column = transcript_content_area(area).x + MEMBER_INDENT;
        panel.handle_click(member_column, committed_row).unwrap();
        assert!(panel.expanded_items.contains(&0));
        assert!(render_text(&mut panel, area).contains("committed-full-only"));

        let expanded = render_text(&mut panel, area);
        let live_row = expanded
            .lines()
            .position(|line| line.contains("live-marker-1"))
            .expect("live member") as u16;
        panel.handle_click(member_column, live_row).unwrap();
        assert!(panel.live_expanded_items.contains(&1));
    }

    #[test]
    fn streaming_tools_extend_the_existing_committed_group_without_splitting() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{
            ReasoningItem, ResponseOutputItemAddedEvent, ResponseOutputItemDoneEvent,
            ResponseStreamEvent,
        };

        let reasoning = || ReasoningItem {
            id: None,
            summary: Vec::new(),
            content: None,
            encrypted_content: None,
            status: None,
        };
        let mut panel = ConversationPanel::new();
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(OutputItem::Reasoning(reasoning()));
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(OutputItem::FunctionCall(tool_call(0, "grep")));
        panel
            .conversation
            .lock()
            .unwrap()
            .add_tool_output(ToolOutput {
                param: FunctionCallOutputItemParam {
                    call_id: "call-0".into(),
                    output: FunctionCallOutput::Text("done".into()),
                    id: None,
                    status: None,
                },
                failed: false,
                approval_label: None,
            });

        let area = Rect::new(0, 0, 80, 24);
        let committed = render_text(&mut panel, area);
        assert!(committed.contains("Explored"), "{committed}");

        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            CancellationToken::new(),
        ));
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::Reasoning(reasoning()),
            },
        ));
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemDone(
            ResponseOutputItemDoneEvent {
                sequence_number: 1,
                output_index: 0,
                item: OutputItem::Reasoning(reasoning()),
            },
        ));
        for (output_index, name) in [(1usize, "blob"), (2usize, "read_file")] {
            panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
                ResponseOutputItemAddedEvent {
                    sequence_number: output_index as u64 + 1,
                    output_index: output_index as u32,
                    item: OutputItem::FunctionCall(tool_call(output_index, name)),
                },
            ));
        }

        let streaming = render_text(&mut panel, area);
        assert_eq!(
            streaming
                .lines()
                .filter(|line| line.contains("Explor"))
                .count(),
            1,
            "the committed and live portions must render as one block:\n{streaming}"
        );
        assert!(streaming.contains("Exploring… · 1/3"), "{streaming}");
        assert!(streaming.contains("grep, blob, read_file"), "{streaming}");
        assert!(!streaming.contains("Explored · 1/1"), "{streaming}");

        // The block keeps the same shape when the runner commits the streamed
        // response; it must not briefly split or move during that hand-off.
        let newly_committed = panel
            .receiving_response
            .as_ref()
            .unwrap()
            .get_message_items();
        for (item, _) in newly_committed {
            panel.conversation.lock().unwrap().add_output(item);
        }
        panel.commit_live();
        let committed_again = render_text(&mut panel, area);
        assert_eq!(
            committed_again
                .lines()
                .filter(|line| line.contains("Explor"))
                .count(),
            1,
            "the commit hand-off must keep one block:\n{committed_again}"
        );
        assert!(
            committed_again.contains("Exploring… · 1/3"),
            "{committed_again}"
        );
    }

    #[test]
    fn cancelling_a_bridged_stream_restores_ungrouped_committed_calls() {
        use crate::cancel::CancellationToken;
        use async_openai::types::responses::{ResponseOutputItemAddedEvent, ResponseStreamEvent};

        let mut panel = ConversationPanel::new();
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(OutputItem::FunctionCall(tool_call(0, "grep")));
        let area = Rect::new(0, 0, 80, 24);
        let before = render_text(&mut panel, area);
        assert!(before.contains("grep  {}"), "{before}");

        let cancel = CancellationToken::new();
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            cancel.clone(),
        ));
        panel.handle_response_stream_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::FunctionCall(tool_call(1, "read_file")),
            },
        ));
        let bridged = render_text(&mut panel, area);
        assert!(bridged.contains("Exploring… · 0/2"), "{bridged}");
        assert!(!bridged.contains("grep  {}"), "{bridged}");

        cancel.cancel();
        panel.abort_receiving();
        let restored = render_text(&mut panel, area);
        assert!(!restored.contains("Exploring"), "{restored}");
        assert!(restored.contains("grep  {}"), "{restored}");
    }
}
